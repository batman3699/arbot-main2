//! R52: the book is live only while the feed applies the pools' events.
//!
//! When BlockPI's credit ran out (2026-11-26) the feed's socket settled on
//! publicnode, which sent every head but about 1% of the logs. The book moved
//! only at its 30-minute reload, still Verified, and both engines armed on
//! prices up to 27 minutes old. Healthy, the feed applied 131 to 544 events
//! every 600 blocks (11-22..26, every hour); frozen, 1 to 3.

use apex_runtime::shadow::liveness::{Liveness, Restarts};

#[test]
fn the_window_is_two_minutes_of_blocks() {
    assert_eq!(Liveness::new(200).window(), 600);
    assert_eq!(Liveness::new(2_000).window(), 60);
}

#[test]
fn a_fresh_boot_is_live_until_a_whole_window_has_passed() {
    let l = Liveness::new(200);
    assert!(l.live(), "no head yet");
    assert_eq!(l.head(1_000), None);
    assert_eq!(l.head(1_599), None);
    assert!(l.live(), "599 blocks in: the book was just read");
    assert_eq!(l.head(1_600), Some(false), "a whole window and no event");
    assert!(!l.live());
    assert_eq!(l.head(1_601), None, "a change is reported once");
}

#[test]
fn twenty_events_in_the_window_keep_the_book_live_and_nineteen_do_not() {
    let l = Liveness::new(200);
    l.head(1_000);
    for b in 1_101..=1_120 {
        l.event(b);
    }
    assert_eq!(l.head(1_700), None, "blocks 1,101 to 1,120 are inside (1,100, 1,700]");
    assert!(l.live());
    assert_eq!(l.events(), 20);
    assert_eq!(l.head(1_701), Some(false), "1,101 has aged out: 19 left");
    assert_eq!(l.events(), 19);
    // Two bursts in block 1,702, as 1,102 ages out: 20 again.
    l.event(1_702);
    l.event(1_702);
    assert_eq!(l.head(1_702), Some(true));
    assert_eq!(l.events(), 20);
}

#[test]
fn the_healthy_minimum_stays_live_and_the_frozen_feed_does_not() {
    // 131 events over 600 blocks, the lowest any healthy five minutes saw.
    let healthy = Liveness::new(200);
    healthy.head(0);
    for b in 0..3_000u64 {
        if b * 131 / 600 != (b + 1) * 131 / 600 {
            healthy.event(b);
        }
        healthy.head(b);
        assert!(healthy.live(), "block {b}");
    }
    // Three events in 600 blocks, the most a frozen five minutes saw.
    let frozen = Liveness::new(200);
    frozen.head(0);
    for b in 0..3_000u64 {
        if b % 200 == 0 {
            frozen.event(b);
        }
        frozen.head(b);
    }
    assert!(!frozen.live());
}

// ------------------------------------------- R56: reconnecting a frozen feed

/// R56: on 2026-11-28 a publicnode session sent every head and none of the
/// logs from 07:22 UTC, and its socket never dropped: the book stayed frozen
/// until something reconnected the feed. It is reconnected at the head the
/// book is judged frozen, once.
#[test]
fn a_frozen_book_reconnects_the_feed_at_once() {
    let mut r = Restarts::new(600);
    assert!(!r.due(1_000, true));
    assert!(r.due(1_600, false));
    assert!(!r.due(1_601, false), "once, not at every head");
}

/// While the book stays frozen: again after 2, 4 and 8 windows, then every 15,
/// the full reload's half hour. Each reconnect reloads the whole book.
#[test]
fn while_the_book_stays_frozen_the_reconnects_back_off_to_half_an_hour() {
    let mut r = Restarts::new(600);
    let at: Vec<u64> = (1_600..60_000u64).filter(|&head| r.due(head, false)).collect();
    assert_eq!(at, vec![1_600, 2_800, 5_200, 10_000, 19_000, 28_000, 37_000, 46_000, 55_000]);
}

/// A book that moves again starts the count over: the next freeze reconnects
/// at once, and the one after two windows later.
#[test]
fn a_live_book_starts_the_back_off_over() {
    let mut r = Restarts::new(600);
    assert!(r.due(1_600, false));
    assert!(r.due(2_800, false));
    assert!(!r.due(3_000, true));
    assert!(r.due(3_001, false), "a new freeze: at once");
    assert!(!r.due(4_200, false));
    assert!(r.due(4_201, false), "two windows after it, not four");
}
