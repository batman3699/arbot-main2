//! P1-2: three-hop cycles. The census's triangles become cycles in trade
//! order; the sized engine prices and arms them on `LeanExecutor4` alone, each
//! at the most steps whose gas limit stays within the dearest pair's; R39 and
//! the pair pricer leave them alone; the move statistics, the evaluator and the
//! live ledger take their three pools.

use alloy_primitives::{address, Address, B256};
use apex_math::cl_math::get_sqrt_ratio_at_tick;
use apex_math::cl_state::ClPoolState;
use apex_math::cl_swap::TickLadder;
use apex_runtime::armed::engine::{Engine, EngineSettings, REPRICE_BUDGET};
use apex_runtime::armed::lines::{Arm, ArmedLine, Plan4};
use apex_runtime::armed::live_ledger::LiveRecord;
use apex_runtime::armed::moves::{route_gaps, Gap};
use apex_runtime::armed::plan::{hop_inputs, sized_outcome, SizedOutcome, SizedTerms};
use apex_runtime::armed::predicate::Predicate;
use apex_runtime::armed::run::{arm_cycles, cycle_through, sized_terms_of};
use apex_runtime::armed::sized::{move_key, steps_for, Reserve, SizedEngine, SizedSettings};
use apex_runtime::armed::targets::Targets;
use apex_runtime::armed::threshold::{trigger_up, Pricing};
use apex_runtime::econ::RouteCosts;
use apex_runtime::live::book::PoolSnapshot;
use apex_runtime::live::frontier::{self, Cycle, WETH};
use apex_runtime::live::gas::{HOOK_SAVING4, LEAN, LEAN4, N_HOP_LIMIT, SEARCH4, SIZED4};
use apex_runtime::live::inventory::{PoolSpec, Venue};
use apex_runtime::live::pricing::LiveCycle;
use apex_types::ids::ChainId;
use ethers_core::types::U256;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

const BASE: ChainId = ChainId(8453);
const USDC: Address = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
const CBBTC: Address = address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
/// WETH/USDC, USDC/cbBTC and WETH/cbBTC, at about $2,690 an ether and
/// $100,000 a bitcoin: priced alike, their ticks summing to nothing round the
/// triangle.
const A: Address = address!("00000000000000000000000000000000000000a1");
const B: Address = address!("00000000000000000000000000000000000000b2");
const C: Address = address!("00000000000000000000000000000000000000c3");
const TICKS: [i32; 3] = [-197_350, -69_080, -266_430];
const EXECUTOR3: Address = address!("00000000000000000000000000000000000e3e03");
const EXECUTOR4: Address = address!("00000000000000000000000000000000000e3e04");
const L: u128 = 1_400_000_000_000_000_000_000;
const VENUES: [Venue; 7] =
    [Venue::UniswapV3, Venue::Slipstream, Venue::SlipstreamV3, Venue::SlipstreamHook, Venue::PancakeV3, Venue::AerodromeV2, Venue::UniswapV4];

fn pool(addr: Address, venue: Venue, (token0, token1): (Address, Address), decimals: (u8, u8), tick: i32) -> PoolSnapshot {
    PoolSnapshot {
        spec: PoolSpec { pool: addr, venue, token0, token1, fee_ppm: 500, depth_usd: 5_000_000.0, v4: None },
        state: ClPoolState {
            sqrt_price_x96: get_sqrt_ratio_at_tick(tick).unwrap(),
            liquidity: L,
            tick,
            tick_spacing: 10,
            fee_ppm: 500,
            balance0: Some(U256::from(10u128.pow(30))),
            balance1: Some(U256::from(10u128.pow(30))),
        },
        ladder: TickLadder::new(vec![], tick - 30_000, tick + 30_000),
        decimals,
        factory: venue.factory(),
        code_hash: Default::default(),
        block: 100,
        last_log: None,
        through: None,
        dynamic_fee: None,
        seq: 1,
        reserves: None,
        custom_fee: None,
    }
}

