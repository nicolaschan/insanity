use std::{
    collections::HashMap,
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    path::{Path, PathBuf},
};

use anyhow::Context;
use base64::{Engine, prelude::BASE64_URL_SAFE};
use bon::bon;
use insanity_core::user_input_event::{DenoiseSelection, UserInputEvent};
use insanity_tui_adapter::AppEvent;

use sha2::{Digest, Sha256};
use veq::{
    snow_types::SnowKeypair,
    veq::{ConnectionInfo, VeqSocket},
};

use std::str::FromStr;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::{
    audio::service::AudioHandles,
    managed_peer::{ConnectionStatus, ManagedPeer},
    room_handler,
    supervisor::{
        RunOutcome, SHUTDOWN_TIMEOUT, run_until_cancelled, run_with_cancellation,
        supervise_children,
    },
};

use baybridge::{
    client::Actions,
    connectors::{connection::Connection, http::HttpConnection},
};
use veq::snow_types::SnowPublicKey;

const DB_KEY_PRIVATE_KEY: &str = "private_key";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AugmentedInfo {
    pub connection_info: veq::veq::ConnectionInfo,
    pub display_name: String,
}

#[derive(clap::ValueEnum, Clone, Debug, serde::Deserialize)]
pub enum IpVersion {
    Ipv4,
    Ipv6,
    Dualstack,
}

pub struct ConnectionManager {
    base_dir: PathBuf,
    listen_port: u16,
    bridge_servers: Vec<String>,
    ip_version: IpVersion,
    room_name: Option<String>,
    display_name: Option<String>,
    cancellation_token: Option<CancellationToken>,
    app_event_sender: Option<mpsc::UnboundedSender<AppEvent>>,
    user_action_channel: Option<(
        mpsc::UnboundedSender<UserInputEvent>,
        mpsc::UnboundedReceiver<UserInputEvent>,
    )>,
    audio_ready: Option<oneshot::Receiver<AudioHandles>>,
}

#[bon]
impl ConnectionManager {
    #[builder]
    pub fn new(
        base_dir: PathBuf,
        listen_port: u16,
        bridge_servers: Vec<String>,
        ip_version: IpVersion,
        room_name: Option<String>,
        display_name: Option<String>,
        cancellation_token: Option<CancellationToken>,
        app_event_sender: Option<mpsc::UnboundedSender<AppEvent>>,
        user_action_channel: Option<(
            mpsc::UnboundedSender<UserInputEvent>,
            mpsc::UnboundedReceiver<UserInputEvent>,
        )>,
        audio_ready: Option<oneshot::Receiver<AudioHandles>>,
    ) -> Self {
        Self {
            base_dir,
            listen_port,
            bridge_servers,
            ip_version,
            room_name,
            display_name,
            cancellation_token,
            app_event_sender,
            user_action_channel,
            audio_ready,
        }
    }

