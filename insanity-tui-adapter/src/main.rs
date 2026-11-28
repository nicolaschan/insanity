use insanity_core::user_input_event::{DenoiseSelection, UserInputEvent};
use insanity_tui_adapter::{AppEvent, Peer, PeerState, TuiServiceConfig, run_tui_service};
use std::{collections::BTreeMap, error::Error};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let token = CancellationToken::new();
    let signal_token = token.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.ok();
        signal_token.cancel();
    });

    let (user_action_tx, mut user_action_rx) = tokio::sync::mpsc::unbounded_channel();
    let (app_event_tx, app_event_rx) = tokio::sync::mpsc::unbounded_channel();

    let mut peers = BTreeMap::new();
    peers.insert(
        "francis",
        Peer::new(
            "francis".to_string(),
            None,
            PeerState::Disconnected,
            DenoiseSelection::None,
            100,
        ),
    );
    peers.insert(
        "nicolas",
        Peer::new(
            "nicolas".to_string(),
            None,
            PeerState::Connected("hi".to_string()),
            DenoiseSelection::None,
            100,
        ),
    );
    peers.insert(
        "randall",
        Peer::new(
            "randall".to_string(),
            None,
            PeerState::Disabled,
            DenoiseSelection::Nnnoiseless,
            100,
        ),
    );
    peers.insert(
        "neelay",
        Peer::new(
            "neelay".to_string(),
            None,
            PeerState::Connecting("bruh".to_string()),
            DenoiseSelection::Nnnoiseless,
            100,
        ),
    );

    for peer in peers.values() {
        app_event_tx.send(AppEvent::AddPeer(peer.clone()))?;
    }

    let echo_tx = app_event_tx.clone();
    tokio::spawn(async move {
        while let Some(event) = user_action_rx.recv().await {
            let _ = match event {
                UserInputEvent::SetDenoise(peer_id, selection) => {
                    echo_tx.send(AppEvent::SetPeerDenoise(peer_id, selection))
                }
                UserInputEvent::DisablePeer(peer_id) => echo_tx.send(AppEvent::AddPeer(
                    peers
                        .get(&peer_id.as_str())
                        .unwrap()
                        .clone()
                        .with_state(PeerState::Disabled),
                )),
                UserInputEvent::EnablePeer(peer_id) => echo_tx.send(AppEvent::AddPeer(
                    peers
                        .get(&peer_id.as_str())
                        .unwrap()
                        .clone()
                        .with_state(PeerState::Disconnected),
                )),
                UserInputEvent::SetVolume(peer_id, volume) => {
                    echo_tx.send(AppEvent::SetPeerVolume(peer_id, volume))
                }
                UserInputEvent::SetSpeakerVolume(volume) => {
                    echo_tx.send(AppEvent::SetSpeakerVolume(volume))
                }
                UserInputEvent::SetMicVolume(volume) => {
                    echo_tx.send(AppEvent::SetMicVolume(volume))
                }
                UserInputEvent::SendMessage(_message) => Ok(()),
                UserInputEvent::SetMuteSelf(muted) => echo_tx.send(AppEvent::MuteSelf(muted)),
            };
        }
    });

    let config = TuiServiceConfig {
        servers: vec!["https://demo.example".to_string()],
        room: Some("demo".to_string()),
        display_name: Some("demo-user".to_string()),
    };
    run_tui_service(token, config, user_action_tx, (app_event_tx, app_event_rx)).await?;
    Ok(())
}
