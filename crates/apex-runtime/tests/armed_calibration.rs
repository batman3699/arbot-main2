//! P0-5: the sized lane's calibration (`armed::calibration`): its bounds, its
//! counts, its join of armed-live's ledger to the judged arms, the gate and
//! the rates it derives, and its file.

use alloy_primitives::{Address, B256};
use apex_runtime::armed::calibration::{
    binomial_bounds, binomial_cdf, gas_key, Calibration, DayCounts, Evidence, Gate, GasSource, GroupCalibration, Judged, LiveRead, LiveView,
    TierGroup, ARCHIVE_WINDOW_MS, GAS_SAMPLES,
};
use apex_runtime::armed::lines::Arm;
use apex_runtime::armed::live_ledger::{read_only, LandedClass, LiveRecord};
use apex_runtime::armed::run::{calibrate, Verdict};
use apex_runtime::shadow::config::CalibrationConfig;

/// 2026-10-24 00:00 UTC.
const OCT_24_UTC: u64 = 1_792_800_000_000;
const HOUR_MS: u64 = 3_600_000;
const POOL_A: &str = "0x00000000000000000000000000000000000000a1";
const POOL_B: &str = "0x00000000000000000000000000000000000000b2";

fn pools() -> Vec<Address> {
    vec![POOL_A.parse().unwrap(), POOL_B.parse().unwrap()]
}

fn tx(byte: u8) -> B256 {
    B256::repeat_byte(byte)
}

/// A sized arm of `tier`, armed at `at_ms` over `(armed_block, to_block)`.
fn arm(arm_id: u64, tier: u8, p_win: f64, at_ms: u64, (armed_block, to_block): (u64, u64)) -> Arm {
    serde_json::from_value(serde_json::json!({
        "arm_id": arm_id, "at_ns": at_ms * 1_000_000, "armed_block": armed_block, "to_block": to_block,
        "route_hash": "0xr", "trigger_leg": 0, "rung": 1, "step": 3,
        "pools": [POOL_A, POOL_B], "venues": ["UniswapV3", "PancakeV3"],
        "predicates": [], "start_words": [], "start_ticks": [],
        "size_wei": "1", "mid": "0", "output_wei": "2", "surplus_wei": "1", "cost_wei": "0",
        "gas_expected": 1, "gas_limit": 1_000_000, "base_fee_wei": "5000000", "other_wei": "0",
        "deadline": 11, "calldata": "0x", "calldata_hash": "0x", "sender_slot": 0,
        "bid_wei_per_gas": "10000000", "p_win": p_win,
        "sized": {"tier": tier, "cap": "5000000000000000000", "rate": "0", "gas_overhead": 110_000, "swap_gas": 250_000,
                  "l1_bound": 3_000_000_000u64, "min_net": 1, "max_steps": 8},
    }))
    .unwrap()
}

/// A verdict: fired or not, the arm's own bid's landing `(optimistic,
/// pessimistic)`, the mirror's outcome, then `extra`.
fn verdict(fired: bool, own: Option<(bool, bool)>, outcome: Option<&str>, extra: serde_json::Value) -> Verdict {
    let mut v = serde_json::json!({
        "at_ns": 0, "arm_id": 0, "route_hash": "0xr", "trigger_leg": 0, "rung": 1,
        "fired": fired, "shadowed": false, "base_fee_wei": "5000000", "per_f": [], "weth_usd": 2500.0,
    });
    let o = v.as_object_mut().unwrap();
    if let Some((optimistic, pessimistic)) = own {
        o.insert("own".into(), serde_json::json!({
            "bid_wei_per_gas": "10000000", "landing": {"optimistic": optimistic, "pessimistic": pessimistic}, "net_wei": null,
        }));
    }
    if let Some(outcome) = outcome {
        o.insert("sized".into(), serde_json::json!({
            "outcome": outcome, "size": "1", "gross": "1", "beyond_cap": "0", "beyond_steps": "0", "steps": 1, "ladder_end": false,
            "model_gas": if outcome.starts_with("early_exit") { 150_000 } else { 400_000 },
        }));
    }
    o.extend(extra.as_object().unwrap().clone());
    serde_json::from_value(v).unwrap()
}

fn submitting(arm_id: u64, at_ms: u64, to_block: u64, hash: B256) -> LiveRecord {
    LiveRecord::Submitting {
        arm_id,
        pools: pools(),
        sender: Address::repeat_byte(1),
        nonce: 0,
        tx: hash,
        to_block,
        gas_limit: 1_000_000,
        max_fee_per_gas: 1,
        max_priority_fee_per_gas: 1,
        worst_case_wei: 1,
        at_ms,
        start: None,
        start_per_eth: None,
    }
}

