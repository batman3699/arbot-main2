//! P1-3: any start token. `LeanExecutor4` borrows nothing, so a cycle may
//! start in any token: the sized engine prices one at the book's rate for it
//! (the deepest loaded pool pairing it with WETH or USDC), caps it at the wei
//! cap at that rate, pays the recipient's fresh balance slot in its gas, and
//! arms it on `LeanExecutor4` alone; R39 and plan 3 never take one. The
//! evaluator finds its cycle by its start token and values its fires at its
//! arm's rate.

use alloy_primitives::{address, Address};
use apex_math::cl_math::get_sqrt_ratio_at_tick;
use apex_math::cl_state::ClPoolState;
use apex_math::cl_swap::TickLadder;
use apex_runtime::armed::engine::{Engine, EngineSettings, REPRICE_BUDGET};
use apex_runtime::armed::lines::{Arm, ArmedLine, Plan4};
use apex_runtime::armed::plan::{sized_call, SizedTerms, RATE_CUSHION_PERCENT};
use apex_runtime::armed::run::{arm_cycles, cycle_through, fire_gross, other_start, sized_terms_of};
use apex_runtime::armed::sized::{Reserve, SizedEngine, SizedSettings};
use apex_runtime::armed::targets::{is_other_start, Targets};
use apex_runtime::armed::threshold::{cap_in, start_rate, start_rates, to_start, Pricing, SpikeTier};
use apex_runtime::econ::RouteCosts;
use apex_runtime::live::book::PoolSnapshot;
use apex_runtime::live::cp::Reserves;
use apex_runtime::live::frontier::{self, Cycle, WETH};
use apex_runtime::live::gas::{HOOK_SAVING4, LEAN, LEAN4, SIZED4, ZERO_SLOT_PREMIUM};
use apex_runtime::live::inventory::{PoolSpec, Venue};
use apex_exec::lean2::Lean2Lender;
use apex_types::ids::ChainId;
use ethers_core::types::U256;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

const BASE: ChainId = ChainId(8453);
const ETH: u128 = 1_000_000_000_000_000_000;
const USDC: Address = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
const CBBTC: Address = address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
/// A token no pool pairs with WETH or USDC.
const LONELY: Address = address!("00000000000000000000000000000000000000e5");
/// An 18-decimal token below WETH's address: token0 of its WETH pool.
const LOW: Address = address!("0000000000000000000000000000000000000001");
/// WETH/cbBTC pools; U is WETH/USDC and V USDC/cbBTC; D a deeper WETH/cbBTC
/// pool; W an Aerodrome v2 one.
const A: Address = address!("00000000000000000000000000000000000000a1");
const B: Address = address!("00000000000000000000000000000000000000b2");
const D: Address = address!("00000000000000000000000000000000000000d4");
const U: Address = address!("00000000000000000000000000000000000000c5");
const V: Address = address!("00000000000000000000000000000000000000c6");
const W: Address = address!("00000000000000000000000000000000000000f7");
/// WETH/USDC, USDC/cbBTC and WETH/cbBTC at about $2,690 an ether and
/// $100,000 a bitcoin: about 2,689,500 cbBTC units (0.027 BTC) an ether.
const TICKS: [i32; 3] = [-197_350, -69_080, -266_430];
const CB_PER_ETH: f64 = 2_689_500.0;
const EXECUTOR3: Address = address!("00000000000000000000000000000000000e3e03");
const EXECUTOR4: Address = address!("00000000000000000000000000000000000e3e04");
const L: u128 = 1_400_000_000_000_000_000_000;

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

fn book_of(pools: Vec<PoolSnapshot>) -> BTreeMap<Address, Arc<PoolSnapshot>> {
    pools.into_iter().map(|p| (p.spec.pool, Arc::new(p))).collect()
}

fn deeper(mut p: PoolSnapshot, depth_usd: f64) -> PoolSnapshot {
    p.spec.depth_usd = depth_usd;
    p
}

/// Two WETH/cbBTC pools priced alike.
fn pair_book() -> BTreeMap<Address, Arc<PoolSnapshot>> {
    book_of(vec![pool(A, Venue::UniswapV3, (WETH, CBBTC), (18, 8), TICKS[2]), pool(B, Venue::PancakeV3, (WETH, CBBTC), (18, 8), TICKS[2])])
}