/// The triangle's pools on `venues`, A's tick `moved` from where the three
/// price alike.
fn book_moved(venues: [Venue; 3], moved: i32) -> BTreeMap<Address, Arc<PoolSnapshot>> {
    [
        pool(A, venues[0], (WETH, USDC), (18, 6), TICKS[0] + moved),
        pool(B, venues[1], (USDC, CBBTC), (6, 8), TICKS[1]),
        pool(C, venues[2], (WETH, CBBTC), (18, 8), TICKS[2]),
    ]
    .into_iter()
    .map(|p| (p.spec.pool, Arc::new(p)))
    .collect()
}

fn book(venues: [Venue; 3]) -> BTreeMap<Address, Arc<PoolSnapshot>> {
    book_moved(venues, 0)
}

const VENUES3: [Venue; 3] = [Venue::UniswapV3, Venue::PancakeV3, Venue::Slipstream];

fn triangle(book: &BTreeMap<Address, Arc<PoolSnapshot>>) -> Cycle {
    frontier::route_through(BASE, WETH, &[A, B, C], book).expect("the triangle chains")
}

/// Plan 4's terms for `c` as the engine builds them, at `max_steps`.
fn terms4(c: &Cycle, max_steps: u8) -> SizedTerms {
    SizedTerms {
        cap: U256::exp10(18) * 5,
        rate: None,
        overhead: u32::try_from(SIZED4.overhead).unwrap(),
        swap_gas: u32::try_from(c.legs.iter().map(|l| LEAN4.hop.of(l.venue)).sum::<u64>()).unwrap(),
        l1_bound: 1,
        min_net: 1,
        max_steps,
        read_gas: c.legs.iter().map(|l| SIZED4.read.of(l.venue)).sum(),
        plan4: Some(Plan4 { hook_saving: HOOK_SAVING4, step_gas: SIZED4.step, cached: 0 }),
    }
}

// ------------------------------------------------------------- the frontier

#[test]
fn a_triangle_is_built_in_trade_order_whatever_the_census_order() {
    let book = book(VENUES3);
    let c = frontier::route_through(BASE, WETH, &[A, C, B], &book).expect("the rest out of trade order");
    let legs: Vec<_> = c.legs.iter().map(|l| (l.pool, l.token_in, l.token_out, l.zero_for_one)).collect();
    assert_eq!(legs, vec![(A, WETH, USDC, true), (B, USDC, CBBTC, true), (C, CBBTC, WETH, false)]);
    assert_eq!(triangle(&book).id, c.id, "one route, one cycle");
    let back = frontier::route_through(BASE, WETH, &[C, B, A], &book).unwrap();
    assert_eq!(back.legs.iter().map(|l| l.pool).collect::<Vec<_>>(), vec![C, B, A], "into C first: the other way round");
    assert_ne!(back.id, c.id);
    assert!(frontier::route_through(BASE, CBBTC, &[A, B, C], &book).is_none(), "the first pool takes the start");
    assert!(frontier::route_through(BASE, WETH, &[A, B], &book).is_none(), "it closes on its start");
    assert!(frontier::route_through(BASE, WETH, &[A, B, B], &book).is_none(), "no pool twice");
    assert!(frontier::route_through(BASE, WETH, &[A, B, Address::repeat_byte(0xdd)], &book).is_none(), "every pool loaded");
}

#[test]
fn the_frontier_builds_a_census_triangle_and_never_enumerates_one() {
    let book = book(VENUES3);
    let (_, pairs) = frontier::build_starts(BASE, &[WETH, USDC], &book);
    assert!(pairs.is_empty(), "no two of the pools trade one pair");
    let (_, cycles) = frontier::build_routes(BASE, &[WETH, USDC], &[(WETH, vec![A, C, B])], &book);
    assert_eq!(cycles.values().map(|c| c.id).collect::<Vec<_>>(), vec![triangle(&book).id]);
}