fn landed(arm_id: u64, hash: B256, class: LandedClass, net_wei: i128, gas_used: u64, at_ms: u64) -> LiveRecord {
    LiveRecord::Landed {
        arm_id,
        pools: pools(),
        sender: Address::repeat_byte(1),
        nonce: 0,
        tx: hash,
        gross_wei: net_wei.max(0) as u128,
        paid_wei: net_wei.max(0) as u128,
        cost_wei: 10,
        net_wei,
        at_ms,
        start: None,
        paid_start: None,
        class: Some(class),
        gas_used: Some(gas_used),
    }
}

fn refused(hash: B256) -> LiveRecord {
    LiveRecord::Answered { tx: hash, answer: "txpool is full".into(), accepted: Some(false), at_ms: 0 }
}

fn group(c: &Calibration, g: TierGroup) -> &GroupCalibration {
    c.group(g).unwrap_or_else(|| panic!("{} has no calibration: {:?}", g.key(), c.groups))
}

// ----------------------------------------------------------------- the bounds

/// The bounds match an exact rational reference (`k`, `n`, lower, upper) to
/// 1e-9 at 90% one-sided.
#[test]
fn the_bounds_are_clopper_pearson_s() {
    let reference = [
        (0, 1, 0.000000000000, 0.900000000000),
        (1, 1, 0.100000000000, 1.000000000000),
        (0, 4, 0.000000000000, 0.437658674810),
        (0, 10, 0.000000000000, 0.205671765276),
        (10, 10, 0.794328234724, 1.000000000000),
        (1, 10, 0.010480741794, 0.336847723307),
        (3, 10, 0.115825278030, 0.551730832384),
        (5, 10, 0.267318098687, 0.732681901313),
        (4, 100, 0.017558949046, 0.078347529308),
        (40, 100, 0.334237399835, 0.468852147809),
        (0, 15, 0.000000000000, 0.142304101409),
        (2, 50, 0.010686800186, 0.102959208537),
        (1, 4, 0.025996253575, 0.679539416278),
    ];
    for (k, n, lower, upper) in reference {
        let (l, u) = binomial_bounds(k, n, 0.90);
        assert!((l - lower).abs() < 1e-9 && (u - upper).abs() < 1e-9, "{k} in {n}: ({l}, {u}), not ({lower}, {upper})");
    }
    assert_eq!(binomial_bounds(0, 0, 0.90), (0.0, 1.0), "no trials, no knowledge");
    assert_eq!(binomial_bounds(7, 5, 0.90), binomial_bounds(5, 5, 0.90), "more wins than fires are held to the fires");
}

/// The CDF is summed in logs: a long run's tail neither underflows nor
/// loses the middle.
#[test]
fn the_cdf_holds_for_long_runs() {
    let close = |a: f64, b: f64| ((a - b) / b).abs() < 1e-9;
    assert!(close(binomial_cdf(500, 1_000, 0.5), 0.5126125090891804));
    assert!(close(binomial_cdf(0, 1_000, 0.5), 9.332636185032189e-302), "2^-1000, not 0");
    assert!(close(binomial_cdf(3, 10, 0.3), 0.6496107184));
    assert_eq!((binomial_cdf(10, 10, 0.3), binomial_cdf(3, 10, 0.0), binomial_cdf(3, 10, 1.0)), (1.0, 1.0, 0.0));
    let (l, u) = binomial_bounds(50_000, 100_000, 0.90);
    assert!(l < 0.5 && u > 0.5 && u - l < 0.005, "({l}, {u})");
}

// ------------------------------------------------------------------ the gate

/// One sender with no evidence or bounds that straddle half the predicted;
/// every one once the lower bound reaches it; none once the upper is under.
#[test]
fn the_gate_reads_the_bounds_against_half_the_predicted() {
    let gate = |fires: u64, wins: u64, p: f64| Gate::of(&Evidence::of(fires, wins, 0, 0, p * fires as f64));
    assert_eq!(gate(0, 0, 0.5), Gate::NoEvidence);
    assert_eq!(gate(10, 5, 0.5), Gate::Grow, "a lower bound of 0.267 reaches 0.25");
    assert_eq!(gate(10, 4, 0.5), Gate::Hold, "0.188 to 0.646 straddles 0.25");
    assert_eq!(gate(15, 0, 0.5), Gate::Stop, "an upper bound of 0.142 is under 0.25");
    assert_eq!(gate(50, 2, 0.3), Gate::Stop, "0.103 under 0.15");
    assert_eq!(gate(100, 40, 0.6), Gate::Grow, "0.334 reaches 0.3");
    assert_eq!(gate(3, 2, 0.4), Gate::Hold, "two wins in three is not yet enough: 0.196 under 0.2");
    assert_eq!(
        [Gate::NoEvidence, Gate::Hold, Gate::Grow, Gate::Stop].map(Gate::allowed),
        [Some(1), Some(1), None, Some(0)]
    );
    let e = Evidence::of(10, 5, 2, 1, 4.0);
    assert_eq!((e.predicted, e.realised), (0.4, 0.5));
}

