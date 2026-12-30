//! How long a worker process has gone without sending a protocol message.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard, PoisonError,
    },
    time::Duration,
};

use tokio::time::Instant;

/// Shared by a worker's stdout reader, which records every frame, and the
/// resolve requests waiting on that worker, which give up after a long enough
/// silence.
#[derive(Debug)]
pub(crate) struct ReplyClock {
    /// When the last frame was handed to its job. `None` while the reader is
    /// still handing one over: a job that is slow to take its messages blocks
    /// the reader, and that isn't the worker's silence.
    last_frame: Mutex<Option<Instant>>,
    warned: AtomicBool,
    unresponsive: AtomicBool,
}

impl ReplyClock {
    pub(crate) fn new() -> Self {
        Self {
            last_frame: Mutex::new(Some(Instant::now())),
            warned: AtomicBool::new(false),
            unresponsive: AtomicBool::new(false),
        }
    }

    pub(crate) fn frame_received(&self) {
        *self.last_frame() = None;
    }

    pub(crate) fn frame_delivered(&self) {
        *self.last_frame() = Some(Instant::now());
    }

    /// Returns once the worker has sent nothing for `limit`, counted from
    /// `sent` or its last frame, whichever is later.
    pub(crate) async fn silence(&self, sent: Instant, limit: Duration) {
        loop {
            let remaining = limit.saturating_sub(self.quiet_since(sent).elapsed());
            if remaining.is_zero() {
                return;
            }
            // `sleep` caps huge durations, where `Instant + limit` would panic.
            tokio::time::sleep(remaining).await;
        }
    }

    /// True for the first caller only, so a process is warned about once.
    pub(crate) fn claim_warning(&self) -> bool {
        !self.warned.swap(true, Ordering::SeqCst)
    }

    /// Give up on this process. True for the first caller only, which is the
    /// one that has to kill it.
    pub(crate) fn claim_kill(&self) -> bool {
        !self.unresponsive.swap(true, Ordering::SeqCst)
    }

    /// Whether some resolve request already gave up on this process.
    pub(crate) fn is_unresponsive(&self) -> bool {
        self.unresponsive.load(Ordering::SeqCst)
    }

    fn quiet_since(&self, sent: Instant) -> Instant {
        self.last_frame().unwrap_or_else(Instant::now).max(sent)
    }

    fn last_frame(&self) -> MutexGuard<'_, Option<Instant>> {
        self.last_frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(120);

    /// How long `silence` takes while `activity` runs alongside it.
    async fn silence_with(clock: &ReplyClock, activity: impl std::future::Future) -> Duration {
        let sent = Instant::now();
        let silence = async {
            clock.silence(sent, LIMIT).await;
            sent.elapsed()
        };
        tokio::join!(silence, activity).0
    }

    #[tokio::test(start_paused = true)]
    async fn counts_from_the_request_when_the_worker_was_idle_before() {
        let clock = ReplyClock::new();
        tokio::time::sleep(LIMIT * 3).await;
        assert_eq!(silence_with(&clock, async {}).await, LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn every_frame_restarts_the_clock() {
        let clock = ReplyClock::new();
        let step = LIMIT / 2;
        let elapsed = silence_with(&clock, async {
            for _ in 0..5 {
                tokio::time::sleep(step).await;
                clock.frame_received();
                clock.frame_delivered();
            }
        })
        .await;
        assert_eq!(elapsed, step * 5 + LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_frame_still_being_delivered_is_not_silence() {
        let clock = ReplyClock::new();
        let elapsed = silence_with(&clock, async {
            clock.frame_received();
            tokio::time::sleep(LIMIT * 3).await;
            clock.frame_delivered();
        })
        .await;
        assert_eq!(elapsed, LIMIT * 4);
    }

    #[tokio::test(start_paused = true)]
    async fn an_enormous_limit_does_not_overflow() {
        let clock = ReplyClock::new();
        let silence = clock.silence(Instant::now(), Duration::MAX);
        assert!(tokio::time::timeout(LIMIT, silence).await.is_err());
    }

    #[test]
    fn warning_and_kill_are_each_claimed_once() {
        let clock = ReplyClock::new();
        assert!(clock.claim_warning() && !clock.claim_warning());
        assert!(!clock.is_unresponsive());
        assert!(clock.claim_kill() && !clock.claim_kill());
        assert!(clock.is_unresponsive());
    }
}
