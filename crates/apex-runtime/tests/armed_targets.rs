//! Task 8.5 R36 — the census's targets in the runtime: the routes where
//! trigger-block arbitrage our executor can run happens, their pools admitted
//! below the depth floor, and only their cycles armed.

use alloy_primitives::{address, Address, B256};
use apex_math::cl_math::get_sqrt_ratio_at_tick;
use apex_math::cl_state::ClPoolState;
use apex_math::cl_swap::TickLadder;
use apex_runtime::armed::targets::Targets;
use apex_runtime::live::book::PoolSnapshot;
use apex_runtime::live::frontier::{self, WETH};
use apex_runtime::live::inventory::{self, PoolSpec, UniverseFilter, Venue};
use apex_runtime::shadow::config::{ArmedConfig, ArmedMode};
use apex_types::ids::ChainId;
use ethers_core::types::U256;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

const USDC: Address = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
const UNI: Address = address!("d0b53D9277642d899DF5C87A3966A349A798F224");
const SLIP: Address = address!("b2cc224c1c9feE385f8ad6a55b4d94E92359DC59");
/// 2026-10-24T01:10:00Z.
const GENERATED: u64 = 1_792_804_200;
const DAY2: u64 = 172_800;

fn p(n: u8) -> Address {
    Address::with_last_byte(n)
}

fn targets_json(generated_at: &str, ok: bool, routes: &str, bids: &str) -> String {
    format!(r#"{{"generated_at":"{generated_at}","days":["2026-10-21","2026-10-22","2026-10-23"],"top":50,"ok":{ok},
               "routes":[{routes}],"bids_wei_per_gas":[{bids}],"calibration":[]}}"#)
}