#[test]
fn a_tier_group_is_named_as_the_configuration_names_it() {
    assert_eq!([1, 2, 3, 4, 5].map(TierGroup::of), [
        TierGroup::Ordinary,
        TierGroup::Ordinary,
        TierGroup::Spike(0),
        TierGroup::Spike(1),
        TierGroup::Spike(2)
    ]);
    for g in [TierGroup::Ordinary, TierGroup::Spike(0), TierGroup::Spike(2)] {
        assert_eq!(TierGroup::from_key(&g.key()), Some(g));
        assert_eq!(TierGroup::of(g.tier()), g);
    }
    assert_eq!(TierGroup::Spike(1).name(), "armed.sized.tiers[1]");
    assert_eq!(TierGroup::from_key("tiers[x]"), None);
}

// ---------------------------------------------------------------- the counts

/// A fire is judged by its own bid, and counted live when armed-live sent
/// it: a refused send is no send, a landing counts even where the evaluator
/// saw no fire. A shadowed, frozen-book or fixed-size arm is not counted.
#[test]
fn a_fire_counts_by_its_own_bid_and_by_what_armed_live_did() {
    let at = |i: u64| OCT_24_UTC + i * 1_000;
    let mut fixed = arm(7, 1, 0.4, at(7), (100, 110));
    fixed.sized = None;
    let arms = [
        arm(1, 1, 0.4, at(1), (100, 110)),
        arm(2, 1, 0.4, at(2), (100, 110)),
        arm(3, 1, 0.4, at(3), (100, 110)),
        arm(4, 1, 0.4, at(4), (100, 110)),
        arm(5, 1, 0.4, at(5), (100, 110)),
        arm(6, 1, 0.4, at(6), (100, 110)),
        fixed,
        arm(8, 3, 0.25, at(8), (100, 110)),
    ];
    let none = serde_json::json!({});
    let verdicts = [
        verdict(true, Some((true, true)), Some("traded"), none.clone()),
        verdict(true, Some((true, false)), Some("early_exit 1"), none.clone()),
        verdict(true, Some((true, false)), None, serde_json::json!({"quote_error": "execution reverted: 0x"})),
        verdict(false, Some((true, true)), None, none.clone()),
        verdict(true, Some((true, true)), Some("traded"), serde_json::json!({"shadowed": true})),
        verdict(true, Some((true, true)), Some("traded"), serde_json::json!({"fired": false, "stale_start": {"block": 1, "tx_index": 0, "tx": "0x", "flashblock": null}})),
        verdict(true, Some((true, true)), None, none.clone()),
        verdict(true, Some((false, false)), Some("traded"), none),
    ];
    let records = [
        submitting(1, at(1) + 10, 105, tx(1)),
        landed(1, tx(1), LandedClass::Traded, 5, 390_000, at(1) + 4_000),
        submitting(2, at(2) + 10, 105, tx(2)),
        landed(2, tx(2), LandedClass::EarlyExit, -2, 140_000, at(2) + 4_000),
        submitting(3, at(3) + 10, 105, tx(3)),
        refused(tx(3)),
        submitting(4, at(4) + 10, 105, tx(4)),
        landed(4, tx(4), LandedClass::Traded, 7, 395_000, at(4) + 4_000),
        submitting(6, at(6) + 10, 105, tx(6)),
        landed(6, tx(6), LandedClass::Traded, 9, 395_000, at(6) + 4_000),
        submitting(8, at(8) + 10, 105, tx(8)),
    ];
    let view = LiveView::of(&records);
    let rows: Vec<Judged<'_>> = arms.iter().zip(&verdicts).map(|(arm, verdict)| Judged { arm, verdict, live: view.of_arm(arm) }).collect();
    let mut c = Calibration::default();
    c.count(&rows, OCT_24_UTC + HOUR_MS);
    let day = &c.days["2026-10-24"];
    let ordinary = &day["ordinary"];
    assert_eq!(
        (ordinary.fires, ordinary.judged_wins, ordinary.judged_no_trades, ordinary.judged_reverts),
        (3, 1, 1, 1),
        "arms 1-3 fired: a win, a NoTrade, a revert"
    );
    assert!((ordinary.predicted - 1.2).abs() < 1e-12);
    assert_eq!(
        (ordinary.live_fires, ordinary.live_wins, ordinary.live_no_trades, ordinary.live_reverts),
        (3, 2, 1, 0),
        "1, 2 and 4 went out (3 was refused); 4 landed unseen"
    );
    assert_eq!((ordinary.live_landings, ordinary.live_net_wei), (3, 10));
    let spike = &day["tiers[0]"];
    assert_eq!((spike.fires, spike.judged_wins, spike.live_fires, spike.live_wins, spike.live_landings), (1, 0, 1, 0, 0), "lost: no win");
    assert!((spike.live_predicted - 0.25).abs() < 1e-12);

    c.derive(OCT_24_UTC + HOUR_MS, 14, &records);
    let g = group(&c, TierGroup::Ordinary);
    assert_eq!((g.live.fires, g.live.wins, g.gate, g.allowed_senders), (3, 2, Gate::Hold, Some(1)));
    assert_eq!((g.no_trade_ppm, g.revert_ppm, g.rates_from.as_str()), (None, None, "prior"), "30 fires before a rate is charged");
    assert_eq!(group(&c, TierGroup::Spike(0)).gate, Gate::Hold);
}