/// The rate's cbBTC units an ether.
fn per_eth(rate: (U256, U256)) -> f64 {
    to_start(U256::from(ETH), rate).as_u128() as f64
}

/// `p`'s price now as `token`'s units per one of the other's, exactly as
/// the rate reads it from a concentrated pool.
fn price_of(p: &PoolSnapshot, token: Address) -> (U256, U256) {
    let sq = U256::try_from(p.state.sqrt_price_x96.full_mul(p.state.sqrt_price_x96)).unwrap();
    let two_192 = U256::one() << 192;
    if p.spec.token1 == token { (sq, two_192) } else { (two_192, sq) }
}

// ------------------------------------------------------------- the rate

#[test]
fn another_start_token_is_priced_at_its_pool_with_weth() {
    let book = pair_book();
    let rate = start_rate(&book, CBBTC).expect("a WETH/cbBTC pool");
    assert_eq!(rate, price_of(&book[&A], CBBTC), "cbBTC is token1: sqrtP² / 2^192 a wei");
    assert!((per_eth(rate) / CB_PER_ETH - 1.0).abs() < 1e-4, "{}", per_eth(rate));
    // A token below WETH's address is its pool's token0: the inverse. Here
    // half an ether, so two of its units a wei.
    let low = book_of(vec![pool(A, Venue::UniswapV3, (LOW, WETH), (18, 18), -6_932)]);
    let rate = start_rate(&low, LOW).unwrap();
    assert_eq!(rate, price_of(&low[&A], LOW));
    assert!((per_eth(rate) / 2e18 - 1.0).abs() < 1e-3, "{}", per_eth(rate));
}

#[test]
fn a_pool_with_usdc_is_priced_through_the_books_usdc_rate() {
    let usdc = pool(U, Venue::UniswapV3, (WETH, USDC), (18, 6), TICKS[0]);
    let cb = pool(V, Venue::PancakeV3, (USDC, CBBTC), (6, 8), TICKS[1]);
    let through = start_rate(&book_of(vec![usdc.clone(), cb.clone()]), CBBTC).expect("cbBTC a USDC, USDC a wei");
    let direct = start_rate(&pair_book(), CBBTC).unwrap();
    // The ticks sum round the triangle: the same price, to the roundings.
    assert!((per_eth(through) / per_eth(direct) - 1.0).abs() < 1e-6, "{} against {}", per_eth(through), per_eth(direct));
    assert_eq!(start_rate(&book_of(vec![cb]), CBBTC), None, "no WETH/USDC pool: no USDC rate to go through");
}

#[test]
fn the_deepest_pool_sets_the_rate_and_an_empty_one_none() {
    // D is ten times deeper and 2% dearer in cbBTC: its price is the rate.
    let d = deeper(pool(D, Venue::SlipstreamV3, (WETH, CBBTC), (18, 8), TICKS[2] + 200), 50_000_000.0);
    let usdc = deeper(pool(U, Venue::UniswapV3, (WETH, USDC), (18, 6), TICKS[0]), 90_000_000.0);
    let cb = deeper(pool(V, Venue::PancakeV3, (USDC, CBBTC), (6, 8), TICKS[1]), 20_000_000.0);
    let book = book_of(vec![pool(A, Venue::UniswapV3, (WETH, CBBTC), (18, 8), TICKS[2]), d.clone(), usdc, cb]);
    assert_eq!(start_rate(&book, CBBTC), Some(price_of(&d, CBBTC)), "by depth, whatever the pair: the deepest is D");
    assert!((per_eth(price_of(&d, CBBTC)) / CB_PER_ETH - 1.0002f64.powi(100)).abs() < 1e-3);
    // Alike in depth: the one with more in range.
    let mut more = pool(B, Venue::PancakeV3, (WETH, CBBTC), (18, 8), TICKS[2] - 100);
    more.state.liquidity = 2 * L;
    let tied = book_of(vec![pool(A, Venue::UniswapV3, (WETH, CBBTC), (18, 8), TICKS[2]), more.clone()]);
    assert_eq!(start_rate(&tied, CBBTC), Some(price_of(&more, CBBTC)));
    // A pool with nothing in range has no price: passed over, however deep.
    let mut empty = deeper(pool(D, Venue::SlipstreamV3, (WETH, CBBTC), (18, 8), TICKS[2] + 200), 50_000_000.0);
    empty.state.liquidity = 0;
    let a = pool(A, Venue::UniswapV3, (WETH, CBBTC), (18, 8), TICKS[2]);
    assert_eq!(start_rate(&book_of(vec![a.clone(), empty.clone()]), CBBTC), Some(price_of(&a, CBBTC)));
    assert_eq!(start_rate(&book_of(vec![empty]), CBBTC), None);
}