// ------------------------------------------------------------- pricing

#[test]
fn a_triangle_trades_on_plan_4_by_the_search_and_never_on_plan_3() {
    // A's ether 40 ticks dearer: a gap of 40 ticks over 15 of fees.
    let book = book_moved(VENUES3, 40);
    let c = triangle(&book);
    let terms = terms4(&c, 5);
    let price = U256::from(5_000_000u64);
    let SizedOutcome::Trade { size, mid, gross, walked, .. } = sized_outcome(&c, &book, &terms, price, &LEAN4) else {
        panic!("a 25-tick gap after fees trades")
    };
    assert_eq!(size, terms.cap, "pools this deep take the whole cap");
    assert!(walked.capped && walked.work.evals > 0, "sized by the search: {walked:?}");
    let ins = hop_inputs(&c, &book, size, &LEAN4).unwrap();
    assert_eq!((ins.len(), ins[0], ins[1]), (3, size, mid), "hop 0 takes the size; hop 1 what it paid");
    let bps = (gross * U256::from(10_000u64) / size).as_u64();
    assert!((20..=26).contains(&bps), "about the gap less the fees: {bps} bps");
    // Its gas: the reads, the swaps, the overhead and the search's work.
    let search = SEARCH4.of(&walked.work);
    assert_eq!(terms.trade_gas(&walked), terms.read_gas + u64::from(terms.swap_gas) + u64::from(terms.overhead) + walked.cross_gas + search);
    // LeanExecutor3 takes two hops: no plan 3 trades it.
    assert_eq!(sized_outcome(&c, &book, &SizedTerms { plan4: None, ..terms }, price, &LEAN4), SizedOutcome::NoTrade(2));
    // Nor does the pair pricer price it as two of its hops.
    assert!(LiveCycle::new(&c, &book).is_none());
}

/// The ceiling a triangle's limit is held to is the dearest pair's under
/// plan 4: two hooked Slipstream pools walking 16 steps.
#[test]
fn the_n_hop_limit_is_the_dearest_pair_s_at_sixteen_steps() {
    let mut most = 0;
    for x in VENUES {
        for y in VENUES {
            let pair: BTreeMap<Address, Arc<PoolSnapshot>> = [pool(A, x, (WETH, USDC), (18, 6), TICKS[0]), pool(B, y, (WETH, USDC), (18, 6), TICKS[0])]
                .into_iter()
                .map(|p| (p.spec.pool, Arc::new(p)))
                .collect();
            let (_, cycles) = frontier::build(BASE, WETH, &pair);
            for c in cycles.values() {
                most = most.max(terms4(c, 16).gas_limit(c, &LEAN4));
            }
        }
    }
    assert_eq!(apex_exec::lean3::MAX_STEPS_LIMIT, 16);
    assert_eq!(N_HOP_LIMIT, most);
    assert_eq!(N_HOP_LIMIT, 2_266_250);
}

