//! P1-4 (the audit of 2026-12-01): the send rate the sequencer takes.
//!
//! On 2026-11-02..03, Base's sequencer refused 1,038 of R39's 179,921 sends
//! with `http 429 Too Many Requests`. In the second before a 429 there were a
//! median 13 sends, against 3 in an ordinary second (R40.1's spec, "Facts").
//! The bursts were renewals: an engine renewed every arm armed in one pass
//! together, a window later, so sixteen senders renewed in one batch, and 64
//! would have sent 64 at once. Since P1-4 each sender's window ends on its
//! own phase ([`super::engine::window_end`]), so they renew a few at a time,
//! and what bursts remain (the first pass after a boot or a stall) are this
//! limiter's.
//!
//! [`SendLimiter`] holds every worker that sends to the endpoint to at most
//! `armed.live.send_rate_per_s` sends in any second: one limiter, shared by
//! both lanes, since both reach one sequencer from one host. A send it holds
//! is not dropped: the worker keeps it and sends it on a later head, as the
//! arm then stands ([`super::live`]). After a 429 nothing is sent for
//! [`REFUSED_HOLD_MS`], and the refused send waits its turn again.
//!
//! The rate is a sliding second, not a token bucket: a bucket of N refilling
//! at N a second lets 2N through in one second, which is what the sequencer
//! refused.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

/// The span the rate counts sends over.
pub const SECOND_MS: u64 = 1_000;
/// After a 429, how long nothing is sent.
pub const REFUSED_HOLD_MS: u64 = 1_000;

/// At most `per_s` sends in any second, shared by every worker that holds it.
/// `per_s` 0 is no limit, and no hold after a 429: the worker sends as it did
/// before P1-4.
pub struct SendLimiter {
    per_s: u32,
    state: Mutex<Window>,
}

#[derive(Default)]
struct Window {
    /// When each send in the last second went.
    sent: VecDeque<u64>,
    /// Nothing before this, after a 429.
    hold_until_ms: u64,
    refusals: u64,
}

impl Window {
    /// Forget the sends a second old at `now_ms`, then say whether one more
    /// fits.
    fn room(&mut self, per_s: u32, now_ms: u64) -> bool {
        while self.sent.front().is_some_and(|at| at.saturating_add(SECOND_MS) <= now_ms) {
            self.sent.pop_front();
        }
        now_ms >= self.hold_until_ms && self.sent.len() < per_s as usize
    }
}

impl std::fmt::Debug for SendLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendLimiter").field("per_s", &self.per_s).finish_non_exhaustive()
    }
}

impl SendLimiter {
    pub fn new(per_s: u32) -> Self {
        Self { per_s, state: Mutex::new(Window::default()) }
    }

    /// No limit: every send goes, as before P1-4.
    pub fn unlimited() -> Self {
        Self::new(0)
    }

    /// Sends a second at most; 0 is no limit.
    pub fn per_s(&self) -> u32 {
        self.per_s
    }

    /// Whether a send could go at `now_ms`. Nothing is counted.
    pub fn room(&self, now_ms: u64) -> bool {
        self.per_s == 0 || self.window().room(self.per_s, now_ms)
    }

    /// Counts a send at `now_ms` if it fits; whether it did. A worker calls
    /// this last, just before a send is written down.
    pub fn take(&self, now_ms: u64) -> bool {
        if self.per_s == 0 {
            return true;
        }
        let mut w = self.window();
        if !w.room(self.per_s, now_ms) {
            return false;
        }
        w.sent.push_back(now_ms);
        true
    }

    /// The endpoint answered 429 at `now_ms`: nothing goes for
    /// [`REFUSED_HOLD_MS`]. With no limit, nothing changes.
    pub fn refused(&self, now_ms: u64) {
        if self.per_s == 0 {
            return;
        }
        let mut w = self.window();
        w.hold_until_ms = w.hold_until_ms.max(now_ms.saturating_add(REFUSED_HOLD_MS));
        w.refusals += 1;
    }

    /// The 429s seen since boot, across every worker that holds this.
    pub fn refusals(&self) -> u64 {
        self.window().refusals
    }

    fn window(&self) -> std::sync::MutexGuard<'_, Window> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