/// An arm ID is the engine's count since its boot: after a restart the same
/// ID is another arm. A send is the arm's only on its pools, no earlier than
/// it was armed (a second's slack) and bound within its window; a landing
/// only by a hash it sent.
#[test]
fn a_send_is_joined_by_its_pools_time_and_window_not_its_id_alone() {
    let before = arm(5, 1, 0.4, OCT_24_UTC, (100, 110));
    let after = arm(5, 1, 0.4, OCT_24_UTC + HOUR_MS, (1_900, 1_910));
    let records = [
        submitting(5, OCT_24_UTC + 500, 105, tx(1)),
        landed(5, tx(1), LandedClass::Traded, 5, 390_000, OCT_24_UTC + 4_000),
        submitting(5, OCT_24_UTC + HOUR_MS + 200, 1_905, tx(2)),
    ];
    let view = LiveView::of(&records);
    let first = view.of_arm(&before).expect("sent");
    assert_eq!(first.landing.map(|l| (l.class, l.net_wei, l.gas_used)), Some((Some(LandedClass::Traded), 5, Some(390_000))));
    assert_eq!(view.of_arm(&after).expect("sent").landing, None, "the earlier landing is the other arm's");

    let mut elsewhere = before.clone();
    elsewhere.pools[1] = "0x00000000000000000000000000000000000000c3".into();
    assert_eq!(view.of_arm(&elsewhere), None, "another route");
    let slack = |ms_before: u64| LiveView::of(&[submitting(5, OCT_24_UTC - ms_before, 105, tx(3))]).of_arm(&before).is_some();
    assert!(slack(800) && !slack(1_200), "a second's slack between the engine's clock reads");
    let bound = |to_block: u64| LiveView::of(&[submitting(5, OCT_24_UTC + 1, to_block, tx(3))]).of_arm(&before).is_some();
    assert!(bound(101) && bound(110) && !bound(100) && !bound(111), "bound within the window");
    let only_refused = LiveView::of(&[submitting(5, OCT_24_UTC + 1, 105, tx(3)), refused(tx(3))]);
    assert_eq!(only_refused.of_arm(&before), None, "a refused send is not a send");
    let one_taken = LiveView::of(&[
        submitting(5, OCT_24_UTC + 1, 105, tx(3)),
        refused(tx(3)),
        submitting(5, OCT_24_UTC + 2, 105, tx(4)),
    ]);
    assert!(one_taken.of_arm(&before).is_some(), "a replacement the sequencer took");
    let mut bad = before.clone();
    bad.pools[0] = "0xaa".into();
    assert_eq!(view.of_arm(&bad), None, "an unreadable pool joins nothing");
}

// ----------------------------------------------------------------- the rates

fn day(c: &mut Calibration, date: &str, group: TierGroup, counts: DayCounts) {
    c.days.entry(date.into()).or_default().insert(group.key(), counts);
}

/// The rates the engine charges: the live ones from 30 live fires, else the
/// judged ones from 30 fires, else none (the configuration's priors).
#[test]
fn the_rates_are_live_then_judged_then_the_prior() {
    let now = OCT_24_UTC + HOUR_MS;
    let judged = DayCounts { fires: 40, predicted: 16.0, judged_wins: 10, judged_no_trades: 4, judged_reverts: 1, ..DayCounts::default() };
    let mut c = Calibration::default();
    day(&mut c, "2026-10-24", TierGroup::Ordinary, DayCounts { live_fires: 29, live_predicted: 11.6, live_no_trades: 9, ..judged.clone() });
    c.derive(now, 14, &[]);
    let g = group(&c, TierGroup::Ordinary);
    assert_eq!((g.no_trade_ppm, g.revert_ppm, g.rates_from.as_str()), (Some(100_000), Some(25_000), "judged"));
    assert_eq!(c.priors(TierGroup::Ordinary), Some((100_000, 25_000)));

    let mut c = Calibration::default();
    day(&mut c, "2026-10-24", TierGroup::Ordinary, DayCounts { live_fires: 20, live_no_trades: 3, live_reverts: 1, ..judged.clone() });
    day(&mut c, "2026-10-23", TierGroup::Ordinary, DayCounts { live_fires: 10, ..DayCounts::default() });
    c.derive(now, 14, &[]);
    let g = group(&c, TierGroup::Ordinary);
    assert_eq!((g.no_trade_ppm, g.revert_ppm, g.rates_from.as_str()), (Some(100_000), Some(33_333), "live"), "summed over the days");
    assert_eq!(c.measured().into_iter().collect::<Vec<_>>(), [(TierGroup::Ordinary, (100_000, 33_333))]);

    let mut c = Calibration::default();
    day(&mut c, "2026-10-24", TierGroup::Spike(1), DayCounts { fires: 29, live_fires: 29, ..DayCounts::default() });
    c.derive(now, 14, &[]);
    assert_eq!(group(&c, TierGroup::Spike(1)).rates_from, "prior");
    assert_eq!((c.priors(TierGroup::Spike(1)), c.measured().len()), (None, 0));
}