/// Every triangle of the lane's venues walks the most steps its limit allows
/// under the ceiling: two for three hooked pools, three for two hooked pools
/// and a Slipstream one, seven for three Aerodrome v2 pools.
#[test]
fn every_triangle_walks_the_most_steps_its_limit_allows() {
    let mut seen = BTreeMap::new();
    for x in VENUES {
        for y in VENUES {
            for z in VENUES {
                let c = triangle(&book([x, y, z]));
                let t = terms4(&c, 16);
                let s = steps_for(&c, &t, &LEAN4, 16).expect("a triangle fits at some steps");
                let limit = |n: u8| SizedTerms { max_steps: n, ..t }.gas_limit(&c, &LEAN4);
                assert!(limit(s) <= N_HOP_LIMIT, "{x:?}/{y:?}/{z:?} at {s}");
                assert!(limit(s + 1) > N_HOP_LIMIT, "{x:?}/{y:?}/{z:?}: {} would fit", s + 1);
                assert_eq!(steps_for(&c, &t, &LEAN4, 2), Some(2), "never more than the tier's own");
                seen.insert((x, y, z), s);
            }
        }
    }
    assert_eq!(seen.values().min(), Some(&2));
    assert_eq!(seen[&(Venue::SlipstreamHook, Venue::SlipstreamHook, Venue::SlipstreamHook)], 2);
    assert_eq!(seen[&(Venue::Slipstream, Venue::SlipstreamHook, Venue::SlipstreamHook)], 3);
    assert_eq!(seen[&(Venue::AerodromeV2, Venue::AerodromeV2, Venue::AerodromeV2)], 7);
    assert_eq!(seen[&(Venue::UniswapV3, Venue::PancakeV3, Venue::Slipstream)], 5);
    // A pair keeps its tier's steps: its limit is funded as it was.
    let pair: BTreeMap<Address, Arc<PoolSnapshot>> =
        [pool(A, Venue::SlipstreamHook, (WETH, USDC), (18, 6), TICKS[0]), pool(B, Venue::SlipstreamHook, (WETH, USDC), (18, 6), TICKS[0])]
            .into_iter()
            .map(|p| (p.spec.pool, Arc::new(p)))
            .collect();
    let (_, cycles) = frontier::build(BASE, WETH, &pair);
    let c = cycles.values().next().unwrap();
    assert_eq!(steps_for(c, &terms4(c, 16), &LEAN4, 16), Some(16));
}

// ------------------------------------------------------------- the engines

fn px() -> Pricing {
    Pricing {
        costs: RouteCosts { other_wei: 20_000_000_000, wei_per_gas: 5_000_000 },
        gas: LEAN,
        lenders: Some(apex_runtime::live::lenders::Lenders { balancer: U256::from(10u128.pow(21)), morpho: None }),
        margin_wei: U256::zero(),
        start_per_eth: None,
        rate: None,
        usdc_lenders: None,
        pool_manager: None,
    }
}

fn sized_settings(executor4: Option<Address>) -> SizedSettings {
    SizedSettings {
        max_senders: 16,
        window_s: 10,
        block_time_ms: 200,
        band_cap_bps: 20,
        liquidity_floor_bps: 9_800,
        trigger_liquidity_floor_bps: None,
        tier2_multiple: 10,
        executor3: EXECUTOR3,
        executor4,
        chain_id: 8453,
        max_size_wei: 5 * 10u128.pow(18),
        max_size_usdc: 12_000_000_000,
        max_priority_wei_per_gas: 20_000_000_000,
        min_net_wei: 1,
        max_steps: 8,
        p_no_trade_ppm: 20_000,
        p_revert_ppm: 0,
        measured: BTreeMap::new(),
        reprice_for: Duration::MAX,
        workers: 1,
        l1_fee_bound_wei: 1_000_000_000_000,
        tiers: Vec::new(),
        reserve: Reserve::WorstCase,
        ordinary_budget_wei: u128::MAX,
    }
}

fn arms(lines: &[ArmedLine]) -> Vec<&Arm> {
    lines
        .iter()
        .filter_map(|l| match l {
            ArmedLine::Arm(a) => Some(&**a),
            _ => None,
        })
        .collect()
}

fn watched(a: &Arm) -> BTreeSet<String> {
    a.predicates
        .iter()
        .filter_map(|p| match p {
            Predicate::Storage { address, .. } => Some(address.clone()),
            Predicate::BlockNumber { .. } => None,
        })
        .collect()
}