#[test]
fn a_volatile_aerodrome_pool_is_priced_at_its_reserves() {
    let mut w = deeper(pool(W, Venue::AerodromeV2, (WETH, CBBTC), (18, 8), 0), 9_000_000.0);
    w.state.liquidity = 0;
    // 100 WETH against 2.69 BTC.
    w.reserves = Some(Reserves { reserve0: U256::from(100 * ETH), reserve1: U256::from(269_000_000u64) });
    let book = book_of(vec![pool(A, Venue::UniswapV3, (WETH, CBBTC), (18, 8), TICKS[2]), w.clone()]);
    assert_eq!(start_rate(&book, CBBTC), Some((U256::from(269_000_000u64), U256::from(100 * ETH))));
    w.reserves = Some(Reserves { reserve0: U256::from(100 * ETH), reserve1: U256::zero() });
    let a = pool(A, Venue::UniswapV3, (WETH, CBBTC), (18, 8), TICKS[2]);
    assert_eq!(start_rate(&book_of(vec![a.clone(), w]), CBBTC), Some(price_of(&a, CBBTC)), "an empty side: passed over");
}

#[test]
fn weth_usdc_and_an_unpaired_token_have_no_rate_of_their_own() {
    let mut pools = vec![pool(U, Venue::UniswapV3, (WETH, USDC), (18, 6), TICKS[0])];
    pools.extend(pair_book().values().map(|p| (**p).clone()));
    // LONELY pairs only with cbBTC.
    pools.push(pool(D, Venue::UniswapV3, (LONELY, CBBTC), (18, 8), 0));
    let book = book_of(pools);
    assert_eq!((start_rate(&book, WETH), start_rate(&book, USDC)), (None, None), "R37 prices those");
    assert_eq!(start_rate(&book, LONELY), None, "paired with neither");
    let rates = start_rates(&book, &BTreeSet::from([CBBTC, LONELY]));
    assert_eq!(rates.keys().copied().collect::<Vec<_>>(), vec![CBBTC]);
    assert_eq!(rates[&CBBTC], start_rate(&book, CBBTC).unwrap());
}

// ------------------------------------------------------------- caps

#[test]
fn a_cap_in_another_token_is_the_wei_cap_at_its_rate() {
    // 269 cbBTC units in 1e14 wei: 2,690,000 an ether.
    let rate = (U256::from(269u64), U256::from(100_000_000_000_000u64));
    assert_eq!(cap_in(WETH, 5 * ETH, 12_000_000_000, Some(rate)), Some(U256::from(5 * ETH)), "WETH's own, whatever the rate");
    assert_eq!(cap_in(USDC, 5 * ETH, 12_000_000_000, None), Some(U256::from(12_000_000_000u64)), "USDC's own (R37)");
    assert_eq!(cap_in(CBBTC, 5 * ETH, 12_000_000_000, Some(rate)), Some(U256::from(13_450_000u64)));
    assert_eq!(cap_in(CBBTC, 1, 0, Some(rate)), Some(U256::one()), "rounded up");
    assert_eq!(cap_in(CBBTC, 5 * ETH, 12_000_000_000, None), None, "no rate: no cap");
    let tier = SpikeTier { least_net_wei: 1, bid_share_bps: 1, cap_wei_per_gas: 1, senders: 1, max_size_wei: 10 * ETH, max_size_usdc: 1, max_steps: 8 };
    assert_eq!(tier.max_size(CBBTC, Some(rate)), U256::from(26_900_000u64));
    assert_eq!(tier.max_size(CBBTC, None), U256::zero(), "nothing priced");
    let s = sized_settings(Some(EXECUTOR4));
    assert_eq!(s.max_size(CBBTC, Some(rate)), U256::from(13_450_000u64));
    assert_eq!((s.max_size(WETH, None), s.max_size(USDC, None)), (U256::from(5 * ETH), U256::from(12_000_000_000u64)));
}

