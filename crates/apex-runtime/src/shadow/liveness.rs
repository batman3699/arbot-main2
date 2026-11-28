//! R52: whether the book is live — the feed applying the pools' events, not
//! only delivering heads.
//!
//! When BlockPI's credit ran out on 2026-11-26 the feed's socket settled on
//! publicnode, which sent every head but about 1% of the logs. The book then
//! moved only at its 30-minute full reload, still `Verified`, and both engines
//! armed on prices up to 27 minutes old: R39 sent those arms live, and the
//! sized lane's evaluator judged them as fires with nothing to trade. Healthy,
//! the feed applied 131 to 544 events every 600 blocks (2026-11-22..26, at
//! every hour of the day); frozen, 1 to 3. [`MIN_EVENTS`] sits well inside
//! that gap.
//!
//! An event is one burst of applied log writes (`live::feed`'s `Effect::Event`);
//! reloads write the book without one, so a reload alone never reads as live.
//!
//! R56: a frozen book also reconnects the feed ([`Restarts`]). On 2026-11-28
//! a publicnode session sent every head and none of the logs from 07:22 UTC,
//! and its socket never dropped; the session before it had sent them for 25
//! minutes, so a new session is worth asking for.

use std::collections::VecDeque;
use std::sync::Mutex;

/// The stretch of chain the events are counted over: two minutes.
pub const WINDOW_MS: u64 = 120_000;
/// Fewer events than this in the window, once a whole window has passed since
/// the first head, and the book is frozen.
pub const MIN_EVENTS: usize = 20;
/// Events held at most: a feed that delivers events without heads cannot grow
/// the count without bound.
const MAX_HELD: usize = 100_000;

#[derive(Debug)]
pub struct Liveness {
    window: u64,
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    /// The blocks of the events applied, oldest first.
    events: VecDeque<u64>,
    /// The newest head, and the first one seen.
    head: Option<u64>,
    first: Option<u64>,
    live: bool,
}

impl Liveness {
    /// The window in `block_time_ms` blocks: 600 at 200 ms.
    pub fn new(block_time_ms: u64) -> Self {
        let window = WINDOW_MS / block_time_ms.max(1);
        Self { window, inner: Mutex::new(Inner { events: VecDeque::new(), head: None, first: None, live: true }) }
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn window(&self) -> u64 {
        self.window
    }

    /// One event applied, at its block.
    pub fn event(&self, block: u64) {
        let mut g = self.inner();
        if g.events.len() == MAX_HELD {
            g.events.pop_front();
        }
        g.events.push_back(block);
    }

    /// A head. `Some` with the new state when it changed: the book stopped or
    /// started moving.
    pub fn head(&self, number: u64) -> Option<bool> {
        let mut g = self.inner();
        let head = g.head.map_or(number, |h| h.max(number));
        let first = *g.first.get_or_insert(number);
        g.head = Some(head);
        let from = head.saturating_sub(self.window);
        while g.events.front().is_some_and(|b| *b <= from) {
            g.events.pop_front();
        }
        // The book is read whole at boot: live until a whole window has passed.
        let live = head - first < self.window || g.events.len() >= MIN_EVENTS;
        (live != g.live).then(|| {
            g.live = live;
            live
        })
    }

    pub fn live(&self) -> bool {
        self.inner().live
    }

    /// The events counted in the window as of the last head.
    pub fn events(&self) -> usize {
        self.inner().events.len()
    }
}

/// R56: windows waited after the first reconnect, if the book is still frozen.
pub const RESTART_FIRST_WAIT_WINDOWS: u64 = 2;
/// R56: the longest wait between reconnects, in windows: 15 is the full
/// reload's half hour at 200 ms blocks. Each reconnect reloads the whole book.
pub const RESTART_MAX_WAIT_WINDOWS: u64 = 15;

/// R56: when the feed is reconnected while the book is frozen: at the head it
/// is judged frozen, then after 2, 4 and 8 windows, then every 15. A live book
/// starts the count over.
#[derive(Debug)]
pub struct Restarts {
    window: u64,
    wait: u64,
    next: Option<u64>,
}

impl Restarts {
    /// `window`: the liveness window, in blocks ([`Liveness::window`]).
    pub const fn new(window: u64) -> Self {
        Self { window, wait: window * RESTART_FIRST_WAIT_WINDOWS, next: None }
    }

    /// At head `head`, with the book `live` or not: whether to reconnect now.
    pub fn due(&mut self, head: u64, live: bool) -> bool {
        if live {
            *self = Self::new(self.window);
            return false;
        }
        match self.next {
            Some(at) if head < at => false,
            Some(_) => {
                self.wait = (self.wait * 2).min(self.window * RESTART_MAX_WAIT_WINDOWS);
                self.next = Some(head.saturating_add(self.wait));
                true
            }
            None => {
                self.next = Some(head.saturating_add(self.wait));
                true
            }
        }
    }
}
