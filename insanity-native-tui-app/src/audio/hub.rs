use std::future::Future;
use std::sync::Arc;

use tokio::sync::broadcast;

use super::mixer::MAX_VOLUME;
#[cfg(feature = "encode-silence")]
use super::mixer::{QUIET_HANGOVER_CHUNKS, QUIET_RMS_THRESHOLD};
use insanity_core::audio::AudioFormat;
use insanity_core::audio::chunk::ChunkSource;
use insanity_core::audio::codec::ChunkEncoder;
use insanity_core::audio::config::AudioPipelineConfig;
use insanity_core::audio::transform::{
    ChannelMap, ChunkTransform, Gain, GainControl, Mute, MuteControl,
};
#[cfg(feature = "encode-silence")]
use insanity_core::audio::transform::{Hysteresis, RmsDetector, SilenceGate};

/// Broadcasts chunks
pub struct AudioInputHub<OutputT> {
    tx: broadcast::Sender<OutputT>,
    mute_control: Arc<MuteControl>,
    mic_gain_control: Arc<GainControl>,
}

impl<OutputT: Clone + Send + 'static> AudioInputHub<OutputT> {
    /// Builds the hub, returning both the hub and its task,
    /// which must be run by the caller.
    pub fn from_chunk_source<R, E, F>(
        mut source: R,
        audio_config: AudioPipelineConfig,
        rebuild: F,
    ) -> (Self, impl Future<Output = ()> + Send + 'static)
    where
        R: ChunkSource + Send + 'static,
        E: ChunkTransform<OutputT = Option<OutputT>> + Send + 'static,
        F: FnMut(&AudioFormat) -> Option<E> + Send + 'static,
    {
        let (mute, mute_control) = Mute::shared(false);
        let (mic_gain, mic_gain_control) = Gain::shared(100, MAX_VOLUME);
        let base = mute
            .chain(mic_gain)
            .chain(ChannelMap::capped(audio_config.channels()));
        #[cfg(feature = "encode-silence")]
        let mut transform = base.chain(SilenceGate::new(
            ChunkEncoder::new(rebuild, audio_config.frames()),
            Hysteresis::new(RmsDetector::new(QUIET_RMS_THRESHOLD), QUIET_HANGOVER_CHUNKS),
        ));
        #[cfg(not(feature = "encode-silence"))]
        let mut transform = base.chain(ChunkEncoder::new(rebuild, audio_config.frames()));
        let (tx, _) = broadcast::channel(32);
        let hub = Self {
            tx: tx.clone(),
            mute_control,
            mic_gain_control,
        };
        let hub_task = async move {
            while let Some(chunk) = source.next_chunk().await {
                let Some(frame) = transform.transform(chunk) else {
                    continue;
                };
                let _ = tx.send(frame);
            }
        };
        (hub, hub_task)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<OutputT> {
        self.tx.subscribe()
    }

    pub fn set_muted(&self, muted: bool) {
        self.mute_control.set(muted);
    }

    pub fn set_mic_volume(&self, volume: usize) {
        self.mic_gain_control.set(volume);
    }

    pub fn mic_volume(&self) -> usize {
        self.mic_gain_control.get()
    }
}