fn route(a: Address, b: Address, bids: Option<&str>) -> String {
    let own = bids.map(|b| format!(r#","bids_wei_per_gas":[{b}]"#)).unwrap_or_default();
    format!(r#"{{"pools":["{a:#x}","{b:#x}"],"usd":12.5,"arbs":3{own}}}"#)
}

fn write(dir: &Path, text: &str) -> std::path::PathBuf {
    let path = dir.join("targets.json");
    std::fs::write(&path, text).unwrap();
    path
}

fn load(text: &str, now: u64) -> Result<Targets, String> {
    let dir = tempfile::tempdir().unwrap();
    Targets::load(&write(dir.path(), text), now, DAY2)
}

/// One venue's inventory: `(pool, depth)` WETH/USDC records at 500 ppm.
fn inventory_dir(records: &[(u8, f64)]) -> tempfile::TempDir {
    inventory_dir_at(&records.iter().map(|&(n, depth)| (n, depth, 500)).collect::<Vec<_>>())
}

/// One venue's inventory: `(pool, depth, fee ppm)` WETH/USDC records.
fn inventory_dir_at(records: &[(u8, f64, u32)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let lines: Vec<String> = records
        .iter()
        .map(|(n, depth, fee)| {
            serde_json::json!({ "pool": format!("{:#x}", p(*n)), "token0": format!("{WETH:#x}"), "token1": format!("{USDC:#x}"),
                                "fee": fee, "fee_ppm_onchain": fee, "hub_usd_liquidity": depth })
            .to_string()
        })
        .collect();
    for v in ["uniswap_v3", "aerodrome_slipstream", "pancakeswap_v3", "aerodrome_slipstream_v3", "aerodrome_v2"] {
        std::fs::create_dir_all(dir.path().join(v)).unwrap();
        let body = if v == "uniswap_v3" { lines.join("\n") } else { String::new() };
        std::fs::write(dir.path().join(v).join("pools.jsonl"), body).unwrap();
    }
    dir
}

fn loaded(dir: &Path, include: &BTreeSet<Address>) -> Vec<u8> {
    let mut got: Vec<u8> =
        inventory::load(dir, UniverseFilter::default(), include, &apex_runtime::live::v4::HookAllowlist::default()).unwrap().iter().map(|s| s.pool.as_slice()[19]).collect();
    got.sort();
    got
}

#[test]
fn a_target_pool_below_the_floor_is_admitted_and_others_are_not() {
    // The floor is $100k: pools 1 and 2 hold $5k, pool 3 a million.
    let dir = inventory_dir(&[(1, 5e3), (2, 5e3), (3, 1e6)]);
    assert_eq!(loaded(dir.path(), &BTreeSet::new()), vec![3]);
    assert_eq!(loaded(dir.path(), &BTreeSet::from([p(1)])), vec![1, 3]);
}

/// R47: the fee cap went the depth floor's way. 23% of the rival profit on our
/// routes over 2026-11-15..18 ($2,795) sat on targeted pools over 3,000 ppm,
/// which the cap dropped although the census had seen them pay. Pricing is
/// exact at any fee, and the executors carry the fee as a uint24.
#[test]
fn a_target_pool_over_the_fee_cap_is_admitted_and_others_are_not() {
    // The cap is 500 ppm: pools 1 and 2 charge 3,988, pool 3 charges 500.
    let dir = inventory_dir_at(&[(1, 1e6, 3_988), (2, 1e6, 3_988), (3, 1e6, 500)]);
    assert_eq!(loaded(dir.path(), &BTreeSet::new()), vec![3]);
    assert_eq!(loaded(dir.path(), &BTreeSet::from([p(1)])), vec![1, 3]);
}

#[test]
fn a_target_pool_over_both_the_cap_and_the_floor_is_admitted() {
    let dir = inventory_dir_at(&[(1, 5e3, 10_000), (3, 1e6, 500)]);
    assert_eq!(loaded(dir.path(), &BTreeSet::from([p(1)])), vec![1, 3]);
}

#[test]
fn a_target_pool_with_no_fee_is_still_refused() {
    let dir = inventory_dir_at(&[(1, 1e6, 0), (3, 1e6, 500)]);
    assert_eq!(loaded(dir.path(), &BTreeSet::from([p(1)])), vec![3], "a fee of 0 is a record nobody read");
}

#[test]
fn a_target_pool_without_an_inventory_record_is_counted_not_admitted() {
    let dir = inventory_dir(&[(1, 5e3), (3, 1e6)]);
    let t = load(&targets_json("2026-10-24T01:10:00Z", true, &route(p(1), p(9), None), "1"), GENERATED).unwrap();
    let specs = inventory::load(dir.path(), UniverseFilter::default(), &t.pools(), &apex_runtime::live::v4::HookAllowlist::default()).unwrap();
    assert_eq!(specs.iter().map(|s| s.pool.as_slice()[19]).collect::<BTreeSet<_>>(), BTreeSet::from([1, 3]));
    assert_eq!(apex_runtime::shadow::targets_missing(&t, &specs), 1, "pool 9 has no record");
}

#[test]
fn routes_are_matched_weth_in_pool_first() {
    let t = load(&targets_json("2026-10-24T01:10:00Z", true, &route(p(1), p(2), None), "1"), GENERATED).unwrap();
    assert!(t.has(p(1), p(2)));
    assert!(!t.has(p(2), p(1)), "the other direction is another route");
    assert_eq!(t.pools(), BTreeSet::from([p(1), p(2)]));
}

/// P1-1: a census of 500 routes, looked up by key: each route answers for
/// itself alone, in its own direction and start token.
#[test]
fn five_hundred_routes_each_answer_for_themselves() {
    let a = |n: u16| Address::left_padding_from(&n.to_be_bytes());
    let routes: Vec<String> = (0..500u16)
        .map(|i| {
            let own = if i % 2 == 0 { format!(r#","bids_wei_per_gas":[{i}]"#) } else { String::new() };
            format!(r#"{{"pools":["{:#x}","{:#x}"],"usd":{i}.5,"arbs":3{own},"trigger_usd":[{i}.0,1.0]}}"#, a(2 * i + 1), a(2 * i + 2))
        })
        .collect();
    let t = load(&targets_json("2026-10-24T01:10:00Z", true, &routes.join(","), "1,2,3"), GENERATED).unwrap();
    assert_eq!(t.routes.len(), 500);
    for i in (0..500u16).step_by(37).chain([499]) {
        let (x, y) = (a(2 * i + 1), a(2 * i + 2));
        assert!(t.has_route(WETH, x, y));
        assert!(!t.has_route(WETH, y, x), "the other direction is another route");
        assert!(!t.has_route(USDC, x, y), "and so is the other start token");
        assert_eq!(t.usd_for(WETH, x, y), f64::from(i) + 0.5);
        assert_eq!(t.usd_for(WETH, y, x), 0.0);
        assert_eq!(t.trigger_usd_for(WETH, x, y), Some([f64::from(i), 1.0]));
        let own = [u128::from(i)];
        assert_eq!(t.bids_for(WETH, x, y), if i % 2 == 0 { &own[..] } else { &[1, 2, 3][..] });
    }
}

#[test]
fn a_route_without_twenty_bids_bids_against_everyone_s() {
    let routes = [route(p(1), p(2), Some("5,6")), route(p(3), p(4), None)].join(",");
    let t = load(&targets_json("2026-10-24T01:10:00Z", true, &routes, "1,2,3"), GENERATED).unwrap();
    assert_eq!(t.bids_for(WETH, p(1), p(2)), &[5, 6]);
    assert_eq!(t.bids_for(WETH, p(3), p(4)), &[1, 2, 3]);
    assert_eq!(t.bids_for(WETH, p(7), p(8)), &[1, 2, 3], "a route not targeted bids against everyone's too");
}

/// R41.2: a file with gap band `edges`, p(1), p(2)'s own bands `own` beside
/// its R36 list [5, 6], p(3), p(4) with neither, and everyone's [1, 2, 3].
fn banded_targets(edges: &str, own: &str) -> String {
    let banded = format!(
        r#"{{"pools":["{:#x}","{:#x}"],"usd":12.5,"arbs":3,"bids_wei_per_gas":[5,6],"bands_wei_per_gas":{own}}}"#,
        p(1),
        p(2)
    );
    let routes = [banded, route(p(3), p(4), None)].join(",");
    let t = targets_json("2026-10-24T01:10:00Z", true, &routes, "1,2,3");
    t.replacen(r#""calibration":[]"#, &format!(r#""calibration":[],"band_edges_wei":{edges}"#), 1)
}

#[test]
fn a_rung_s_winners_are_its_band_s_own_else_its_r36_list() {
    let t = load(&banded_targets("[100,1000]", "[[7],[],[9]]"), GENERATED).unwrap();
    let w = t.winners_for(WETH, p(1), p(2));
    assert_eq!(w.at(U256::from(99)), &[7], "its own band");
    assert_eq!(w.at(U256::from(100)), &[5, 6], "an edge opens the band above; under twenty of its own there, its R36 list");
    assert_eq!(w.at(U256::from(5_000)), &[9]);
    assert_eq!(t.winners_for(WETH, p(3), p(4)).at(U256::from(50)), &[1, 2, 3], "no bands of its own: R36's, everyone's");
    assert_eq!(t.winners_for(WETH, p(7), p(8)).at(U256::from(50)), &[1, 2, 3], "a route not targeted: everyone's");
}

/// A route on p(1), p(2) starting in USDC, beside `banded_targets`'s WETH one.
fn with_usdc_route(t: String, usdc: &str) -> String {
    t.replacen(r#"}],"bids_wei_per_gas""#, &format!(r#"}},{usdc}],"bids_wei_per_gas""#), 1)
}

/// WETH into a pool and USDC into it are opposite trades: each start token's
/// route bids against its own winners, whichever the file names first.
#[test]
fn two_start_tokens_on_one_pool_order_bid_against_their_own() {
    let usdc = format!(r#"{{"pools":["{:#x}","{:#x}"],"usd":1.0,"arbs":3,"start":"{USDC:#x}","bids_wei_per_gas":[8],"bands_wei_per_gas":[[8],[],[]]}}"#, p(1), p(2));
    let weth_first = with_usdc_route(banded_targets("[100,1000]", "[[7],[],[]]"), &usdc);
    let t = load(&weth_first, GENERATED).unwrap();
    assert_eq!(t.winners_for(WETH, p(1), p(2)).at(U256::from(50)), &[7]);
    assert_eq!(t.bids_for(WETH, p(1), p(2)), &[5, 6]);
    assert_eq!(t.winners_for(USDC, p(1), p(2)).at(U256::from(50)), &[8], "USDC's own band, not WETH's");
    assert_eq!(t.bids_for(USDC, p(1), p(2)), &[8], "USDC's own list, not WETH's");
    // The same two routes, USDC's named first: the same answers.
    let usdc_first = weth_first.replacen(r#""routes":[{"#, &format!(r#""routes":[{usdc},{{"#), 1);
    let usdc_first = usdc_first.replacen(&format!(r#"}},{usdc}],"bids_wei_per_gas""#), r#"}],"bids_wei_per_gas""#, 1);
    let t = load(&usdc_first, GENERATED).unwrap();
    assert_eq!(t.routes[0].start, USDC, "the fixture names USDC's first");
    assert_eq!(t.winners_for(WETH, p(1), p(2)).at(U256::from(50)), &[7]);
    assert_eq!(t.winners_for(USDC, p(1), p(2)).at(U256::from(50)), &[8]);
}

/// A start token's route with nothing of its own bids against everyone's,
/// never the other start token's on the same pools.
#[test]
fn a_route_without_its_own_winners_never_borrows_the_other_start_token_s() {
    let usdc = format!(r#"{{"pools":["{:#x}","{:#x}"],"usd":1.0,"arbs":3,"start":"{USDC:#x}"}}"#, p(1), p(2));
    let t = load(&with_usdc_route(banded_targets("[100,1000]", "[[7],[],[]]"), &usdc), GENERATED).unwrap();
    assert_eq!(t.winners_for(USDC, p(1), p(2)).at(U256::from(50)), &[1, 2, 3], "everyone's, not WETH's [7]");
    assert_eq!(t.bids_for(USDC, p(1), p(2)), &[1, 2, 3], "everyone's, not WETH's [5, 6]");
    let other = Address::with_last_byte(0xee);
    assert_eq!(t.winners_for(other, p(1), p(2)).at(U256::from(50)), &[1, 2, 3], "a start token not targeted: everyone's");
    assert_eq!(t.winners_for(WETH, p(1), p(2)).at(U256::from(50)), &[7], "WETH's is untouched");
}

#[test]
fn bands_that_do_not_line_up_are_not_read() {
    for (edges, own) in [("[1000,100]", "[[7],[],[9]]"), ("[100,1000]", "[[7],[9]]")] {
        let t = load(&banded_targets(edges, own), GENERATED).unwrap();
        assert_eq!(t.winners_for(WETH, p(1), p(2)).at(U256::from(50)), &[5, 6], "R36's: {edges} {own}");
        assert_eq!(t.winners_for(WETH, p(1), p(2)).at(U256::from(5_000)), &[5, 6], "R36's: {edges} {own}");
    }
    let t = load(&targets_json("2026-10-24T01:10:00Z", true, &route(p(1), p(2), Some("5,6")), "1,2,3"), GENERATED).unwrap();
    assert_eq!(t.winners_for(WETH, p(1), p(2)).at(U256::from(50)), t.bids_for(WETH, p(1), p(2)), "a file without bands bids as R36's did");
}

#[test]
fn a_stale_or_malformed_file_is_refused() {
    let good = targets_json("2026-10-24T01:10:00Z", true, &route(p(1), p(2), None), "1");
    assert!(load(&good, GENERATED + DAY2).is_ok(), "exactly the allowed age");
    let err = load(&good, GENERATED + DAY2 + 1).unwrap_err();
    assert!(err.contains("stale"), "{err}");
    assert!(load(&targets_json("2026-10-24T01:10:00Z", true, &route(p(1), p(1), None), "1"), GENERATED).is_err(), "equal pools");
    assert!(load(&good.replace("12.5", "NaN"), GENERATED).is_err(), "a NaN in the text");
    assert!(load(&good.replace("12.5", "1e400"), GENERATED).is_err(), "a value past f64");
    assert!(load(&good.replace("12.5", "-1.0"), GENERATED).is_err(), "a negative value");
    assert!(load(&good.replace("2026-10-24T01:10:00Z", "yesterday"), GENERATED).is_err(), "an unreadable time");
}

/// R49: a route's value split by the pool its trigger was on, first pool
/// first, when the census recorded it; a negative share is refused.
#[test]
fn a_routes_trigger_split_loads_and_a_negative_one_is_refused() {
    let split = format!(r#"{{"pools":["{:#x}","{:#x}"],"usd":12.5,"arbs":3,"trigger_usd":[3.25,9.0]}}"#, p(1), p(2));
    let routes = [split, route(p(3), p(4), None)].join(",");
    let t = load(&targets_json("2026-10-24T01:10:00Z", true, &routes, "1"), GENERATED).unwrap();
    assert_eq!(t.trigger_usd_for(WETH, p(1), p(2)), Some([3.25, 9.0]));
    assert_eq!(t.trigger_usd_for(WETH, p(3), p(4)), None, "a route the census has no split for");
    assert_eq!(t.trigger_usd_for(WETH, p(2), p(1)), None, "the other direction is another route");
    assert_eq!(t.trigger_usd_for(USDC, p(1), p(2)), None, "and so is the other start token");
    let negative = targets_json("2026-10-24T01:10:00Z", true, &routes.replace("3.25", "-3.25"), "1");
    let err = load(&negative, GENERATED).unwrap_err();
    assert!(err.contains("trigger"), "{err}");
}

/// A file stamped later than now by more than the clock skew allowed is
/// refused, not read as brand new.
#[test]
fn a_file_from_the_future_is_refused() {
    use apex_runtime::armed::targets::CLOCK_SKEW_S;
    let good = targets_json("2026-10-24T01:10:00Z", true, &route(p(1), p(2), None), "1");
    assert!(load(&good, GENERATED).is_ok());
    assert!(load(&good, GENERATED - CLOCK_SKEW_S).is_ok(), "within the skew allowed");
    let err = load(&good, GENERATED - CLOCK_SKEW_S - 1).unwrap_err();
    assert!(err.contains("future"), "{err}");
}

/// The bid rules read winners as sorted lists: one out of order is refused.
#[test]
fn winners_out_of_order_are_refused() {
    let good = load(&banded_targets("[100,1000]", "[[7,9],[],[]]"), GENERATED);
    assert!(good.is_ok(), "{good:?}");
    let everyone = targets_json("2026-10-24T01:10:00Z", true, &route(p(1), p(2), None), "3,1");
    let own = targets_json("2026-10-24T01:10:00Z", true, &route(p(1), p(2), Some("6,5")), "1");
    for (what, text) in [("everyone's", everyone), ("a route's own", own), ("a band's", banded_targets("[100,1000]", "[[9,7],[],[]]"))] {
        let err = load(&text, GENERATED).unwrap_err();
        assert!(err.contains("ascend"), "{what}: {err}");
    }
    let equal = targets_json("2026-10-24T01:10:00Z", true, &route(p(1), p(2), Some("5,5")), "1,1");
    assert!(load(&equal, GENERATED).is_ok(), "equal winners are in order");
}

/// One route, start token and pools alike, named twice is refused; the same
/// pools in the other start token are another route.
#[test]
fn one_route_named_twice_is_refused() {
    let twice = targets_json("2026-10-24T01:10:00Z", true, &[route(p(1), p(2), None), route(p(1), p(2), None)].join(","), "1");
    let err = load(&twice, GENERATED).unwrap_err();
    assert!(err.contains("twice"), "{err}");
    let usdc = format!(r#"{{"pools":["{:#x}","{:#x}"],"usd":1.0,"arbs":3,"start":"{USDC:#x}"}}"#, p(1), p(2));
    let both = targets_json("2026-10-24T01:10:00Z", true, &[route(p(1), p(2), None), usdc].join(","), "1");
    assert!(load(&both, GENERATED).is_ok(), "two start tokens: two routes");
}

/// The arming engine's settings in `mode`. Built directly: the config file
/// takes `mode: live` only under `apex canary`, with its section.
fn armed(mode: ArmedMode, targets: Option<&Path>) -> ArmedConfig {
    ArmedConfig {
        mode,
        ledger: "var/a.jsonl".into(),
        verdicts: "var/v.jsonl".into(),
        max_arms: 16,
        rungs: 6,
        window_s: 10,
        block_time_ms: 2000,
        max_head_lag_ms: 0,
        margin_wei: 0,
        band_cap_bps: 5,
        liquidity_floor_bps: 9800,
        targets: targets.map(Path::to_path_buf),
        targets_max_age_s: DAY2,
        max_priority_wei_per_gas: 20_000_000_000,
        daily_loss_budget_wei: 10_000_000_000_000_000,
        max_size_wei: 5_000_000_000_000_000_000,
        max_size_usdc: 12_000_000_000,
        l1_fee_bound_wei: 50_000_000_000_000,
        sender_reserve_wei: 200_000_000_000_000,
        live: None,
        moves: None,
        executor2: None,
        eval_simulations_per_run: 2,
        validity_floor_wei_per_gas: 0,
        bid_model: Default::default(),
        sized: None,
    }
}

fn snapshot(addr: Address, venue: Venue) -> PoolSnapshot {
    PoolSnapshot {
        spec: PoolSpec { pool: addr, venue, token0: WETH, token1: USDC, fee_ppm: 500, depth_usd: 5e6, v4: None },
        state: ClPoolState {
            sqrt_price_x96: get_sqrt_ratio_at_tick(-197_350).unwrap(),
            liquidity: 1_400_000_000_000_000_000,
            tick: -197_350,
            tick_spacing: 10,
            fee_ppm: 500,
            balance0: None,
            balance1: None,
        },
        ladder: TickLadder::new(vec![(-199_000, 1), (-196_000, -1)], -200_000, -195_000),
        decimals: (18, 6),
        factory: venue.factory(),
        code_hash: B256::repeat_byte(0xc0),
        block: 100,
        last_log: None,
        through: None,
        dynamic_fee: None,
        seq: 0,
        reserves: None,
        custom_fee: None,
    }
}

#[test]
fn targets_absent_or_unfit_is_fatal_live_and_falls_back_in_shadow() {
    use apex_runtime::shadow::{armed_cycles, load_targets};
    let dir = tempfile::tempdir().unwrap();
    let fit = write(dir.path(), &targets_json("2026-10-24T01:10:00Z", true, &route(UNI, SLIP, None), "1"));
    let unfit_dir = tempfile::tempdir().unwrap();
    let unfit = write(unfit_dir.path(), &targets_json("2026-10-24T01:10:00Z", false, &route(UNI, SLIP, None), "1"));
    let empty_dir = tempfile::tempdir().unwrap();
    let empty = write(empty_dir.path(), &targets_json("2026-10-24T01:10:00Z", true, "", "1"));

    assert!(load_targets(&armed(ArmedMode::Live, None), GENERATED).is_err(), "live needs targets");
    assert!(load_targets(&armed(ArmedMode::Live, Some(&unfit)), GENERATED).is_err(), "live refuses ok: false");
    assert!(load_targets(&armed(ArmedMode::Live, Some(&empty)), GENERATED).is_err(), "live refuses no routes");
    assert!(load_targets(&armed(ArmedMode::Live, Some(&fit)), GENERATED + DAY2 + 1).is_err(), "live refuses a stale file");
    assert!(load_targets(&armed(ArmedMode::Live, Some(&fit)), GENERATED).unwrap().is_some());
    assert!(load_targets(&armed(ArmedMode::Shadow, None), GENERATED).unwrap().is_none());
    assert!(load_targets(&armed(ArmedMode::Shadow, Some(&unfit)), GENERATED).unwrap().is_none(), "shadow falls back");
    assert!(load_targets(&armed(ArmedMode::Shadow, Some(&fit)), GENERATED + DAY2 + 1).unwrap().is_none(), "shadow falls back");

    let book: BTreeMap<Address, Arc<PoolSnapshot>> =
        [snapshot(UNI, Venue::UniswapV3), snapshot(SLIP, Venue::Slipstream)].into_iter().map(|s| (s.spec.pool, Arc::new(s))).collect();
    let (_, all) = frontier::build(ChainId::BASE, WETH, &book);
    assert_eq!(all.len(), 2, "UNI then SLIP, and SLIP then UNI");
    assert_eq!(armed_cycles(None, &all).len(), 2, "without targets, R26's cycle set");
    let t = load_targets(&armed(ArmedMode::Live, Some(&fit)), GENERATED).unwrap().unwrap();
    let armed = armed_cycles(Some(&t), &all);
    assert_eq!(armed.len(), 1);
    let c = armed.values().next().unwrap();
    assert_eq!((c.legs[0].pool, c.legs[1].pool), (UNI, SLIP), "WETH goes into UNI first");
}

/// R37: a v4 pool is named by its 32-byte ID and parsed to the address the
/// book keys it by; a route says its start token, WETH when it does not.
#[test]
fn a_v4_route_parses_to_its_key_address_and_start() {
    use apex_runtime::live::v4::key_address;
    let id = B256::repeat_byte(0xc1);
    let v4 = format!(r#"{{"pools":["{id:#x}","{:#x}"],"usd":30.0,"arbs":3,"start":"{USDC:#x}"}}"#, p(2));
    let routes = [v4, route(p(1), p(2), None)].join(",");
    let t = load(&targets_json("2026-10-24T01:10:00Z", true, &routes, "1"), GENERATED).unwrap();
    assert_eq!(t.routes[0].pools, [key_address(id), p(2)]);
    assert_eq!(t.routes[0].v4_ids, vec![id]);
    assert_eq!(t.routes[0].start, USDC);
    assert!(t.has(key_address(id), p(2)));
    assert_eq!((t.routes[1].start, t.routes[1].v4_ids.is_empty()), (WETH, true), "no start: R36's WETH");
    assert_eq!(t.pools(), BTreeSet::from([key_address(id), p(1), p(2)]));
    let bad = format!(r#"{{"pools":["0x{}","{:#x}"],"usd":1.0,"arbs":1}}"#, "c1".repeat(31), p(2));
    assert!(load(&targets_json("2026-10-24T01:10:00Z", true, &bad, "1"), GENERATED).is_err(), "neither an address nor an ID");
}

/// R37: a route arms the cycles in its own start token: WETH into a
/// WETH/USDC pool and USDC into it are opposite trades.
#[test]
fn a_route_arms_only_its_start_token_s_cycles() {
    use apex_runtime::shadow::armed_cycles;
    let book: BTreeMap<Address, Arc<PoolSnapshot>> =
        [snapshot(UNI, Venue::UniswapV3), snapshot(SLIP, Venue::Slipstream)].into_iter().map(|s| (s.spec.pool, Arc::new(s))).collect();
    let (_, all) = frontier::build_starts(ChainId::BASE, &[WETH, USDC], &book);
    assert_eq!(all.len(), 4, "two directions, two start tokens");
    let usdc = format!(r#"{{"pools":["{UNI:#x}","{SLIP:#x}"],"usd":3.0,"arbs":1,"start":"{USDC:#x}"}}"#);
    let t = load(&targets_json("2026-10-24T01:10:00Z", true, &usdc, "1"), GENERATED).unwrap();
    let armed = armed_cycles(Some(&t), &all);
    assert_eq!(armed.len(), 1);
    let c = armed.values().next().unwrap();
    assert_eq!((c.start, c.legs[0].pool, c.legs[1].pool), (USDC, UNI, SLIP));
}

/// R38: the census's contest sample rides in the targets. A malformed one is
/// unusable, with its reason, and never refuses the targets themselves: the
/// arms then bid `best_bid`, as before R38.
#[test]
fn the_contest_sample_loads_and_a_malformed_one_is_unusable() {
    let base = targets_json("2026-10-24T01:10:00Z", true, &route(p(1), p(2), None), "1,2");
    let with = |contest: &str| base.replacen(r#""calibration":[]"#, &format!(r#""calibration":[],"contest":{contest}"#), 1);
    let t = load(&base, GENERATED).unwrap();
    assert_eq!(t.share_sample().unwrap_err(), "the targets carry no contest sample");

    let good = r#"{"model_version":"r38-2026-11-01","scale":1000000000,"rows":[[0,3],[5,1]],"effective":301,"fit_ok":true,"reasons":[],"report":{"any":1}}"#;
    let s = load(&with(good), GENERATED).unwrap().share_sample().unwrap();
    assert_eq!((s.total(), s.effective, s.fit_ok, s.model_version.as_str()), (4, 301, true, "r38-2026-11-01"));
    let clamped = good.replace("[[0,3],[5,1]]", "[[0,3],[1000000000000000000,1]]");
    assert_eq!(load(&with(&clamped), GENERATED).unwrap().share_sample().unwrap().total(), 4, "the census's largest share parses");
    let unfit = good.replace(r#""fit_ok":true,"reasons":[]"#, r#""fit_ok":false,"reasons":["calibration outside 2x"]"#);
    let s = load(&with(&unfit), GENERATED).unwrap().share_sample().unwrap();
    assert!(!s.fit_ok, "unfit to send on, still judged beside the sent bid");

    for (bad, why) in [
        (good.replace("1000000000", "1000000"), "scale"),
        (good.replace("[[0,3],[5,1]]", "[[5,1],[0,3]]"), "ascending"),
        (good.replace("[[0,3],[5,1]]", "[[0,0],[5,1]]"), "weight"),
        (good.replace("[[0,3],[5,1]]", "[]"), "no rows"),
        (r#"{"rows":"nope"}"#.to_string(), "contest sample"),
    ] {
        let t = load(&with(&bad), GENERATED).expect("a bad contest sample never refuses the targets");
        let e = t.share_sample().unwrap_err();
        assert!(e.contains(why), "{why}: {e}");
    }
}