// ------------------------------------------------------------- pricing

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

fn cb_cycle(book: &BTreeMap<Address, Arc<PoolSnapshot>>) -> Cycle {
    frontier::route_through(BASE, CBBTC, &[A, B], book).expect("cbBTC into A, back out of B")
}

#[test]
fn only_lean_executor4_s_lane_prices_another_start_token() {
    let book = pair_book();
    let c = cb_cycle(&book);
    assert!(px().for_cycle(&c).is_none(), "R39 and plan 3 take WETH and USDC alone: never priced as WETH");
    let rate = start_rate(&book, CBBTC).unwrap();
    let p = Pricing { margin_wei: U256::exp10(15), ..px() }.for_start(rate);
    assert_eq!(p.rate, Some(rate));
    assert!(p.lenders.is_none(), "plan 4 borrows nothing");
    assert_eq!(p.margin_wei, to_start(U256::exp10(15), rate), "the margin in cbBTC");
    let back = p.in_wei(p.in_start(U256::from(ETH)));
    assert!(back >= U256::from(ETH) && back - U256::from(ETH) < U256::exp10(12), "costs rounded up: {back}");
    // Plan 3 refuses it; plan 4 never goes out without a rate.
    let terms = SizedTerms {
        cap: U256::from(1_000_000u64),
        rate: None,
        overhead: u32::try_from(SIZED4.overhead).unwrap(),
        swap_gas: 200_000,
        l1_bound: 1,
        min_net: 1,
        max_steps: 8,
        read_gas: 20_000,
        plan4: None,
    };
    let three = sized_call(&c, &book, &terms, EXECUTOR3, 8453, 1, Lean2Lender::Morpho, &LEAN).unwrap_err();
    assert!(three.contains("not a start token LeanExecutor3 takes"), "{three}");
    let p4 = Some(Plan4 { hook_saving: HOOK_SAVING4, step_gas: SIZED4.step, cached: 0 });
    let unrated = sized_call(&c, &book, &SizedTerms { plan4: p4, ..terms }, EXECUTOR4, 8453, 1, Lean2Lender::Morpho, &LEAN4).unwrap_err();
    assert!(unrated.contains("carries no rate"), "{unrated}");
    let rated = SizedTerms { plan4: p4, rate: Some(rate), ..terms };
    assert!(sized_call(&c, &book, &rated, EXECUTOR4, 8453, 1, Lean2Lender::Morpho, &LEAN4).is_ok());
}

// ------------------------------------------------------------- the engine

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
        max_size_wei: 5 * ETH,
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

fn tick(e: &SizedEngine, book: &BTreeMap<Address, Arc<PoolSnapshot>>) -> Vec<ArmedLine> {
    e.tick(book, 1_000, 300_000, &px(), 1, 10_000_000_000_000_000, 1_500_000_000)
}