/// Days before the window are dropped, and so are their counts.
#[test]
fn days_before_the_window_are_dropped() {
    let mut c = Calibration::default();
    for date in ["2026-10-01", "2026-10-10", "2026-10-11", "2026-10-24"] {
        day(&mut c, date, TierGroup::Ordinary, DayCounts { fires: 1, live_fires: 1, live_wins: 1, ..DayCounts::default() });
    }
    c.derive(OCT_24_UTC + HOUR_MS, 14, &[]);
    assert_eq!(c.days.keys().map(String::as_str).collect::<Vec<_>>(), ["2026-10-11", "2026-10-24"], "fourteen days, today's the last");
    assert_eq!(group(&c, TierGroup::Ordinary).live.fires, 2);
    assert_eq!(c.window_days, 14);
    c.derive(OCT_24_UTC + HOUR_MS, 1, &[]);
    assert_eq!(c.days.keys().map(String::as_str).collect::<Vec<_>>(), ["2026-10-24"]);
}

// ---------------------------------------------------- the boot and the worker

/// `wins` in `fires` live fires that each predicted a half.
fn live(fires: u64, wins: u64) -> DayCounts {
    DayCounts { fires, predicted: 0.5 * fires as f64, live_fires: fires, live_predicted: 0.5 * fires as f64, live_wins: wins, ..DayCounts::default() }
}

/// A group earns its senders once its gate grows; it keeps them at the boot
/// through a hold or a stop, while the worker holds it to what its evidence
/// allows now; once its evidence has aged out it earns them again.
#[test]
fn a_group_earns_its_senders_and_keeps_them_until_its_evidence_ages_out() {
    let now = OCT_24_UTC + HOUR_MS;
    let mut c = Calibration::default();
    day(&mut c, "2026-10-24", TierGroup::Spike(0), live(10, 4));
    c.derive(now, 14, &[]);
    assert_eq!((group(&c, TierGroup::Spike(0)).gate, c.earned(TierGroup::Spike(0))), (Gate::Hold, false));
    let groups = [(TierGroup::Spike(0), 3)];
    let refused = c.check_senders(&groups).unwrap_err();
    assert!(refused.contains("armed.sized.tiers[0] is given 3 senders"), "{refused}");
    assert!(refused.contains("4 wins in 10 live fires"), "{refused}");
    assert!(c.check_senders(&[(TierGroup::Spike(0), 1)]).is_ok(), "one sender needs no evidence");

    day(&mut c, "2026-10-24", TierGroup::Spike(0), live(10, 5));
    c.derive(now + 1, 14, &[]);
    assert!(c.earned(TierGroup::Spike(0)));
    assert_eq!(c.grown.get("tiers[0]"), Some(&(now + 1)));
    assert!(c.check_senders(&groups).is_ok());
    assert_eq!(c.allowed(TierGroup::Spike(0), now + 1, HOUR_MS), None, "every sender it is given");

    day(&mut c, "2026-10-24", TierGroup::Spike(0), live(15, 0));
    c.derive(now + 2, 14, &[]);
    assert_eq!(group(&c, TierGroup::Spike(0)).gate, Gate::Stop);
    assert!(c.earned(TierGroup::Spike(0)), "the boot is not stopped: the worker holds the group");
    assert_eq!(c.grown.get("tiers[0]"), Some(&(now + 1)), "first grown");
    assert_eq!(c.allowed(TierGroup::Spike(0), now + 2, HOUR_MS), Some(0));

    c.derive(now + 15 * 86_400_000, 14, &[]);
    assert!(c.groups.is_empty() && !c.earned(TierGroup::Spike(0)), "aged out: one sender again, and the boot holds it to one");
    let fresh = Calibration::default().check_senders(&groups).unwrap_err();
    assert!(fresh.contains("it has no live fire yet"), "{fresh}");
}

