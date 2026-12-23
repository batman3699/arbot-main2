//! P1-4 (the audit of 2026-12-01): the send rate. At most `per_s` sends in
//! any second, counted only when a send goes; a second of nothing after a
//! 429; and with no limit, every send, as before.

use apex_runtime::armed::rate::{SendLimiter, REFUSED_HOLD_MS, SECOND_MS};

const T0: u64 = 1_792_886_400_000;

#[test]
fn at_most_the_rate_in_any_second() {
    let rate = SendLimiter::new(10);
    for i in 0..10 {
        assert!(rate.take(T0 + i), "send {i}");
    }
    assert!(!rate.take(T0 + 10), "an eleventh in the same second");
    assert!(!rate.take(T0 + 999), "the first is still inside the second");
    assert!(rate.take(T0 + 1_000), "the first has left it");
    assert!(!rate.take(T0 + 1_000), "and only the first");
}

/// The second slides: five at 0 ms and five at 500 ms let five more go at
/// 1,000 ms and five at 1,500 ms, never ten at once.
#[test]
fn the_second_slides() {
    let rate = SendLimiter::new(10);
    let sent = |at: u64, n: usize| (0..n).filter(|_| rate.take(at)).count();
    assert_eq!(sent(T0, 5) + sent(T0 + 500, 5), 10);
    assert_eq!(sent(T0 + 1_000, 10), 5);
    assert_eq!(sent(T0 + 1_499, 10), 0);
    assert_eq!(sent(T0 + 1_500, 10), 5);
}

/// A bucket of ten refilling at ten a second would pass twenty in one
/// second, past the sequencer's 13. Asked every 7 ms for ten seconds, no
/// second holds more than ten, and the rate is still used.
#[test]
fn no_second_ever_holds_more_than_the_rate() {
    let rate = SendLimiter::new(10);
    let sent: Vec<u64> = (0..10_000u64).step_by(7).map(|t| T0 + t).filter(|t| rate.take(*t)).collect();
    for (i, t) in sent.iter().enumerate() {
        let within = sent[i..].iter().take_while(|u| **u < t + SECOND_MS).count();
        assert!(within <= 10, "{within} sends in the second from {t}");
    }
    assert!(sent.len() >= 95, "ten a second for ten seconds: {}", sent.len());
}

#[test]
fn room_counts_nothing() {
    let rate = SendLimiter::new(2);
    for _ in 0..100 {
        assert!(rate.room(T0));
    }
    assert!(rate.take(T0) && rate.take(T0));
    assert!(!rate.room(T0));
}

#[test]
fn a_429_holds_every_send_for_a_second() {
    let rate = SendLimiter::new(10);
    assert!(rate.take(T0));
    rate.refused(T0 + 100);
    assert!(!rate.room(T0 + 100) && !rate.take(T0 + 1_099), "held");
    assert!(rate.take(T0 + 100 + REFUSED_HOLD_MS), "a second after the 429");
    assert_eq!(rate.refusals(), 1);
}

/// With no limit the worker sends as it did before P1-4: a 429 changes
/// nothing either.
#[test]
fn no_limit_takes_every_send_and_holds_nothing() {
    let rate = SendLimiter::unlimited();
    assert_eq!(rate.per_s(), 0);
    assert!((0..1_000).all(|_| rate.take(T0)));
    rate.refused(T0);
    assert!(rate.room(T0) && rate.take(T0));
    assert_eq!(rate.refusals(), 0);
}
