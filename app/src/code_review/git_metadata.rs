//! Share a small FIFO budget between the local git chips and review panes.
//! One watcher per worktree still lets a single event start dozens of git
//! processes. Only automatic local metadata reads use this budget.

use std::future::Future;

#[cfg(feature = "local_fs")]
use tokio::sync::Semaphore;

#[cfg(feature = "local_fs")]
static READS: Semaphore = Semaphore::const_new(2);

pub(super) async fn read<T>(scan: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    #[cfg(feature = "local_fs")]
    {
        read_with_limit(&READS, scan).await
    }
    #[cfg(not(feature = "local_fs"))]
    scan.await
}

#[cfg(feature = "local_fs")]
async fn read_with_limit<T>(
    slots: &Semaphore,
    scan: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    use std::time::Duration;

    use warpui::r#async::FutureExt as _;

    let _permit = slots.acquire().await?;
    // A stuck git child must not starve other repositories. Count time
    // running, never time queued. Git children are killed on future drop.
    scan.with_timeout(Duration::from_secs(60)).await?
}

#[cfg(all(test, feature = "local_fs"))]
mod tests {
    use futures::future::pending;
    use futures::poll;

    use super::*;

    #[tokio::test]
    async fn scans_queue_in_order_and_release_on_cancellation_or_error() {
        let slots = Semaphore::new(2);
        let hold = || Box::pin(read_with_limit(&slots, pending::<anyhow::Result<()>>()));
        let mut first = hold();
        let mut second = hold();
        assert!(poll!(&mut first).is_pending());
        assert!(poll!(&mut second).is_pending());
        assert_eq!(slots.available_permits(), 0);

        let mut cancelled = hold();
        let mut next = Box::pin(read_with_limit::<()>(&slots, async {
            anyhow::bail!("git failed")
        }));
        let mut last = Box::pin(read_with_limit(&slots, async { Ok(42) }));
        assert!(poll!(&mut cancelled).is_pending());
        assert!(poll!(&mut next).is_pending());
        assert!(poll!(&mut last).is_pending());
        drop(cancelled);
        drop(first);
        assert!(poll!(&mut last).is_pending());
        assert!(next.await.is_err());
        assert_eq!(last.await.unwrap(), 42);
        drop(second);
        assert_eq!(slots.available_permits(), 2);
    }
}