    async fn bind_socket(
        base_dir: &Path,
        listen_port: u16,
        ip_version: IpVersion,
    ) -> anyhow::Result<VeqSocket> {
        // Create or open database and get keypair.
        let db_path = base_dir.join("connection_manager_data.sled");
        let keypair: SnowKeypair = tokio::task::spawn_blocking(move || {
            let db = sled::open(db_path)?;
            get_or_make_keypair(&db)
        })
        .await
        .context("keypair task failed")??;

        match ip_version {
            IpVersion::Ipv4 => {
                let v4_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, listen_port);
                VeqSocket::bind_with_keypair(&v4_addr.to_string(), keypair).await
            }
            IpVersion::Ipv6 => {
                let v6_addr = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, listen_port, 0, 0);
                VeqSocket::bind_with_keypair(&v6_addr.to_string(), keypair).await
            }
            IpVersion::Dualstack => {
                let v4_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, listen_port);
                // TODO: maybe have a better way for specifying both ipv4 and ipv6 listen ports simultaneously.
                let ipv6_listen_port = if listen_port == 0 { 0 } else { listen_port + 1 };
                let v6_addr = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, ipv6_listen_port, 0, 0);
                VeqSocket::dualstack_with_keypair(v4_addr, v6_addr, keypair).await
            }
        }
    }

    async fn get_audio_handles(
        audio_ready: Option<oneshot::Receiver<AudioHandles>>,
    ) -> anyhow::Result<AudioHandles> {
        match audio_ready {
            Some(ready) => ready
                .await
                .map_err(|_| anyhow::anyhow!("audio service ended before publishing handles")),
            None => anyhow::bail!("no audio service wired"),
        }
    }

    async fn join_room(
        &self,
        room_name: &str,
        connection_info: ConnectionInfo,
        conn_info_tx: mpsc::UnboundedSender<AugmentedInfo>,
        token: CancellationToken,
    ) -> anyhow::Result<room_handler::RoomPoller> {
        log::debug!(
            "Attempting to join room {room_name} on server {:?}.",
            self.bridge_servers
        );

        // Start up baybridge connection.
        let baybridge_datadir = self.base_dir.join("baybridge");
        let bridge_server_urls = self
            .bridge_servers
            .iter()
            .map(|s| url::Url::parse(s))
            .collect::<Result<Vec<_>, _>>()?;
        let connections = bridge_server_urls
            .into_iter()
            .map(|url| Connection::Http(HttpConnection::new(url)))
            .collect();
        let baybridge_config =
            baybridge::configuration::Configuration::new(baybridge_datadir.clone(), connections);
        baybridge_config.init().await?;

        let action = Actions::new(baybridge_config);

        // Query self and add to UI.
        if let Some(app_event_tx) = self.app_event_sender.clone() {
            let my_public_key = action.whoami().await;
            let my_public_key_base64 = BASE64_URL_SAFE.encode(my_public_key.as_bytes());
            if let Err(e) = app_event_tx.send(AppEvent::SetOwnPublicKey(my_public_key_base64)) {
                log::debug!("Failed to write own public key to UI: {e}");
            }
        }

        room_handler::construct_room_poller(
            action,
            room_name,
            connection_info,
            self.display_name.clone(),
            conn_info_tx,
            self.app_event_sender.clone(),
            token,
        )
        .await
    }

    async fn startup(
        mut self,
        token: CancellationToken,
    ) -> anyhow::Result<(
        VeqSocket,
        AudioHandles,
        mpsc::UnboundedReceiver<AugmentedInfo>,
        mpsc::UnboundedReceiver<UserInputEvent>,
        Option<room_handler::RoomPoller>,
        Option<mpsc::UnboundedSender<AppEvent>>,
    )> {
        let (socket, audio) = tokio::try_join!(
            Self::bind_socket(&self.base_dir, self.listen_port, self.ip_version.clone()),
            Self::get_audio_handles(self.audio_ready.take()),
        )?;

        let connection_info = socket.connection_info();
        log::debug!("Connection info: {:?}", connection_info);

        let (conn_info_tx, conn_info_rx) = mpsc::unbounded_channel::<AugmentedInfo>();

        let room = match &self.room_name {
            Some(room_name) => Some(
                self.join_room(room_name, connection_info, conn_info_tx, token.clone())
                    .await?,
            ),
            None => {
                log::debug!("Not joining any room.");
                None
            }
        };

        let (_, user_action_rx) = self
            .user_action_channel
            .take()
            .unwrap_or_else(mpsc::unbounded_channel);

        anyhow::Ok((
            socket,
            audio,
            conn_info_rx,
            user_action_rx,
            room,
            self.app_event_sender,
        ))
    }

    /// Long-lived connection service
    pub async fn run(self) -> anyhow::Result<()> {
        let token = self.cancellation_token.clone().unwrap_or_default();

        let (socket, audio, conn_info_rx, user_action_rx, room, app_event_tx) =
            match run_with_cancellation(self.startup(token.clone()), token.clone()).await {
                RunOutcome::Completed(Ok(parts)) => parts,
                RunOutcome::Completed(Err(error)) => {
                    token.cancel();
                    return Err(error);
                }
                RunOutcome::Cancelled => return Ok(()),
            };

        let mut children: JoinSet<anyhow::Result<()>> = JoinSet::new();
        children.spawn(run_until_cancelled(
            run_peer_loop(
                socket.clone(),
                conn_info_rx,
                user_action_rx,
                app_event_tx,
                audio,
            ),
            token.clone(),
        ));
        if let Some(poller) = room {
            children.spawn(run_until_cancelled(poller.run(), token.clone()));
        }

        let cause = supervise_children(children, &token, SHUTDOWN_TIMEOUT).await;

        match cause {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// Receives peer connection info and user actions. Never returns.
async fn run_peer_loop(
    socket: veq::veq::VeqSocket,
    mut conn_info_rx: mpsc::UnboundedReceiver<AugmentedInfo>,
    mut user_action_rx: mpsc::UnboundedReceiver<UserInputEvent>,
    app_event_tx: Option<mpsc::UnboundedSender<AppEvent>>,
    audio: AudioHandles,
) {
    let mut managed_peers: HashMap<uuid::Uuid, ManagedPeer> = HashMap::new();
    loop {
        tokio::select! {
            Some(augmented_info) = conn_info_rx.recv() => {
                if socket.connection_info().public_key == augmented_info.connection_info.public_key {
                    // Don't try to connect to self.
                    continue;
                }
                let id = snow_public_keys_to_uuid(&socket.connection_info().public_key, &augmented_info.connection_info.public_key);
                if let Some(managed_peer) = update_peer_info(
                    id, augmented_info,
                    socket.clone(),
                    app_event_tx.clone(),
                    &mut managed_peers,
                    audio.clone()) {
                    log::debug!("Updated peer info for {id} to: {:?}", managed_peer.info());
                    log::debug!("(Re)Connecting to peer {id}.");
                    reconnect(managed_peer).await;
                }
            },
            Some(user_action) = user_action_rx.recv() => {
                if let Err(e) = handle_user_action(user_action, &audio, app_event_tx.clone(), &mut managed_peers).await {
                    log::debug!("Failed to handle user action: {:?}", e);
                }
            }
            // Both channels closed --> park to ensure long-lived function.
            else => std::future::pending::<()>().await,
        }
    }
}

async fn reconnect(managed_peer: ManagedPeer) {
    match managed_peer.connection_status() {
        ConnectionStatus::Disabled => {
            managed_peer.enable();
        }
        ConnectionStatus::Connecting | ConnectionStatus::Connected => {
            match managed_peer.disable().await {
                Ok(()) => {
                    managed_peer.enable();
                }
                Err(e) => {
                    log::debug!("Failed to disable peer, so couldn't re-enable: {:?}", e);
                }
            }
        }
    }
}

/// Returns Some containing the old peer and the updated peer, or None if no peer updated.
fn update_peer_info(
    id: uuid::Uuid,
    new_info: AugmentedInfo,
    socket: veq::veq::VeqSocket,
    app_event_tx: Option<mpsc::UnboundedSender<AppEvent>>,
    managed_peers: &mut HashMap<uuid::Uuid, ManagedPeer>,
    audio: AudioHandles,
) -> Option<ManagedPeer> {
    match managed_peers.get_mut(&id) {
        Some(current_managed_peer) => {
            // If already have this peer, update the managed peer as necessary.
            if current_managed_peer.info() != new_info {
                current_managed_peer.set_info(new_info);
                Some(current_managed_peer.clone())
            } else {
                None
            }
        }
        None => {
            // If new peer, add to managed peers.
            let managed_peer = ManagedPeer::builder()
                .id(id)
                .connection_info(new_info.connection_info)
                .socket(socket)
                .maybe_app_event_tx(app_event_tx)
                .display_name(new_info.display_name)
                .denoise(DenoiseSelection::default())
                .volume(100)
                .hub(audio.hub)
                .client(audio.output.client.clone())
                .build();
            managed_peers.insert(id, managed_peer.clone());
            Some(managed_peer)
        }
    }
}

async fn handle_user_action(
    user_action: UserInputEvent,
    audio: &AudioHandles,
    app_event_tx: Option<mpsc::UnboundedSender<AppEvent>>,
    managed_peers: &mut HashMap<uuid::Uuid, ManagedPeer>,
) -> anyhow::Result<()> {
    match user_action {
        UserInputEvent::SetDenoise(id, denoise_selection) => {
            let id = uuid::Uuid::from_str(&id)?;
            if let Some(peer) = managed_peers.get(&id) {
                peer.set_denoise(denoise_selection)?;
            }
        }
        UserInputEvent::DisablePeer(id) => {
            let id = uuid::Uuid::from_str(&id)?;
            if let Some(peer) = managed_peers.get(&id) {
                peer.disable().await?;
            }
        }
        UserInputEvent::EnablePeer(id) => {
            let id = uuid::Uuid::from_str(&id)?;
            if let Some(peer) = managed_peers.get(&id) {
                peer.enable();
            }
        }
        UserInputEvent::SetVolume(id, volume) => {
            let id = uuid::Uuid::from_str(&id)?;
            if let Some(peer) = managed_peers.get(&id) {
                peer.set_volume(volume)?;
            }
        }
        UserInputEvent::SetSpeakerVolume(volume) => {
            audio.output.set_speaker_volume(volume);
            let clamped = audio.output.speaker_volume();
            if let Some(app_event_tx) = app_event_tx
                && let Err(e) = app_event_tx.send(AppEvent::SetSpeakerVolume(clamped))
            {
                log::debug!("Failed to send speaker volume event: {:?}", e);
            }
        }
        UserInputEvent::SetMicVolume(volume) => {
            audio.hub.set_mic_volume(volume);
            let clamped = audio.hub.mic_volume();
            if let Some(app_event_tx) = app_event_tx
                && let Err(e) = app_event_tx.send(AppEvent::SetMicVolume(clamped))
            {
                log::debug!("Failed to send mic volume event: {:?}", e);
            }
        }
        UserInputEvent::SendMessage(message) => {
            for peer in managed_peers.values() {
                if let Err(e) = peer.send_message(message.clone()) {
                    log::debug!("Failed to send message to a peer: {:?}", e);
                }
            }
        }
        UserInputEvent::SetMuteSelf(is_muted) => {
            audio.hub.set_muted(is_muted);
            if let Some(app_event_tx) = app_event_tx
                && let Err(e) = app_event_tx.send(AppEvent::MuteSelf(is_muted))
            {
                log::debug!("Failed to send mute self event: {:?}", e);
            }
        }
    }
    Ok(())
}

// This converts snow public keys to strings and then does what
// onion_addresses_to_uuid from the old code did.
// Absolutely no clue what this is for.
// TODO: why
fn snow_public_keys_to_uuid(key1: &SnowPublicKey, key2: &SnowPublicKey) -> uuid::Uuid {
    let key1_str = key1.clone().base64().to_string();
    let key2_str = key2.clone().base64().to_string();

    let lower_str = std::cmp::min(key1_str.clone(), key2_str.clone());
    let higher_str = std::cmp::max(key1_str, key2_str);

    let mut hasher = Sha256::new();
    hasher.update(lower_str.as_bytes());
    hasher.update(higher_str.as_bytes());
    let result = hasher.finalize();
    let mut dest = [0u8; 16];
    dest.clone_from_slice(&result[0..16]);
    uuid::Uuid::from_bytes(dest)
}

fn get_or_make_keypair(db: &sled::Db) -> anyhow::Result<SnowKeypair> {
    match db
        .get(DB_KEY_PRIVATE_KEY)?
        .and_then(|v| bincode::deserialize::<SnowKeypair>(&v).ok())
    {
        Some(keypair) => {
            log::info!(
                "Found keypair in database. Public Key: {:?}",
                keypair.public()
            );
            Ok(keypair)
        }
        None => {
            log::info!("No keypair found in db, generating one");
            let keypair = SnowKeypair::new().expect("Failed to generate keypair");
            db.insert(DB_KEY_PRIVATE_KEY, bincode::serialize(&keypair)?)?;
            Ok(keypair)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Startup failure must propagate the original error and cancel the
    /// token so sibling services shut down. The base dir is a file so
    /// `sled::open` fails immediately, before any socket, STUN, or audio
    /// work, keeping the test fast and hermetic.
    #[tokio::test]
    async fn run_returns_startup_error_and_cancels_token() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("not-a-dir");
        std::fs::write(&file_path, b"junk").unwrap();

        let token = CancellationToken::new();
        let result = ConnectionManager::builder()
            .base_dir(file_path)
            .listen_port(0)
            .bridge_servers(vec![])
            .ip_version(IpVersion::Dualstack)
            .cancellation_token(token.clone())
            .build()
            .run()
            .await;

        assert!(result.is_err());
        assert!(token.is_cancelled());
    }
}
