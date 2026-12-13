use std::convert::TryInto;

use anyhow::Context;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::connection_manager::AugmentedInfo;

use baybridge::client::Actions;
use baybridge::models::Value;

use chacha20poly1305::{
    ChaCha20Poly1305,
    aead::{Aead, AeadCore, KeyInit, OsRng},
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use argon2::Argon2;

const ROOM_POLLING_INTERVAL: tokio::time::Duration = tokio::time::Duration::from_millis(1000);

const ENCRYPTION_KEY_SALT: [u8; 20] = *b"tubechipchillipepper";
const FINGERPRINT_SALT: [u8; 16] = *b"fasteturtleplane";
const SIGNING_SALT: [u8; 19] = *b"openbinderbikezebra";

#[derive(serde::Serialize, serde::Deserialize)]
struct EncryptedValue {
    ciphertext: Vec<u8>,
    // TODO: Nonce is a fixed-length byte array. Do nicer serialization for it.
    nonce: Vec<u8>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SignedValue {
    msg: Vec<u8>,
    signature: Signature,
}

async fn action_set(
    action: &Actions,
    cipher: &ChaCha20Poly1305,
    signing_key: &SigningKey,
    key: String,
    value: &[u8],
) -> anyhow::Result<()> {
    // Encrypt value
    let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
    let Ok(ciphertext) = cipher.encrypt(&nonce, value) else {
        anyhow::bail!("Failed to encrypt value.");
    };

    // Add nonce
    let encrypted_value = bincode::serialize(&EncryptedValue {
        ciphertext,
        nonce: nonce.to_vec(),
    })?;

    // Sign (value, nonce)
    // TODO: one day baybridge should have verified namespaces, so this code should be pushed into the baybridge side,
    // and verification should happen on the server or something
    let signature = signing_key.sign(&encrypted_value);
    let signed_value = SignedValue {
        msg: encrypted_value,
        signature,
    };

    // Set to key
    let serialized_signed_value: Vec<u8> = bincode::serialize(&signed_value)?;
    let expires_in_12_hours = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        + 60 * 60 * 12;
    if let Err(e) = action
        .set()
        .name(key.into())
        .value(serialized_signed_value.into())
        .expiry(baybridge::client::Expiry::ExpiresAt(expires_in_12_hours))
        .call()
        .await
    {
        anyhow::bail!("Failed to set value to baybridge with error: {e}");
    }

    Ok(())
}

async fn set_own_info(
    action: &Actions,
    cipher: &ChaCha20Poly1305,
    signing_key: &SigningKey,
    room_fingerprint: String,
    connection_info: veq::veq::ConnectionInfo,
    display_name: String,
) -> anyhow::Result<()> {
    let info = AugmentedInfo {
        connection_info,
        display_name,
    };
    let serialized_info: &[u8] = &bincode::serialize(&info)?;

    action_set(
        action,
        cipher,
        signing_key,
        room_fingerprint,
        serialized_info,
    )
    .await
}

fn verify_and_decrypt(
    cipher: &ChaCha20Poly1305,
    verifying_key: &VerifyingKey,
    info: Value,
) -> anyhow::Result<AugmentedInfo> {
    // Deserialize to SignedValue
    let signed_value: SignedValue = bincode::deserialize(info.as_bytes())?;

    // Verify signature
    verifying_key.verify_strict(&signed_value.msg, &signed_value.signature)?;

    // Deserialize to EncryptedValue
    let encrypted_value: EncryptedValue = bincode::deserialize(&signed_value.msg)?;

    // Use nonce and cipher to decrypt
    let Ok(nonce): Result<[u8; 12], _> = encrypted_value.nonce.try_into() else {
        anyhow::bail!("Failed to get nonce out of (encrypted value, nonce) pair.");
    };
    let Ok(serialized_info) = cipher.decrypt(&nonce.into(), &*encrypted_value.ciphertext) else {
        anyhow::bail!("Failed to deserialize encrypted value.");
    };

    let info = bincode::deserialize(&serialized_info)?;
    Ok(info)
}

pub(crate) struct RoomPoller {
    action: Actions,
    cipher: ChaCha20Poly1305,
    verifying_key: VerifyingKey,
    room_fingerprint: String,
    conn_info_tx: mpsc::UnboundedSender<AugmentedInfo>,
}

impl RoomPoller {
    /// Long-lived function that polls the room for peer info.
    pub(crate) async fn run(self) {
        let mut interval = tokio::time::interval(ROOM_POLLING_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let me = self.action.whoami().await;
        loop {
            interval.tick().await;
            let mapping = match self.action.namespace(&self.room_fingerprint).await {
                Ok(nsr) => nsr.mapping,
                Err(e) => {
                    log::warn!("Failed to retrieve peers, will retry: {e}");
                    continue;
                }
            };
            for (person, encrypted_info) in mapping {
                if me == person {
                    continue;
                }
                let Ok(info) =
                    verify_and_decrypt(&self.cipher, &self.verifying_key, encrypted_info)
                else {
                    log::debug!(
                        "Failed to parse contents of response from {person:?} into AugmentedInfo."
                    );
                    continue;
                };
                log::trace!("Got info from {person:?}: {:?}", info);
                if let Err(e) = self.conn_info_tx.send(info) {
                    log::debug!("Failed to send received connection info from {person:?}: {e:#}");
                }
            }
        }
    }
}

fn hash_room_key(
    argon: &Argon2,
    room_name: &[u8],
    salt: &[u8],
    label: &'static str,
) -> anyhow::Result<[u8; 32]> {
    let mut key = [0u8; 32];
    argon
        .hash_password_into(room_name, salt, &mut key)
        .map_err(|error| anyhow::anyhow!("{label}: {error}"))?;
    Ok(key)
}

fn derive_room_keys(
    room_name: &str,
    token: &CancellationToken,
) -> anyhow::Result<([u8; 32], [u8; 32], [u8; 32])> {
    let argon = Argon2::default();
    let room_name = room_name.as_bytes();
    let encryption_key = hash_room_key(
        &argon,
        room_name,
        &ENCRYPTION_KEY_SALT,
        "room encryption key",
    )?;
    // Cancellation checks between hashes to avoid unnecessary time-consuming work.
    if token.is_cancelled() {
        anyhow::bail!("cancelled during key derivation");
    }
    let fingerprint_material =
        hash_room_key(&argon, room_name, &FINGERPRINT_SALT, "room fingerprint")?;
    if token.is_cancelled() {
        anyhow::bail!("cancelled during key derivation");
    }
    let signing_key_material = hash_room_key(&argon, room_name, &SIGNING_SALT, "room signing key")?;
    Ok((encryption_key, fingerprint_material, signing_key_material))
}

pub(crate) async fn construct_room_poller(
    action: Actions,
    room_name: &str,
    connection_info: veq::veq::ConnectionInfo,
    display_name: Option<String>,
    conn_info_tx: mpsc::UnboundedSender<AugmentedInfo>,
    app_event_tx: Option<mpsc::UnboundedSender<insanity_tui_adapter::AppEvent>>,
    token: CancellationToken,
) -> anyhow::Result<RoomPoller> {
    let room_name_owned = room_name.to_string();
    let argon_token = token.clone();
    let (encryption_key, fingerprint_material, signing_key_material) =
        tokio::task::spawn_blocking(move || derive_room_keys(&room_name_owned, &argon_token))
            .await
            .context("key derivation task failed")??;

    // Set up room encryption cipher
    let cipher = ChaCha20Poly1305::new(&encryption_key.into());

    // Make fingerprint (which will be used as key on baybridge)
    let room_fingerprint = blake3::hash(&fingerprint_material).to_string();
    log::debug!("Room fingerprint: {room_fingerprint}");
    if let Some(app_event_tx) = app_event_tx.clone()
        && let Err(e) = app_event_tx.send(insanity_tui_adapter::AppEvent::SetRoomFingerprint(
            room_fingerprint.clone(),
        ))
    {
        log::debug!("Failed to write room fingerprint to UI: {e}");
    }

    let signing_key = ed25519_dalek::SigningKey::from_bytes(&signing_key_material);
    let verifying_key = signing_key.verifying_key();

    // Write self to server.
    // TODO: handle default name better
    let display_name = display_name.clone().unwrap_or("missing_name".to_string());
    set_own_info(
        &action,
        &cipher,
        &signing_key,
        room_fingerprint.clone(),
        connection_info,
        display_name,
    )
    .await?;

    Ok(RoomPoller {
        action,
        cipher,
        verifying_key,
        room_fingerprint,
        conn_info_tx,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::run_until_cancelled;
    use baybridge::configuration::Configuration;
    use baybridge::connectors::{connection::Connection, http::HttpConnection};
    use std::time::Duration;

    async fn unreachable_actions(dir: &std::path::Path) -> Actions {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = url::Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let connection = Connection::Http(HttpConnection::new(url));
        let config = Configuration::new(dir.to_path_buf(), vec![connection]);
        config.init().await.unwrap();
        Actions::new(config)
    }

    #[tokio::test]
    async fn retrieve_peers_survives_failed_polls() {
        let dir = tempfile::tempdir().unwrap();
        let action = unreachable_actions(dir.path()).await;
        let cipher = ChaCha20Poly1305::new(&[0u8; 32].into());
        let verifying_key = SigningKey::from_bytes(&[1u8; 32]).verifying_key();
        let (tx, _rx) = mpsc::unbounded_channel();
        let poller = RoomPoller {
            action,
            cipher,
            verifying_key,
            room_fingerprint: "room".to_string(),
            conn_info_tx: tx,
        };
        let result = tokio::time::timeout(
            Duration::from_millis(2500),
            run_until_cancelled(poller.run(), CancellationToken::new()),
        )
        .await;
        assert!(result.is_err(), "loop exited: {result:?}");
    }
}