/// The worker's gate: one sender for a group the file does not know, at
/// most one while the file is stale, whatever it allowed.
#[test]
fn a_stale_file_allows_at_most_one_sender() {
    let now = OCT_24_UTC + HOUR_MS;
    let mut c = Calibration::default();
    day(&mut c, "2026-10-24", TierGroup::Ordinary, live(10, 5));
    day(&mut c, "2026-10-24", TierGroup::Spike(0), live(15, 0));
    c.derive(now, 14, &[]);
    assert_eq!(c.allowed(TierGroup::Ordinary, now + HOUR_MS, HOUR_MS), None, "an hour old is fresh");
    assert_eq!(c.allowed(TierGroup::Ordinary, now + HOUR_MS + 1, HOUR_MS), Some(1), "past it, the evaluator has stopped");
    assert_eq!(c.allowed(TierGroup::Spike(0), now + 2 * HOUR_MS, HOUR_MS), Some(0), "stale, a stop stays a stop");
    assert_eq!(c.allowed(TierGroup::Spike(1), now, HOUR_MS), Some(1), "no evidence");
}

/// A funded pilot's bootstrap: a group that holds, or has no evidence, sends
/// from every sender it is given until it has `bootstrap_fires` live fires,
/// and the boot does not refuse it. A stop still stops; a stale file still
/// holds it to one; at 0 nothing changes.
#[test]
fn a_bootstrap_allows_the_configured_senders_until_its_fires() {
    let now = OCT_24_UTC + HOUR_MS;
    let mut c = Calibration::default();
    day(&mut c, "2026-10-24", TierGroup::Spike(0), live(15, 0));
    day(&mut c, "2026-10-24", TierGroup::Spike(1), live(10, 4));
    c.derive(now, 14, &[]);
    assert_eq!(group(&c, TierGroup::Spike(0)).gate, Gate::Stop);
    assert_eq!(group(&c, TierGroup::Spike(1)).gate, Gate::Hold);

    assert_eq!(c.allowed_with(TierGroup::Spike(1), now, HOUR_MS, 30), None, "holds on 10 fires, under 30: every sender");
    assert_eq!(c.allowed_with(TierGroup::Spike(1), now, HOUR_MS, 10), Some(1), "10 fires is the bootstrap's end: one");
    assert_eq!(c.allowed_with(TierGroup::Spike(1), now, HOUR_MS, 0), Some(1), "no bootstrap: one");
    assert_eq!(c.allowed_with(TierGroup::Spike(2), now, HOUR_MS, 30), None, "no evidence: every sender");
    assert_eq!(c.allowed_with(TierGroup::Spike(0), now, HOUR_MS, 30), Some(0), "a stop stops inside the bootstrap");
    assert_eq!(c.allowed_with(TierGroup::Spike(1), now + HOUR_MS + 1, HOUR_MS, 30), Some(1), "stale: the evaluator has stopped");

    let groups = [(TierGroup::Spike(1), 3), (TierGroup::Spike(2), 3)];
    assert!(c.check_senders_with(&groups, 30).is_ok());
    assert!(c.check_senders_with(&groups, 0).is_err(), "no bootstrap: the boot refuses");
    assert!(c.check_senders_with(&[(TierGroup::Spike(1), 3)], 10).is_err(), "past the bootstrap: refused");
    assert!(Calibration::default().check_senders_with(&[(TierGroup::Ordinary, 16)], 30).is_ok(), "no file yet: inside it");
}

/// The evidence is the sends of the ledger the evaluator read: a worker that
/// writes another takes it as none.
#[test]
fn evidence_is_about_the_ledger_it_was_read_from() {
    let mut c = Calibration::default();
    assert!(c.about(std::path::Path::new("var/armed/armed-live-sized.jsonl")), "none read: no claim");
    c.live_ledger = Some("var/armed/armed-live-sized.jsonl".into());
    assert!(c.about(std::path::Path::new("var/armed/armed-live-sized.jsonl")));
    assert!(!c.about(std::path::Path::new("var/armed/armed-live.jsonl")));
}

// -------------------------------------------------- sender-days and the gas

/// Each sender's day: what its landings netted, by class, and the worst
/// cases counted spent at nonces of unknown outcome; days before the window
/// are left out.
#[test]
fn a_sender_day_is_what_the_chain_paid() {
    let other = Address::repeat_byte(2);
    let mut records = vec![
        landed(1, tx(1), LandedClass::Traded, 50, 390_000, OCT_24_UTC + 10),
        landed(2, tx(2), LandedClass::EarlyExit, -3, 140_000, OCT_24_UTC + 20),
        landed(3, tx(3), LandedClass::Reverted, -8, 300_000, OCT_24_UTC + 30),
        landed(4, tx(4), LandedClass::Capped, 20, 390_000, OCT_24_UTC - 10),
        landed(5, tx(5), LandedClass::Traded, 1, 390_000, OCT_24_UTC - 15 * 86_400_000),
        LiveRecord::Abandoned { sender: Address::repeat_byte(1), nonce: 9, worst_case_wei: 77, at_ms: OCT_24_UTC + 40 },
    ];
    if let LiveRecord::Landed { sender, .. } = &mut records[3] {
        *sender = other;
    }
    let mut c = Calibration::default();
    c.derive(OCT_24_UTC + HOUR_MS, 14, &records);
    let days: Vec<_> = c.sender_days.iter().map(|d| (d.day.as_str(), d.sender, d.landings, d.traded, d.no_trades, d.reverts, d.net_wei, d.cost_wei, d.abandoned_wei)).collect();
    assert_eq!(days, [
        ("2026-10-23", other, 1, 1, 0, 0, 20, 10, 0),
        ("2026-10-24", Address::repeat_byte(1), 3, 1, 1, 1, 39, 30, 77),
    ]);
}