#[test]
fn the_sized_engine_arms_a_triangle_on_lean_executor4_alone() {
    let book = book(VENUES3);
    let (_, cycles) = frontier::build_routes(BASE, &[WETH], &[(WETH, vec![A, B, C])], &book);
    let c = cycles.values().next().unwrap().clone();
    let tick = |e: &SizedEngine| e.tick(&book, 1_000, 300_000, &px(), 1, 10_000_000_000_000_000, 1_500_000_000);
    let three = SizedEngine::new(cycles.clone(), sized_settings(None), BTreeSet::new());
    assert!(arms(&tick(&three)).is_empty(), "LeanExecutor3 takes two hops: nothing is armed");
    let e = SizedEngine::new(cycles.clone(), sized_settings(Some(EXECUTOR4)), BTreeSet::new());
    let lines = tick(&e);
    let armed = arms(&lines);
    assert_eq!(armed.iter().map(|a| a.trigger_leg).collect::<BTreeSet<_>>(), BTreeSet::from([0, 1, 2]), "a slot on each pool");
    let pools: Vec<String> = [A, B, C].iter().map(|p| format!("{p:#x}")).collect();
    let steps = steps_for(&c, &terms4(&c, 8), &LEAN, 8).unwrap();
    assert_eq!(steps, 5, "the tier's 8 steps would be over the dearest pair's limit");
    for a in &armed {
        assert_eq!(a.pools, pools, "in trade order");
        assert_eq!(a.venues, vec!["UniswapV3", "PancakeV3", "Slipstream"]);
        assert_eq!((a.executor, a.lender.as_str()), (Some(EXECUTOR4), "none"));
        let sized = a.sized.as_ref().unwrap();
        assert!(sized.plan4.is_some());
        assert_eq!(sized.max_steps, steps);
        assert!(a.gas_limit <= N_HOP_LIMIT, "{}", a.gas_limit);
        assert_eq!(a.gas_limit, terms4(&c, steps).gas_limit(&c, &LEAN));
        assert_eq!(a.no_trade_gas(), SIZED4.read.uniswap_v3 + SIZED4.read.pancake_v3 + SIZED4.read.slipstream + SEARCH4.spot(3));
        // The trigger, and the two others each bounded on its adverse side.
        assert_eq!(watched(a), pools.iter().cloned().collect::<BTreeSet<_>>(), "every pool watched");
        let trigger = &pools[usize::from(a.trigger_leg)];
        assert_eq!(a.start_words.first().map(|w| &w.address), Some(trigger), "the trigger's words first");
        assert_eq!(a.start_at.iter().map(|s| s.pool.clone()).collect::<Vec<_>>(), pools);
        let data = alloy_primitives::hex::decode(&a.calldata[2..]).unwrap();
        assert!(a.calldata.starts_with("0x3a276523"), "run(bytes)");
        assert_eq!(data[68], 3, "three hops");
        assert_eq!(&data[69..89], WETH.as_slice(), "from WETH");
        // The evaluator finds its cycle by its start and pools, and reads
        // its terms with every venue's reads.
        let found = arm_cycles(a, &book).unwrap();
        let again = cycle_through(&found, WETH, &a.pools).expect("the arm's triangle");
        assert_eq!(again.id, c.id);
        let terms = sized_terms_of(a, again).unwrap();
        assert_eq!((terms.read_gas, terms.max_steps), (terms4(&c, steps).read_gas, steps));
    }
    // R39's threshold arms are a pair's: it holds no slot of a triangle.
    let r39 = Engine::new(cycles, r39_settings(), BTreeSet::new());
    assert_eq!(r39.stats().slots, 0);
    assert!(r39.tick(&book, 1_000, 5_000_000, &px(), 1).iter().all(|l| !matches!(l, ArmedLine::Arm(_))));
}

fn r39_settings() -> EngineSettings {
    EngineSettings {
        max_arms: 16,
        rungs: 6,
        window_s: 10,
        block_time_ms: 2_000,
        band_cap_bps: 5,
        liquidity_floor_bps: 9_800,
        executor: EXECUTOR3,
        executor2: None,
        chain_id: 8453,
        reprice_budget: REPRICE_BUDGET,
        reprice_for: Duration::MAX,
        workers: 1,
        max_priority_wei_per_gas: u128::MAX,
        max_size_wei: u128::MAX,
        max_size_usdc: u128::MAX,
    }
}