#[test]
fn the_sized_engine_arms_a_cbbtc_route_on_lean_executor4_at_the_deepest_pools_rate() {
    // The route's pools, and D: the deepest WETH/cbBTC pool, 2% dearer in
    // cbBTC, whose price is the rate, not the route's own.
    let d = deeper(pool(D, Venue::SlipstreamV3, (WETH, CBBTC), (18, 8), TICKS[2] + 200), 50_000_000.0);
    let mut pools: Vec<PoolSnapshot> = pair_book().values().map(|p| (**p).clone()).collect();
    pools.push(d.clone());
    let book = book_of(pools);
    let rate = price_of(&d, CBBTC);
    assert_eq!(start_rate(&book, CBBTC), Some(rate));
    // The census's cbBTC route, and WETH's through the same pools.
    let (_, cycles) = frontier::build_routes(BASE, &[], &[(CBBTC, vec![A, B]), (WETH, vec![A, B])], &book);
    let cb = cb_cycle(&book);
    assert_eq!(cycles.len(), 2);
    assert!(cycles.contains_key(&cb.id));

    let three = SizedEngine::new(cycles.clone(), sized_settings(None), BTreeSet::new());
    let on3 = tick(&three, &book);
    let on3 = arms(&on3);
    assert!(!on3.is_empty(), "WETH's route is armed on LeanExecutor3");
    assert!(on3.iter().all(|a| a.start.is_none()), "cbBTC's never: plan 3 takes WETH and USDC alone");

    let e = SizedEngine::new(cycles.clone(), sized_settings(Some(EXECUTOR4)), BTreeSet::new());
    let lines = tick(&e, &book);
    let armed = arms(&lines);
    let (in_cb, in_weth): (Vec<&Arm>, Vec<&Arm>) = armed.iter().partition(|a| a.start == Some(CBBTC));
    assert!(!in_cb.is_empty() && !in_weth.is_empty(), "both routes armed: {} and {}", in_cb.len(), in_weth.len());
    let hops = LEAN4.hop.of(Venue::UniswapV3) + LEAN4.hop.of(Venue::PancakeV3);
    for a in &in_weth {
        assert_eq!(a.start_per_eth, None);
        assert_eq!(u64::from(a.sized.as_ref().unwrap().swap_gas), hops, "the recipient holds WETH: no fresh slot");
    }
    let pools = [format!("{A:#x}"), format!("{B:#x}")];
    for a in &in_cb {
        assert_eq!(a.pools, pools, "start-in pool first");
        assert_eq!((a.executor, a.lender.as_str()), (Some(EXECUTOR4), "none"));
        assert_eq!(a.start_per_eth, Some([rate.0.to_string(), rate.1.to_string()]), "the deepest pool's price, on the arm");
        let sized = a.sized.as_ref().unwrap();
        assert!(sized.plan4.is_some());
        assert_eq!(sized.cap, to_start(U256::from(5 * ETH), rate).to_string(), "the 5 ETH cap in cbBTC");
        assert_eq!(u64::from(sized.swap_gas), hops + ZERO_SLOT_PREMIUM, "and the recipient's cbBTC balance written from zero");
        // The plan's rate: cbBTC per 1e18 wei, the cushion added, rounded up.
        let plan_rate: f64 = sized.rate.parse().unwrap();
        let cushioned = per_eth(rate) * (100 + RATE_CUSHION_PERCENT) as f64 / 100.0;
        assert!((plan_rate / cushioned - 1.0).abs() < 1e-6, "{plan_rate} against {cushioned}");
        let data = alloy_primitives::hex::decode(&a.calldata[2..]).unwrap();
        assert!(a.calldata.starts_with("0x3a276523"), "run(bytes)");
        assert_eq!(data[68], 2, "two hops");
        assert_eq!(&data[69..89], CBBTC.as_slice(), "from cbBTC");
        // The evaluator rebuilds its cycle from its start token and pools, and
        // reads its terms at the arm's rate.
        let found = arm_cycles(a, &book).unwrap();
        let again = cycle_through(&found, CBBTC, &a.pools).expect("the arm's route");
        assert_eq!(again.id, cb.id);
        let terms = sized_terms_of(a, again).unwrap();
        assert_eq!(terms.rate, Some(rate));
        assert_eq!(terms.plan_rate().map(|r| r.to_string()), Some(sized.rate.clone()));
    }

    // R39's threshold engine holds no slot of it, and never arms it.
    let r39 = Engine::new(cycles, r39_settings(), BTreeSet::new());
    assert_eq!(r39.stats().slots, 2, "WETH's route's two triggers alone");
    let r39_cb = Engine::new(BTreeMap::from([(cb.id, cb.clone())]), r39_settings(), BTreeSet::new());
    assert_eq!(r39_cb.stats().slots, 0);
    assert!(r39_cb.tick(&book, 1_000, 5_000_000, &px(), 1).iter().all(|l| !matches!(l, ArmedLine::Arm(_))));
}