/// The model's gas against the simulation's, where the simulation did what
/// the mirror did (and traded to the wei), and against each receipt; kept by
/// plan, route and outcome, the newest 256, as quantiles of used over model.
#[test]
fn the_gas_model_is_held_to_simulations_and_receipts() {
    let a = arm(1, 1, 0.4, OCT_24_UTC, (100, 110));
    let sim = |ok: bool, gross: Option<&str>, gas_used: u64, agrees: bool| serde_json::json!({"sim": {"ok": ok, "gross_wei": gross, "gas_used": gas_used, "agrees": agrees}});
    let verdicts = [
        verdict(true, Some((true, true)), Some("traded"), sim(true, Some("1"), 380_000, true)),
        verdict(true, Some((true, true)), Some("traded"), sim(true, Some("1"), 500_000, false)),
        verdict(true, Some((true, true)), Some("traded"), sim(false, Some("1"), 500_000, true)),
        verdict(true, Some((true, true)), Some("traded"), sim(true, None, 500_000, true)),
        verdict(true, Some((true, false)), Some("early_exit 1"), sim(true, None, 135_000, false)),
        verdict(true, Some((true, false)), Some("early_exit 1"), sim(true, Some("1"), 135_000, true)),
    ];
    let records = [submitting(1, OCT_24_UTC + 10, 105, tx(1)), landed(1, tx(1), LandedClass::Traded, 5, 420_000, OCT_24_UTC + 4_000)];
    let view = LiveView::of(&records);
    let mut c = Calibration::default();
    let first = Judged { arm: &a, verdict: &verdicts[0], live: view.of_arm(&a) };
    let rest: Vec<Judged<'_>> = verdicts[1..].iter().map(|verdict| Judged { arm: &a, verdict, live: None }).collect();
    c.count(&[first], OCT_24_UTC + HOUR_MS);
    c.count(&rest, OCT_24_UTC + HOUR_MS);
    let trade = &c.gas[&gas_key(&a, true)];
    let pairs: Vec<_> = trade.iter().map(|p| (p.model, p.used, p.source)).collect();
    assert_eq!(pairs, [(400_000, 380_000, GasSource::Simulation), (400_000, 420_000, GasSource::Receipt)], "no disagreeing or failed simulation");
    let exit = &c.gas[&gas_key(&a, false)];
    assert_eq!(exit.iter().map(|p| (p.model, p.used)).collect::<Vec<_>>(), [(150_000, 135_000)], "an exit the simulation also took");
    assert_eq!(gas_key(&a, true), "plan3 UniswapV3/PancakeV3 trade");

    c.derive(OCT_24_UTC + HOUR_MS, 14, &records);
    let fit = c.gas_fit.iter().find(|f| f.key == gas_key(&a, true)).unwrap();
    assert_eq!((fit.n, fit.simulated, fit.landed), (2, 1, 1));
    assert!((fit.p10 - 0.95).abs() < 1e-12 && (fit.p90 - 1.05).abs() < 1e-12, "{fit:?}");

    let many: Vec<Judged<'_>> = (0..GAS_SAMPLES + 44).map(|_| Judged { arm: &a, verdict: &verdicts[0], live: None }).collect();
    c.count(&many, OCT_24_UTC + 2 * HOUR_MS);
    assert_eq!(c.gas[&gas_key(&a, true)].len(), GAS_SAMPLES, "the newest");
    c.derive(OCT_24_UTC + 20 * 86_400_000, 14, &[]);
    assert!(c.gas.is_empty() && c.gas_fit.is_empty(), "aged out with the window");
}

// ------------------------------------------------------------------ the file

