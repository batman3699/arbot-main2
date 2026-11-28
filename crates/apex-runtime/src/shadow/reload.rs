//! The reload task's queue (R9, from what R3 learned).
//!
//! **One reload at a time, requests coalesced.** The feed asks for reloads —
//! a pool whose swap left its ladder, a `Mint` or `Burn`, a reorged log, a gap
//! — far faster than a reload completes, and the book refuses a read older
//! than one it holds, so concurrent reloads would race each other into
//! `ReloadError::Older`. Requests therefore accumulate here and the reload task
//! takes them all at once: a full request swallows any pool requests beside
//! it, and pool requests merge into one set.
//!
//! **A failed reload waits before it is asked for again (R56.1).** Half a
//! second, doubling to ten, and back to half a second once a reload succeeds.
//! Before, it was asked for again at the next head: on 2026-11-28, with
//! BlockPI out, the canary's boot retried a failed full reload about twice a
//! second for two minutes, and each try added to publicnode's 429s. Every
//! reconnect (R56) asks for a full reload, so each one paid the same. What
//! the feed asks for during the wait joins the failed work.

use alloy_primitives::Address;
use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// The wait after the first failed reload in a row.
pub const RETRY_FIRST: Duration = Duration::from_millis(500);
/// The longest wait: each failure in a row doubles it up to this.
pub const RETRY_MAX: Duration = Duration::from_secs(10);

/// One reload's worth of work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Work {
    /// Every pool the book was built over.
    Full,
    Pools(Vec<Address>),
}

#[derive(Debug, Default)]
struct Pending {
    full: bool,
    pools: BTreeSet<Address>,
}

#[derive(Debug)]
struct Retry {
    /// The wait the next failure sets.
    gap: Duration,
    /// No reload is taken before this.
    not_before: Option<Instant>,
}

impl Default for Retry {
    fn default() -> Self {
        Self { gap: RETRY_FIRST, not_before: None }
    }
}

#[derive(Debug, Default)]
pub struct ReloadQueue {
    pending: Mutex<Pending>,
    retry: Mutex<Retry>,
    wake: Notify,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ReloadQueue {
    fn with<R>(&self, f: impl FnOnce(&mut Pending) -> R) -> R {
        f(&mut lock(&self.pending))
    }

    pub fn request(&self, pools: impl IntoIterator<Item = Address>) {
        self.with(|p| p.pools.extend(pools));
        self.wake.notify_one();
    }

    pub fn request_full(&self) {
        self.with(|p| p.full = true);
        self.wake.notify_one();
    }

    /// A reload that failed: its work is asked for again, and nothing is taken
    /// until the returned wait has passed. Each failure in a row doubles the
    /// wait, up to [`RETRY_MAX`].
    pub fn failed(&self, work: Work) -> Duration {
        let wait = {
            let mut r = lock(&self.retry);
            let wait = r.gap;
            r.gap = (r.gap * 2).min(RETRY_MAX);
            r.not_before = Some(Instant::now() + wait);
            wait
        };
        match work {
            Work::Full => self.request_full(),
            Work::Pools(p) => self.request(p),
        }
        wait
    }

    /// A reload that succeeded: the next is taken at once, and the next
    /// failure waits [`RETRY_FIRST`].
    pub fn succeeded(&self) {
        *lock(&self.retry) = Retry::default();
    }

    /// Everything requested since the last take, as one reload.
    pub fn take(&self) -> Option<Work> {
        self.with(|p| {
            let pending = std::mem::take(p);
            if pending.full {
                Some(Work::Full)
            } else if pending.pools.is_empty() {
                None
            } else {
                Some(Work::Pools(pending.pools.into_iter().collect()))
            }
        })
    }

    /// Wait for work, after any wait a failed reload set. A request made
    /// between a `take` that found nothing and this wait is not lost: `Notify`
    /// keeps one permit.
    pub async fn next(&self) -> Work {
        loop {
            let not_before = lock(&self.retry).not_before;
            if let Some(at) = not_before {
                tokio::time::sleep_until(at).await;
            }
            if let Some(w) = self.take() {
                return w;
            }
            self.wake.notified().await;
        }
    }
}
