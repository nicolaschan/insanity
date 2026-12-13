use std::future::Future;
use std::sync::Arc;

use anyhow::Context;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::cpal_stream_receiver::{InputStats, start_input};
use super::hub::AudioInputHub;
use super::mixer::format_audio_interval;
use super::output::{AudioOutput, OutputOwner, run_output_owner, start_output};

use super::stream_errors;
use crate::audio::codec::rebuild_opus_encoder;
use crate::supervisor::{
    RunOutcome, SHUTDOWN_TIMEOUT, run_until_cancelled, run_with_cancellation, supervise_children,
};
use insanity_core::audio::codec::EncodedChunk;
use insanity_core::audio::config::AudioPipelineConfig;

const AUDIO_METRICS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Clone)]
pub struct AudioHandles {
    pub(crate) hub: Arc<AudioInputHub<EncodedChunk>>,
    pub(crate) output: AudioOutput,
}

/// Builds the default input/output streams, hub, and mixer owner.
async fn build_audio_handles(
    audio_config: AudioPipelineConfig,
) -> anyhow::Result<(
    AudioHandles,
    Arc<InputStats>,
    impl Future<Output = ()> + Send + 'static,
    OutputOwner,
)> {
    let (input_result, output_result) = tokio::join!(
        tokio::task::spawn_blocking(move || start_input(audio_config)),
        tokio::task::spawn_blocking(move || start_output(audio_config)),
    );
    let input = input_result.context("input start task failed")?;
    let (output, owner) = output_result.context("output start task failed")?;
    log::info!(
        "Audio started: pipeline=({}ch {}Hz frames={})",
        audio_config.channels(),
        audio_config.sample_rate(),
        audio_config.frames(),
    );
    let (hub, pump) =
        AudioInputHub::from_chunk_source(input.source, audio_config, rebuild_opus_encoder);
    let handles = AudioHandles {
        hub: Arc::new(hub),
        output,
    };
    Ok((handles, input.stats, pump, owner))
}

/// Long-lived service that periodically logs audio pipeline metrics.
async fn run_audio_metrics(output: AudioOutput, input_stats: Arc<InputStats>) {
    let mut prev = output
        .client
        .snapshot()
        .await
        .map(|(snapshot, _)| snapshot)
        .unwrap_or_default();
    let mut prev_dropped = output.client.dropped();
    let mut prev_underruns = output.stats.underruns();
    let mut prev_overruns = output.stats.overruns();
    let mut prev_input_errors = stream_errors::input_errors();
    let mut prev_output_errors = stream_errors::output_errors();
    let mut prev_input_overruns = input_stats.overruns();
    let mut ticker = tokio::time::interval(AUDIO_METRICS_INTERVAL);
    loop {
        ticker.tick().await;
        if let Some((current, peers)) = output.client.snapshot().await {
            let dropped = output.client.dropped();
            let ring_underruns = output.stats.underruns();
            let ring_overruns = output.stats.overruns();
            let line = format_audio_interval(
                &prev,
                &current,
                output.stats.avg_nanos(),
                peers,
                dropped.saturating_sub(prev_dropped),
                ring_underruns.saturating_sub(prev_underruns),
                ring_overruns.saturating_sub(prev_overruns),
            );
            log::info!("{line}");
            prev = current;
            prev_dropped = dropped;
            prev_underruns = ring_underruns;
            prev_overruns = ring_overruns;
        }
        let input_errors = stream_errors::input_errors();
        let output_errors = stream_errors::output_errors();
        let new_input = input_errors.since(prev_input_errors);
        let new_output = output_errors.since(prev_output_errors);
        if !new_input.is_zero() || !new_output.is_zero() {
            log::warn!(
                "cpal stream errors in last {}s: input xruns={} other={} output xruns={} other={}",
                AUDIO_METRICS_INTERVAL.as_secs(),
                new_input.xruns,
                new_input.other,
                new_output.xruns,
                new_output.other,
            );
        }
        prev_input_errors = input_errors;
        prev_output_errors = output_errors;
        let input_overruns = input_stats.overruns();
        let new_overruns = input_overruns.saturating_sub(prev_input_overruns);
        if new_overruns > 0 {
            log::warn!(
                "dropped {new_overruns} input samples (capture overrun) in last {}s",
                AUDIO_METRICS_INTERVAL.as_secs(),
            );
        }
        prev_input_overruns = input_overruns;
    }
}

/// Long-lived audio service: owns hub pump, mixer owner, and metrics.
pub async fn run_audio_service(
    token: CancellationToken,
    ready_tx: oneshot::Sender<AudioHandles>,
) -> anyhow::Result<()> {
    let (handles, input_stats, pump, owner) = match run_with_cancellation(
        build_audio_handles(AudioPipelineConfig::default()),
        token.clone(),
    )
    .await
    {
        RunOutcome::Completed(Ok(parts)) => parts,
        RunOutcome::Completed(Err(error)) => {
            token.cancel();
            return Err(error);
        }
        RunOutcome::Cancelled => return Ok(()),
    };
    let _ = ready_tx.send(handles.clone());

    let mut children: JoinSet<anyhow::Result<()>> = JoinSet::new();
    children.spawn(run_until_cancelled(pump, token.clone()));
    children.spawn(run_until_cancelled(run_output_owner(owner), token.clone()));
    children.spawn(run_until_cancelled(
        run_audio_metrics(handles.output.clone(), input_stats),
        token.clone(),
    ));

    let cause = supervise_children(children, &token, SHUTDOWN_TIMEOUT).await;
    match cause {
        Some(error) => Err(error),
        None => Ok(()),
    }
}
