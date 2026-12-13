use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// If child shutdown takes longer than this, then supervisor aborts child.
pub const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Waits on child tasks `children` until either a child fails or the
/// given token is cancelled, upon which all other children are sent
/// the shutdown signal via `token.cancel()`. Children are given
/// time to shutdown and are aborted if they exceed the given timeout.
/// If shutdown is due to a child's failure, then the first failure
/// reason is returned.
pub async fn supervise_children(
    mut children: JoinSet<anyhow::Result<()>>,
    token: &CancellationToken,
    child_shutdown_timeout: std::time::Duration,
) -> Option<anyhow::Error> {
    let mut cause: Option<anyhow::Error> = None;
    while !children.is_empty() && cause.is_none() && !token.is_cancelled() {
        tokio::select! {
            biased;
            result = children.join_next() => {
                match result {
                    None | Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(error))) => {
                        cause = Some(error);
                        token.cancel();
                    }
                    Some(Err(error)) => {
                        cause = Some(error.into());
                        token.cancel();
                    }
                }
            }
            _ = token.cancelled() => {}
        }
    }

    token.cancel();
    let drained = tokio::time::timeout(child_shutdown_timeout, async {
        while let Some(result) = children.join_next().await {
            if cause.is_none() {
                cause = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(error),
                    Err(error) => Some(error.into()),
                };
            }
        }
    })
    .await;
    if drained.is_err() {
        children.abort_all();
    }
    cause
}

pub enum RunOutcome<T> {
    Completed(T),
    Cancelled,
}

/// Runs `future` until it completes or `token` is cancelled, reporting
/// which happened.
pub async fn run_with_cancellation<T>(
    future: impl std::future::Future<Output = T> + Send,
    token: CancellationToken,
) -> RunOutcome<T> {
    tokio::select! {
        biased;
        value = future => RunOutcome::Completed(value),
        _ = token.cancelled() => RunOutcome::Cancelled,
    }
}

/// Runs a future until cancellation or completion and reports success.
/// Intended for long-lived futures (ones that never complete).
pub async fn run_until_cancelled(
    future: impl std::future::Future<Output = ()> + Send + 'static,
    token: CancellationToken,
) -> anyhow::Result<()> {
    let _ = run_with_cancellation(future, token).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn supervise_returns_first_fatal_cause_and_cancels() {
        let token = CancellationToken::new();
        let mut children = JoinSet::new();
        children.spawn(async { Err::<(), anyhow::Error>(anyhow::anyhow!("boom")) });
        children.spawn({
            let token = token.clone();
            async move {
                token.cancelled().await;
                Ok(())
            }
        });

        let cause = supervise_children(children, &token, std::time::Duration::from_secs(2)).await;

        let error = cause.expect("fatal child error must be preserved");
        assert!(format!("{error:#}").contains("boom"));
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn supervise_returns_none_on_external_cancel() {
        let token = CancellationToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            canceller.cancel();
        });

        let mut children = JoinSet::new();
        children.spawn({
            let token = token.clone();
            async move {
                token.cancelled().await;
                Ok(())
            }
        });

        let cause = supervise_children(children, &token, std::time::Duration::from_secs(2)).await;

        assert!(cause.is_none());
    }
}
