use std::{collections::HashMap, time::Duration};

use anyhow::Context;
use baybridge::{
    client::{Actions, Expiry, Priority, encode_verifying_key},
    configuration::Configuration,
    models::Value,
};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::connection_manager::AugmentedInfo;

use chacha20poly1305::{
    ChaCha20Poly1305,
    aead::{Aead, AeadCore, KeyInit, OsRng},
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use argon2::Argon2;

use insanity_tui_adapter::AppEvent;

const ROOM_POLLING_INTERVAL: Duration = Duration::from_secs(1);
const ROOM_ENTRY_TTL: Duration = Duration::from_hours(12);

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

fn seal_info(
    cipher: &ChaCha20Poly1305,
    signing_key: &SigningKey,
    value: &[u8],
) -> anyhow::Result<Value> {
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

    Ok(bincode::serialize(&signed_value)?.into())
}

fn verify_and_decrypt(
    cipher: &ChaCha20Poly1305,
    verifying_key: &VerifyingKey,
    info: &Value,
) -> anyhow::Result<AugmentedInfo> {
    let signed: SignedValue =
        bincode::deserialize(info.as_bytes()).context("Failed to decode signed room entry")?;
    verifying_key
        .verify_strict(&signed.msg, &signed.signature)
        .context("Room entry signature verification failed")?;

    let encrypted: EncryptedValue =
        bincode::deserialize(&signed.msg).context("Failed to decode encrypted room entry")?;
    let nonce: [u8; 12] = encrypted
        .nonce
        .try_into()
        .map_err(|_| anyhow::anyhow!("Invalid room entry nonce length"))?;
    let plaintext = cipher
        .decrypt(&nonce.into(), encrypted.ciphertext.as_slice())
        .map_err(|_| anyhow::anyhow!("Failed to decrypt room entry"))?;
    bincode::deserialize(&plaintext).context("Failed to decode peer connection info")
}

pub(crate) struct RoomPoller {
    actions: Actions,
    room_fingerprint: String,
    publication: Value,
    watcher: PeerWatcher,
}

impl RoomPoller {
    pub(crate) async fn new(
        config: Configuration,
        keys: RoomKeys,
        connection_info: veq::veq::ConnectionInfo,
        display_name: Option<String>,
        conn_info_tx: mpsc::UnboundedSender<AugmentedInfo>,
        app_event_tx: Option<mpsc::UnboundedSender<AppEvent>>,
    ) -> anyhow::Result<Self> {
        config.init().await?;
        let RoomKeys {
            encryption_key,
            fingerprint_material,
            signing_key_material,
        } = keys;

        // Set up room encryption cipher
        let room_cipher = ChaCha20Poly1305::new(&encryption_key.into());

        // Make fingerprint (which will be used as key on baybridge)
        let room_fingerprint = blake3::hash(&fingerprint_material).to_string();
        log::debug!("Room fingerprint: {room_fingerprint}");
        if let Some(app_event_tx) = &app_event_tx
            && let Err(e) =
                app_event_tx.send(AppEvent::SetRoomFingerprint(room_fingerprint.clone()))
        {
            log::debug!("Failed to write room fingerprint to UI: {e}");
        }

        let signing_key = SigningKey::from_bytes(&signing_key_material);
        let verifying_key = signing_key.verifying_key();

        let actions = Actions::new(config);
        let my_public_key = actions.whoami().await;
        if let Some(tx) = app_event_tx {
            let my_public_key_base64 = encode_verifying_key(&my_public_key);
            if let Err(e) = tx.send(AppEvent::SetOwnPublicKey(my_public_key_base64)) {
                log::debug!("Failed to write own public key to UI: {e}");
            }
        }

        let my_info = AugmentedInfo {
            connection_info,
            display_name: display_name.unwrap_or_else(|| "missing_name".to_string()),
        };
        let publication = seal_info(&room_cipher, &signing_key, &bincode::serialize(&my_info)?)?;

        Ok(Self {
            actions,
            publication,
            room_fingerprint,
            watcher: PeerWatcher {
                me: my_public_key,
                cipher: room_cipher,
                verifying_key,
                conn_info_tx,
            },
        })
    }

    pub(crate) async fn run(self, token: CancellationToken) -> anyhow::Result<()> {
        let _guard = token.drop_guard_ref();
        tokio::select! {
            biased;
            // An Ok result disables this branch and leaves discovery running.
            Err(error) = publish(&self.actions, self.room_fingerprint.clone(), self.publication) => {
                Err(error).context("Failed to publish room entry")
            }
            _ = token.cancelled() => Ok(()),
            _ = self.watcher.watch_peers(&self.actions, &self.room_fingerprint) => Ok(()),
        }
    }
}

async fn publish(
    actions: &Actions,
    room_fingerprint: String,
    publication: Value,
) -> anyhow::Result<()> {
    actions
        .set()
        .name(room_fingerprint.into())
        .value(publication)
        .priority(Priority::Now)
        .expiry(Expiry::Ttl(ROOM_ENTRY_TTL))
        .call()
        .await
}

struct PeerWatcher {
    me: VerifyingKey,
    cipher: ChaCha20Poly1305,
    verifying_key: VerifyingKey,
    conn_info_tx: mpsc::UnboundedSender<AugmentedInfo>,
}

impl PeerWatcher {
    async fn watch_peers(self, actions: &Actions, room_fingerprint: &str) {
        let mut updates = actions.namespace_updates(room_fingerprint, ROOM_POLLING_INTERVAL);
        let mut previous = HashMap::new();
        while let Some(snapshot) = updates.next().await {
            for (person, value) in &snapshot.mapping {
                if person == &self.me || previous.get(person) == Some(value) {
                    continue;
                }
                let info = match verify_and_decrypt(&self.cipher, &self.verifying_key, value) {
                    Ok(info) => info,
                    Err(error) => {
                        log::debug!("Invalid room entry from {person:?}: {error:#}");
                        continue;
                    }
                };
                if self.conn_info_tx.send(info).is_err() {
                    log::debug!("Stopping room discovery because the peer receiver closed");
                    return;
                }
            }
            previous = snapshot.mapping;
        }
        log::warn!(
            "Room discovery stopped because the Baybridge namespace stream ended unexpectedly"
        );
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

#[derive(Clone, Copy)]
pub(crate) struct RoomKeys {
    encryption_key: [u8; 32],
    fingerprint_material: [u8; 32],
    signing_key_material: [u8; 32],
}

pub(crate) fn derive_room_keys(
    room_name: &str,
    token: &CancellationToken,
) -> anyhow::Result<RoomKeys> {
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
    Ok(RoomKeys {
        encryption_key,
        fingerprint_material,
        signing_key_material,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::{SHUTDOWN_TIMEOUT, supervise_children};
    use axum::{
        Json, Router,
        extract::Path,
        http::StatusCode,
        routing::{get, post},
    };
    use baybridge::configuration::{Connection, HttpConnection};
    use serde_json::{Value as Event, json};
    use tokio::{net::TcpListener, sync::oneshot, task::JoinSet};

    #[derive(Debug)]
    struct TestServer {
        address: std::net::SocketAddr,
        reads: mpsc::UnboundedReceiver<oneshot::Sender<Vec<Event>>>,
        writes: mpsc::UnboundedReceiver<(Event, oneshot::Sender<StatusCode>)>,
        tasks: JoinSet<()>,
    }

    impl TestServer {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (read_tx, reads) = mpsc::unbounded_channel();
            let (write_tx, writes) = mpsc::unbounded_channel();

            // Each request waits for the test to supply its response.
            let read = get(move |Path(room): Path<String>| async move {
                let (reply, response) = oneshot::channel();
                let _ = read_tx.send(reply);
                let events = response
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                Ok::<_, StatusCode>(Json(json!({"namespace": room, "events": events})))
            });
            let write = post(move |Json(event): Json<Event>| async move {
                let (reply, response) = oneshot::channel();
                let _ = write_tx.send((event, reply));
                response.await.unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
            });
            let app = Router::new()
                .route("/namespace/:room", read)
                .route("/keyspace/:key", write);
            let mut tasks = JoinSet::new();
            tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                address,
                reads,
                writes,
                tasks,
            }
        }

        async fn respond(&mut self, events: Vec<Event>) {
            self.reads.recv().await.unwrap().send(events).unwrap();
        }
    }

    struct TestRoom {
        _dir: tempfile::TempDir,
        poller: RoomPoller,
        peers: mpsc::UnboundedReceiver<AugmentedInfo>,
    }

    async fn test_room<const N: usize>() -> (TestRoom, [TestServer; N]) {
        let dir = tempfile::tempdir().unwrap();
        let mut servers = Vec::new();
        let mut connections = Vec::new();
        for _ in 0..N {
            let server = TestServer::start().await;
            let url = format!("http://{}", server.address);
            connections.push(Connection::Http(HttpConnection::new(url.parse().unwrap())));
            servers.push(server);
        }
        let config = Configuration::new(dir.path().to_owned(), connections);
        let (tx, peers) = mpsc::unbounded_channel();
        let keys = RoomKeys {
            encryption_key: [0; 32],
            signing_key_material: [1; 32],
            fingerprint_material: [2; 32],
        };
        let info = veq::veq::ConnectionInfo {
            addresses: Default::default(),
            public_key: veq::snow_types::SnowKeypair::new().unwrap().public(),
        };
        let poller = RoomPoller::new(config, keys, info, None, tx, None)
            .await
            .unwrap();
        (
            TestRoom {
                _dir: dir,
                poller,
                peers,
            },
            servers.try_into().unwrap(),
        )
    }

    // Capture real Baybridge publications without constructing wire events here.
    async fn peer() -> (AugmentedInfo, Event) {
        let (room, [mut server]) = test_room().await;
        let peer = room.poller;
        let info = verify_and_decrypt(
            &peer.watcher.cipher,
            &peer.watcher.verifying_key,
            &peer.publication,
        )
        .unwrap();
        let (result, event) = tokio::join!(
            publish(&peer.actions, peer.room_fingerprint, peer.publication),
            async {
                let (event, reply) = server.writes.recv().await.unwrap();
                reply.send(StatusCode::OK).unwrap();
                event
            }
        );
        result.unwrap();
        (info, event)
    }

    #[tokio::test]
    async fn streams_peers_while_other_requests_are_pending() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut room, [mut fast, mut slow]) = test_room().await;
            let (first_info, first) = peer().await;
            let (second_info, second) = peer().await;

            let token = CancellationToken::new();
            let task = tokio::spawn(room.poller.run(token.clone()));
            let (own, _slow_write) = slow.writes.recv().await.unwrap();
            let (copy, _fast_write) = fast.writes.recv().await.unwrap();
            let slow_read = slow.reads.recv().await.unwrap();
            assert_eq!(own, copy);
            // Both writes remain pending. Ignore self and the unchanged first peer.
            fast.respond(vec![own, first]).await;
            assert_eq!(room.peers.recv().await.unwrap(), first_info);
            slow_read.send(vec![second]).unwrap();
            assert_eq!(room.peers.recv().await.unwrap(), second_info);
            assert!(room.peers.is_empty());
            token.cancel();
            task.await.unwrap().unwrap();
        })
        .await
        .expect("blocked on pending requests");
    }

    #[tokio::test]
    async fn watcher_exit_cancels_pending_publication_without_cancelling_parent() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (room, [mut server]) = test_room().await;
            let (_, event) = peer().await;
            let parent = CancellationToken::new();
            let token = parent.child_token();
            let task = tokio::spawn(room.poller.run(token.clone()));
            let (_, _pending_write) = server.writes.recv().await.unwrap();
            drop(room.peers);
            server.respond(vec![event]).await;
            task.await.unwrap().unwrap();
            assert!(token.is_cancelled());
            assert!(!parent.is_cancelled());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn publication_failure_cancels_room_and_propagates_to_parent() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (room, [mut rejected, mut disconnected]) = test_room().await;
            disconnected.tasks.shutdown().await;
            let parent = CancellationToken::new();
            let token = parent.child_token();
            let mut children = JoinSet::new();
            children.spawn(room.poller.run(token.clone()));
            let (_, reply) = rejected.writes.recv().await.unwrap();
            let _pending_read = rejected.reads.recv().await.unwrap();
            reply.send(StatusCode::FORBIDDEN).unwrap();

            // Publication must shut discovery down even with a pending read.
            let error = supervise_children(children, &parent, SHUTDOWN_TIMEOUT)
                .await
                .unwrap();
            let message = format!("{error:#}");
            assert!(
                message.contains("Failed to publish room entry"),
                "{message}"
            );
            assert!(message.contains("403 Forbidden"), "{message}");
            assert!(!message.contains("/keyspace/"), "{message}");
            for server in [rejected, disconnected] {
                let address = server.address.to_string();
                assert!(message.contains(&address), "{message}");
            }
            assert!(token.is_cancelled());
            assert!(parent.is_cancelled());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn one_accepted_write_keeps_discovery_running_without_retrying_failed_writes() {
        tokio::time::timeout(Duration::from_secs(4), async {
            let (mut room, [mut failed, mut healthy]) = test_room().await;
            let (info, peer_event) = peer().await;
            let token = CancellationToken::new();
            let task = tokio::spawn(room.poller.run(token.clone()));
            let (event, write) = failed.writes.recv().await.unwrap();
            let (_, accepted) = healthy.writes.recv().await.unwrap();
            let entry = &event["inner"]["Set"];
            assert_eq!(
                entry["expires_at"].as_u64().unwrap() - entry["priority"].as_u64().unwrap(),
                Duration::from_hours(12).as_secs()
            );
            write.send(StatusCode::SERVICE_UNAVAILABLE).unwrap();
            accepted.send(StatusCode::OK).unwrap();
            // Drop the first read to return 503. Only GETs should be retried.
            drop(failed.reads.recv().await.unwrap());
            failed.respond(vec![]).await;
            failed.respond(vec![peer_event]).await;
            assert_eq!(room.peers.recv().await.unwrap(), info);
            assert!(failed.writes.is_empty());
            assert!(healthy.writes.is_empty());
            assert!(!token.is_cancelled());
            token.cancel();
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }
}