/// The evaluator finds an arm's cycle by its start too: WETH into a WETH/USDC
/// pool and USDC into it pass the same pools in the same order, and are
/// opposite trades.
#[test]
fn an_arm_s_cycle_is_found_by_its_start_and_its_pools() {
    let pair: BTreeMap<Address, Arc<PoolSnapshot>> = [pool(A, Venue::UniswapV3, (WETH, USDC), (18, 6), TICKS[0]), pool(B, Venue::PancakeV3, (WETH, USDC), (18, 6), TICKS[0])]
        .into_iter()
        .map(|p| (p.spec.pool, Arc::new(p)))
        .collect();
    let (_, cycles) = frontier::build_starts(BASE, &[WETH, USDC], &pair);
    let pools = [format!("{A:#x}"), format!("{B:#x}")];
    let weth = cycle_through(&cycles, WETH, &pools).unwrap();
    let usdc = cycle_through(&cycles, USDC, &pools).unwrap();
    assert_eq!((weth.start, usdc.start), (WETH, USDC));
    assert_eq!((weth.legs[0].zero_for_one, usdc.legs[0].zero_for_one), (true, false), "the same pool, opposite ways");
}

// ------------------------------------------------------------- moves

/// The engine watches a triangle's whole gap, keyed by the pool it fires on;
/// the seed, from the census's route and the inventory's tokens, the same
/// keys and values.
#[test]
fn a_triangle_s_gap_is_seeded_and_watched_under_one_key_a_pool() {
    let book = book(VENUES3);
    let c = triangle(&book);
    let tokens: BTreeMap<Address, (Address, Address)> = book.values().map(|p| (p.spec.pool, (p.spec.token0, p.spec.token1))).collect();
    let gaps = route_gaps(WETH, &[A, C, B], |p| tokens.get(&p).copied());
    assert_eq!(gaps.iter().map(|g| g.key).collect::<Vec<_>>(), (0..3).map(|leg| move_key(&c, leg)).collect::<Vec<_>>());
    let ticks: BTreeMap<Address, i32> = book.values().map(|p| (p.spec.pool, p.state.tick)).collect();
    let at = |moved: i32| {
        let ticks = ticks.clone();
        move |p: Address| ticks.get(&p).map(|t| f64::from(t + if p == A { moved } else { 0 }))
    };
    assert!(gaps.iter().all(|g| g.value(at(0)) == Some(0.0)), "priced alike: no gap");
    // A's ether dearer opens it: A's trigger sells ether there and sees it
    // rise; C, where the cycle buys ether back, sees it fall.
    assert_eq!((gaps[0].value(at(40)), trigger_up(&c, 0)), (Some(40.0), true));
    assert_eq!((gaps[2].value(at(40)), trigger_up(&c, 2)), (Some(-40.0), false));
    // A route of two pools: each one's spread over the other, as before.
    let two: BTreeMap<Address, (Address, Address)> = [(A, (WETH, USDC)), (B, (WETH, USDC))].into_iter().collect();
    let spreads = route_gaps(WETH, &[A, B], |p| two.get(&p).copied());
    assert_eq!(spreads.iter().map(|g| g.key).collect::<Vec<_>>(), vec![Gap::spread(A, B).key, Gap::spread(B, A).key]);
    assert!(route_gaps(WETH, &[A, B, Address::repeat_byte(0xdd)], |p| tokens.get(&p).copied()).is_empty(), "a pool with no record");
}

// ------------------------------------------------------------- targets

/// 2026-10-24T01:10:00Z.
const GENERATED: u64 = 1_792_804_200;