#[test]
fn a_route_in_a_token_with_no_rate_is_never_armed() {
    // cbBTC paired only with LONELY: no price in wei for either.
    let book = book_of(vec![
        pool(A, Venue::UniswapV3, (LONELY, CBBTC), (18, 8), 0),
        pool(B, Venue::PancakeV3, (LONELY, CBBTC), (18, 8), 0),
    ]);
    let (_, cycles) = frontier::build_routes(BASE, &[], &[(CBBTC, vec![A, B])], &book);
    assert_eq!(cycles.len(), 1);
    assert_eq!(start_rate(&book, CBBTC), None);
    let e = SizedEngine::new(cycles, sized_settings(Some(EXECUTOR4)), BTreeSet::new());
    assert!(arms(&tick(&e, &book)).is_empty());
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

// ------------------------------------------------------------- the evaluator

#[test]
fn a_fire_in_another_start_token_is_valued_at_its_arms_rate() {
    // An 18-decimal token at half an ether: two of its units a wei.
    let t: Address = address!("00000000000000000000000000000000000000d7");
    let g = fire_gross(Some(t), Some((U256::from(2u8), U256::one())), U256::from(ETH), 2_000.0);
    assert_eq!((g.start_units, g.wei), (Some(U256::from(ETH)), Some(U256::from(ETH / 2))));
    assert_eq!(g.usd, Some(1_000.0), "before P1-3 every token but WETH was USDC: 10^12 dollars");
    let unpriced = fire_gross(Some(t), None, U256::from(ETH), 2_000.0);
    assert_eq!((unpriced.start_units, unpriced.wei, unpriced.usd), (Some(U256::from(ETH)), None, None), "no rate: at nothing");
    assert_eq!(fire_gross(Some(WETH), None, U256::from(ETH), 2_000.0), fire_gross(None, None, U256::from(ETH), 2_000.0));
    let usdc = fire_gross(Some(USDC), None, U256::from(1_500_000u64), 2_000.0);
    assert_eq!((usdc.usd, usdc.wei), (Some(1.5), Some(U256::from(750_000_000_000_000u64))), "USDC as R37 values it");
    assert!(other_start(Some(t)) && !other_start(Some(WETH)) && !other_start(Some(USDC)) && !other_start(None));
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

#[test]
fn the_census_routes_in_another_token_are_built_through_their_pools() {
    let route = |start: Option<Address>, pools: [Address; 2]| {
        let start = start.map(|s| format!(r#","start":"{s:#x}""#)).unwrap_or_default();
        format!(r#"{{"pools":["{:#x}","{:#x}"]{start},"usd":900.0,"arbs":4,"bids_wei_per_gas":[5,7]}}"#, pools[0], pools[1])
    };
    let t = targets(&[route(None, [A, B]), route(Some(CBBTC), [A, B]), route(Some(USDC), [U, V])].join(",")).unwrap();
    assert_eq!(t.other_start_routes(), vec![(CBBTC, vec![A, B])]);
    assert!(t.longer_routes().is_empty());
    assert!(t.has_route(CBBTC, A, B) && t.has_route(WETH, A, B), "one pool order, two start tokens: two routes");
    assert!(is_other_start(CBBTC) && !is_other_start(WETH) && !is_other_start(USDC));
    // The frontier enumerates no cycle from cbBTC; it builds the census's.
    let book = pair_book();
    let (_, enumerated) = frontier::build_starts(BASE, &[WETH, USDC], &book);
    assert!(enumerated.values().all(|c| c.start != CBBTC));
    let (_, built) = frontier::build_routes(BASE, &[WETH, USDC], &t.other_start_routes(), &book);
    let c = cycle_through(&built, CBBTC, &[format!("{A:#x}"), format!("{B:#x}")]).expect("the census's route");
    assert_eq!(c.legs.iter().map(|l| (l.pool, l.token_in, l.token_out)).collect::<Vec<_>>(), vec![(A, CBBTC, WETH), (B, WETH, CBBTC)]);
    let weth = cycle_through(&built, WETH, &[format!("{A:#x}"), format!("{B:#x}")]).expect("WETH's, enumerated");
    assert_ne!(weth.id, c.id, "the same pools, another start: another cycle");
}