#[test]
fn the_file_is_written_whole_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/armed-sized-calibration.json");
    assert_eq!(Calibration::load(&path).unwrap(), None, "none yet");
    let mut c = Calibration::default();
    day(&mut c, "2026-10-24", TierGroup::Spike(0), live(10, 5));
    c.live_ledger = Some("var/armed/armed-live-sized.jsonl".into());
    c.derive(OCT_24_UTC, 14, &[landed(1, tx(1), LandedClass::Traded, -170_141_183_460_469_231_731_687_303_715_884_105_727, 1, OCT_24_UTC)]);
    c.save(&path).unwrap();
    assert_eq!(Calibration::load(&path).unwrap(), Some(c.clone()), "every count, to the wei");
    assert!(!path.with_extension("staged").exists());
    let report = c.report(OCT_24_UTC + 90_000);
    assert_eq!(report["age_s"], 90);
    assert!(report.get("days").is_none() && report.get("gas").is_none() && report["groups"][0]["gate"] == "grow", "{report}");
    std::fs::write(&path, "{ not json").unwrap();
    assert!(Calibration::load(&path).is_err(), "a file that does not read is an error, not an empty one");
}

/// The evaluator reads armed-live's ledger beside its writer: a record being
/// appended is left out, and nothing is written. The newest archive is read
/// beside it while it is under a day old.
#[test]
fn the_live_ledger_is_read_and_never_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("armed-live-sized.jsonl");
    assert!(read_only(&path).unwrap().is_none());
    let line = |r: &LiveRecord| format!("{}\n", serde_json::to_string(r).unwrap());
    let text = format!("{}{}{{\"kind\":\"submitting\",\"arm", line(&submitting(1, 1, 105, tx(1))), line(&refused(tx(1))));
    std::fs::write(&path, &text).unwrap();
    assert_eq!(read_only(&path).unwrap().unwrap().len(), 2);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "the torn line is the writer's to finish");

    let archived = 1_000_000;
    std::fs::write(dir.path().join(format!("armed-live-sized.{archived}.jsonl")), line(&submitting(9, 1, 105, tx(9)))).unwrap();
    std::fs::write(dir.path().join(format!("armed-live-sized.{}.jsonl", archived - 1)), "not read").unwrap();
    std::fs::write(dir.path().join("armed-live.5.jsonl"), "another ledger's").unwrap();
    let read = LiveRead::of(&path, archived + ARCHIVE_WINDOW_MS).unwrap();
    assert_eq!((read.current.len(), read.archived.len()), (2, 1));
    let late = LiveRead::of(&path, archived + ARCHIVE_WINDOW_MS + 1).unwrap();
    assert!(late.archived.is_empty(), "older than a day, its arms are judged");

    std::fs::write(&path, "{\"kind\":\"nope\"}\n").unwrap();
    assert!(read_only(&path).is_err(), "a complete line that does not read is an error");
}

// ---------------------------------------------------------- the evaluator

/// `apex armed-eval` counts a run's judged arms once, by its cursor, with
/// armed-live's ledger beside them, and writes the file on every run.
#[test]
fn the_evaluator_counts_each_run_once() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("armed-live-sized.jsonl");
    let records = [submitting(1, OCT_24_UTC + 10, 105, tx(1)), landed(1, tx(1), LandedClass::Traded, 5, 390_000, OCT_24_UTC + 4_000)];
    std::fs::write(&ledger, records.iter().map(|r| format!("{}\n", serde_json::to_string(r).unwrap())).collect::<String>()).unwrap();
    let c = CalibrationConfig { file: dir.path().join("calibration.json"), live_ledger: None, days: 14, max_age_s: 3_600, bootstrap_fires: 0 };
    let a = arm(1, 3, 0.5, OCT_24_UTC, (100, 110));
    let judged = vec![(a, verdict(true, Some((true, true)), Some("traded"), serde_json::json!({})))];
    let now = OCT_24_UTC + HOUR_MS;
    calibrate(&c, Some(&ledger), &judged, 110, now).unwrap();
    calibrate(&c, Some(&ledger), &judged, 110, now + 60_000).unwrap();
    let read = Calibration::load(&c.file).unwrap().unwrap();
    let g = group(&read, TierGroup::Spike(0));
    assert_eq!((g.judged.fires, g.judged.wins, g.live.fires, g.live.wins, g.live_landings, g.live_net_wei), (1, 1, 1, 1, 1, 5), "once");
    assert_eq!((read.through_cursor, read.at_ms, read.live_ledger.as_deref()), (110, now + 60_000, Some(ledger.as_path())));
    assert_eq!(read.sender_days.len(), 1);

    calibrate(&c, Some(&ledger), &judged, 120, now + 120_000).unwrap();
    calibrate(&c, Some(&ledger), &[], 120, now + 180_000).unwrap();
    let read = Calibration::load(&c.file).unwrap().unwrap();
    assert_eq!((group(&read, TierGroup::Spike(0)).judged.fires, read.at_ms), (2, now + 180_000), "a later run counts; an empty one freshens");

    std::fs::write(&c.file, "{ torn").unwrap();
    assert!(calibrate(&c, Some(&ledger), &judged, 130, now).is_err(), "a file that does not read is not overwritten");
    assert_eq!(std::fs::read_to_string(&c.file).unwrap(), "{ torn");
}