fn targets(routes: &str) -> Result<Targets, String> {
    let text = format!(
        r#"{{"generated_at":"2026-10-24T01:10:00Z","days":["2026-10-21","2026-10-22","2026-10-23"],"top":50,"ok":true,
            "routes":[{routes}],"bids_wei_per_gas":[1,2],"calibration":[]}}"#
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("targets.json");
    std::fs::write(&path, text).unwrap();
    Targets::load(&path, GENERATED + 60, 172_800)
}

fn triangle_route(pools: [Address; 3], split: &str) -> String {
    format!(r#"{{"pools":["{:#x}","{:#x}","{:#x}"],"usd":900.0,"arbs":4,"trigger_usd":[{split}],"bids_wei_per_gas":[5,7]}}"#, pools[0], pools[1], pools[2])
}

#[test]
fn a_census_triangle_loads_and_is_found_in_trade_order() {
    let t = targets(&triangle_route([A, C, B], "600.0,100.0,200.0")).unwrap();
    let r = t.route_through(WETH, &[A, B, C]).expect("in trade order");
    assert_eq!(r.pools, vec![A, C, B], "as the census listed it");
    assert_eq!(t.trigger_split(WETH, &[A, B, C]), Some(vec![600.0, 200.0, 100.0]), "each pool's share, in the order asked");
    assert_eq!(t.usd_through(WETH, &[A, B, C]), 900.0);
    assert_eq!(&*t.winners_through(WETH, &[A, B, C]).all, &[5, 7], "its own winners");
    assert_eq!(t.longer_routes(), vec![(WETH, vec![A, C, B])]);
    assert!(t.route_through(WETH, &[B, A, C]).is_none(), "the start-in pool is the route's own");
    assert!(t.route_through(USDC, &[A, B, C]).is_none(), "and its start token");
    assert!(t.pools().is_superset(&BTreeSet::from([A, B, C])));
}

#[test]
fn a_malformed_triangle_is_refused() {
    let five = format!(r#"{{"pools":["{A:#x}","{B:#x}","{C:#x}","{:#x}","{:#x}"],"usd":1.0,"arbs":1}}"#, Address::repeat_byte(1), Address::repeat_byte(2));
    assert!(targets(&five).unwrap_err().contains("a route of 5 pools: two to 4"));
    assert!(targets(&triangle_route([A, B, A], "1.0,1.0,1.0")).unwrap_err().contains("names a pool twice"));
    assert!(targets(&triangle_route([A, B, C], "1.0,1.0")).unwrap_err().contains("a trigger split of 2 values for 3 pools"));
    let twice = format!("{},{}", triangle_route([A, B, C], "1.0,1.0,1.0"), triangle_route([A, C, B], "1.0,1.0,1.0"));
    assert!(targets(&twice).unwrap_err().contains("named twice"), "one route, whatever the order of its last two pools");
}

// ------------------------------------------------------------- the live ledger

#[test]
fn a_three_pool_send_is_recorded_and_a_two_pool_ledger_still_reads() {
    let sent = LiveRecord::Submitting {
        arm_id: 9,
        pools: vec![A, B, C],
        sender: Address::repeat_byte(1),
        nonce: 7,
        tx: B256::repeat_byte(3),
        to_block: 150,
        gas_limit: 2_000_000,
        max_fee_per_gas: 1,
        max_priority_fee_per_gas: 1,
        worst_case_wei: 2_000_000,
        at_ms: 1,
        start: None,
        start_per_eth: None,
    };
    let line = serde_json::to_string(&sent).unwrap();
    assert_eq!(serde_json::from_str::<LiveRecord>(&line).unwrap(), sent);
    // A line written when pools were a pair's array.
    let old = line.replace(&format!(r#","{C:#x}""#), "");
    let LiveRecord::Submitting { pools, .. } = serde_json::from_str::<LiveRecord>(&old).unwrap() else { panic!() };
    assert_eq!(pools, vec![A, B]);
}
