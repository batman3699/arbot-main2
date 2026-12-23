//! R40.1: the sized call for `LeanExecutor3`, and the mirror's prediction of
//! what the executor will do with it.

use alloy_primitives::{address, Address, B256};
use apex_exec::call::CallPlan;
use apex_exec::lean2::{Lean2Lender, StartToken, USDC};
use apex_exec::lean3::{run3_calldata, Hop3Kind};
use apex_math::cl_math::get_sqrt_ratio_at_tick;
use apex_math::cl_state::ClPoolState;
use apex_math::cl_swap::TickLadder;
use apex_math::walk::{walk, WalkLeg, WalkPrice};
use apex_runtime::armed::plan::{cross_gas, sized_call, sized_outcome, SizedOutcome, SizedTerms};
use apex_runtime::live::book::PoolSnapshot;
use apex_runtime::live::calls::lean3_hop;
use apex_runtime::live::frontier::{self, Cycle, WETH};
use apex_runtime::live::gas::LEAN;
use apex_runtime::live::inventory::{PoolSpec, Venue};
use apex_types::ids::ChainId;
use ethers_core::types::U256;
use std::collections::BTreeMap;
use std::sync::Arc;

const UNI: Address = address!("d0b53D9277642d899DF5C87A3966A349A798F224");
const CAKE: Address = address!("72AB388E2E2F6FaceF59E3C3FA2C4E29011c2D38");
const EXECUTOR3: Address = address!("00000000000000000000000000000000000e3e03");
const AXIS: Address = address!("5be75e3b0aff5d1a042a5363ae36acb1d6d755ea");
const ALPHA: Address = address!("b0b24b89db0dafbe43c5b40226b63a179f592880");
const L: u128 = 1_400_000_000_000_000_000_000;

fn pool(addr: Address, venue: Venue, tick: i32, fee_ppm: u32) -> PoolSnapshot {
    let spacing = 10;
    PoolSnapshot {
        spec: PoolSpec { pool: addr, venue, token0: WETH, token1: USDC, fee_ppm, depth_usd: 5_000_000.0, v4: None },
        state: ClPoolState {
            sqrt_price_x96: get_sqrt_ratio_at_tick(tick).unwrap(),
            liquidity: L,
            tick,
            tick_spacing: spacing,
            fee_ppm,
            balance0: Some(U256::from(10u128.pow(24))),
            balance1: Some(U256::from(10u128.pow(16))),
        },
        ladder: TickLadder::new(vec![], tick - 20_000, tick + 20_000),
        decimals: (18, 6),
        factory: venue.factory(),
        code_hash: Default::default(),
        block: 100,
        last_log: None,
        through: None,
        dynamic_fee: None,
        seq: 0,
        reserves: None,
        custom_fee: None,
    }
}

fn book(pools: Vec<PoolSnapshot>) -> BTreeMap<Address, Arc<PoolSnapshot>> {
    pools.into_iter().map(|p| (p.spec.pool, Arc::new(p))).collect()
}

/// WETH/USDC on Uniswap v3 and PancakeSwap, 60 ticks apart.
fn weth_route() -> (BTreeMap<Address, Arc<PoolSnapshot>>, Cycle) {
    let snap = book(vec![pool(UNI, Venue::UniswapV3, -197_350, 500), pool(CAKE, Venue::PancakeV3, -197_290, 100)]);
    let (_, cycles) = frontier::build(ChainId(8453), WETH, &snap);
    // Of its two directions, the one that pays: sold on PancakeSwap, dear there.
    let c = cycles.into_values().find(|c| walked(&snap, c, U256::MAX, 0).is_some()).expect("a paying direction");
    (snap, c)
}

fn terms(cap: U256) -> SizedTerms {
    SizedTerms { cap, rate: None, overhead: 60_000, swap_gas: 250_000, l1_bound: 3_000_000_000, min_net: 1, max_steps: 8, read_gas: 30_000, plan4: None }
}

#[test]
fn a_sized_call_carries_the_cycle_and_its_terms() {
    let (snap, c) = weth_route();
    let t = terms(U256::exp10(18) * 5);
    let call = sized_call(&c, &snap, &t, EXECUTOR3, 8453, 1_793_900_000, Lean2Lender::Balancer, &LEAN).unwrap();
    let CallPlan::Lean3(plan) = call.plan() else { panic!("a LeanExecutor3 plan") };
    assert_eq!((plan.lender, plan.start, plan.cap), (Lean2Lender::Balancer, StartToken::Weth, 5 * 10u128.pow(18)));
    assert_eq!((plan.rate, plan.gas_overhead, plan.swap_gas, plan.l1_bound, plan.min_net, plan.max_steps), (0, 60_000, 250_000, 3_000_000_000, 1, 8));
    assert_eq!(plan.hops[1].token_out, WETH, "ends in what it borrowed");
    assert_eq!(plan.hops[0].tick_spacing, 10, "the spacing is the book's");
    assert_eq!(call.data(), &run3_calldata(plan).unwrap()[..]);
    assert_eq!((call.to(), call.chain_id()), (EXECUTOR3, 8453));
}

#[test]
fn the_hop_kind_and_fee_follow_the_venue() {
    let (_, c) = weth_route();
    let mut leg = c.legs[0].clone();
    let kinds = [
        (Venue::UniswapV3, Hop3Kind::UniswapV3, leg.fee_ppm),
        (Venue::PancakeV3, Hop3Kind::PancakeV3, leg.fee_ppm),
        (Venue::Slipstream, Hop3Kind::Slipstream, 0),
        (Venue::SlipstreamV3, Hop3Kind::Slipstream, 0),
    ];
    for (venue, kind, fee) in kinds {
        leg.venue = venue;
        let h = lean3_hop(&leg, 60, 30_000).unwrap();
        assert_eq!((h.kind, h.fee, h.tick_spacing, h.cross_gas), (kind, fee, 60, 30_000), "{venue:?}");
    }
    leg.venue = Venue::AerodromeV2;
    let h = lean3_hop(&leg, 60, 30_000).unwrap();
    assert_eq!((h.kind, h.fee, h.tick_spacing), (Hop3Kind::AerodromeV2, 0, 0), "its fee and reserves are read at execution");
    assert!(lean3_hop(&leg, 60, 70_000).is_err(), "a crossing's gas past two bytes");
}

#[test]
fn a_v4_hop_carries_its_key_and_the_route_borrows_from_pool_manager() {
    use apex_runtime::live::v4::{key_address, V4Key, POOL_MANAGER};
    let id = B256::repeat_byte(0x11);
    let mut v4 = pool(key_address(id), Venue::UniswapV4, -289_960, 100);
    (v4.spec.token0, v4.factory) = (AXIS, POOL_MANAGER);
    v4.spec.v4 = Some(V4Key { pool_id: id, fee: 100, tick_spacing: 1, hooks: ALPHA, native: false });
    let mut v3 = pool(UNI, Venue::UniswapV3, -289_900, 500);
    v3.spec.token0 = AXIS;
    let snap = book(vec![v4, v3]);
    let (_, cycles) = frontier::build_starts(ChainId(8453), &[USDC], &snap);
    let c = cycles.into_values().find(|c| c.legs[0].venue == Venue::UniswapV4).unwrap();
    let mut t = terms(U256::from(12_000_000_000u64));
    t.rate = Some((U256::from(3u64), U256::from(1_000_000_000u64)));
    let call = sized_call(&c, &snap, &t, EXECUTOR3, 8453, 1_793_900_000, Lean2Lender::Morpho, &LEAN).unwrap();
    let CallPlan::Lean3(plan) = call.plan() else { panic!("a LeanExecutor3 plan") };
    assert_eq!((plan.lender, plan.start), (Lean2Lender::PoolManager, StartToken::Usdc));
    let h = plan.hops[0];
    assert_eq!((h.kind, h.pool, h.fee, h.tick_spacing), (Hop3Kind::UniswapV4, ALPHA, 100, 1), "the key's hooks, fee and spacing");
}

/// R60: a v4 pool of native ETH, which the book names WETH, is hop kind 5:
/// the executor unwraps and wraps around it. `LeanExecutor2` has no such hop,
/// so R39's plan refuses it rather than swap a pool its key does not name.
#[test]
fn a_native_eth_v4_hop_is_kind_five_and_lean_executor_two_refuses_it() {
    use apex_runtime::live::calls::lean2_hop;
    use apex_runtime::live::v4::{key_address, V4Key, POOL_MANAGER};
    let id = B256::repeat_byte(0x33);
    let mut v4 = pool(key_address(id), Venue::UniswapV4, -197_350, 500);
    v4.factory = POOL_MANAGER;
    v4.spec.v4 = Some(V4Key { pool_id: id, fee: 500, tick_spacing: 10, hooks: Address::ZERO, native: true });
    let v3 = pool(UNI, Venue::UniswapV3, -197_300, 500);
    let snap = book(vec![v4, v3]);
    let (_, cycles) = frontier::build_starts(ChainId(8453), &[apex_runtime::live::frontier::WETH], &snap);
    let c = cycles.into_values().find(|c| c.legs[0].venue == Venue::UniswapV4).expect("a route through the native pool");
    let call = sized_call(&c, &snap, &terms(U256::from(10u64).pow(U256::from(19u64))), EXECUTOR3, 8453, 1_793_900_000, Lean2Lender::Morpho, &LEAN).unwrap();
    let CallPlan::Lean3(plan) = call.plan() else { panic!("a LeanExecutor3 plan") };
    assert_eq!(plan.lender, Lean2Lender::PoolManager, "inside PoolManager's unlock");
    let h = plan.hops[0];
    assert_eq!((h.kind, h.pool, h.fee, h.tick_spacing), (Hop3Kind::UniswapV4Native, Address::ZERO, 500, 10));
    assert!(lean2_hop(&c.legs[0], alloy_primitives::U256::from(1), alloy_primitives::U256::from(1)).is_err(), "LeanExecutor2 has no native hop");
}

/// R51: `LeanExecutor3` composes a v4 pool's protocol fee at execution
/// (`LeanPools3.load`), as the book does (R50), so the mirror sizes the route
/// at the composed fee: a trade, and a smaller one than at the key's fee alone.
/// The deployed LeanExecutor3 of R43 refused such a pool; this mirror is the
/// revision's.
#[test]
fn a_v4_pool_with_a_protocol_fee_is_sized_at_its_composed_fee() {
    use apex_runtime::live::v4::{key_address, V4Key, POOL_MANAGER};
    let id = B256::repeat_byte(0x11);
    let mut v4 = pool(key_address(id), Venue::UniswapV4, -289_960, 100);
    (v4.spec.token0, v4.factory) = (AXIS, POOL_MANAGER);
    v4.spec.v4 = Some(V4Key { pool_id: id, fee: 100, tick_spacing: 1, hooks: ALPHA, native: false });
    let mut v3 = pool(UNI, Venue::UniswapV3, -289_900, 500);
    v3.spec.token0 = AXIS;
    let mut t = terms(U256::from(12_000_000_000u64));
    t.rate = Some((U256::from(3u64), U256::from(1_000_000_000u64)));
    let price = U256::from(10_000_000u64);
    let snap = book(vec![v4.clone(), v3.clone()]);
    let (_, cycles) = frontier::build_starts(ChainId(8453), &[USDC], &snap);
    let c = cycles
        .into_values()
        .find(|c| matches!(sized_outcome(c, &snap, &t, price, &LEAN), SizedOutcome::Trade { .. }))
        .expect("a v4 route that trades");
    let gross = |o: SizedOutcome| match o {
        SizedOutcome::Trade { gross, .. } => gross,
        SizedOutcome::NoTrade(r) => panic!("NoTrade({r}): the composed fee is the executor's, and it trades"),
    };
    let at_key = gross(sized_outcome(&c, &snap, &t, price, &LEAN));
    // 10 pips each way composed with the key's 100: 110.
    v4.state.fee_ppm = 110;
    let composed = gross(sized_outcome(&c, &book(vec![v4, v3]), &t, price, &LEAN));
    assert!(composed < at_key, "{composed} at 110 pips is not less than {at_key} at the key's 100");
}

#[test]
fn the_plan_rate_is_the_books_plus_five_percent_rounded_up() {
    let mut t = terms(U256::one());
    assert_eq!(t.plan_rate(), None, "WETH carries none");
    // 3e-9 USDC units a wei: 3e9 a 1e18, then 5% more.
    t.rate = Some((U256::from(3u64), U256::from(1_000_000_000u64)));
    assert_eq!(t.plan_rate(), Some(U256::from(3_150_000_000u64)));
    t.rate = Some((U256::from(1u64), U256::from(3u64)));
    // 1e18 / 3 × 1.05 = 350,000,000,000,000,000 exactly: no rounding.
    assert_eq!(t.plan_rate(), Some(U256::from(350_000_000_000_000_000u64)));
    t.rate = Some((U256::from(1u64), U256::from(7u64)));
    // 1e18 × 105 / 700 = 150,000,000,000,000,000 exactly; 1/7 × 1.05 rounds up past it.
    assert_eq!(t.plan_rate(), Some(U256::from(150_000_000_000_000_000u64)));
    t.rate = Some((U256::from(2u64), U256::from(7u64)));
    assert_eq!(t.plan_rate(), Some(U256::from(300_000_000_000_000_000u64)));
    t.rate = Some((U256::from(1u64), U256::from(9u64)));
    assert_eq!(t.plan_rate(), Some(U256::from(116_666_666_666_666_667u64)), "rounded up");
}

fn walked(snap: &BTreeMap<Address, Arc<PoolSnapshot>>, c: &Cycle, cap: U256, wei_per_gas: u64) -> Option<apex_math::walk::Walked> {
    let leg = |i: usize| {
        let p = &snap[&c.legs[i].pool];
        WalkLeg::Cl { state: &p.state, ladder: &p.ladder, zero_for_one: c.legs[i].zero_for_one, cross_gas: cross_gas(&c.legs[i], &LEAN) }
    };
    walk([leg(0), leg(1)], cap, WalkPrice { wei_per_gas: U256::from(wei_per_gas), rate: None }, 8)
}

#[test]
fn the_outcome_is_the_walks_size_and_reports_what_the_limits_left() {
    let (snap, c) = weth_route();
    let free = walked(&snap, &c, U256::MAX, 10_000_000).unwrap();
    let SizedOutcome::Trade { size, gross, beyond_cap, beyond_steps, .. } =
        sized_outcome(&c, &snap, &terms(U256::MAX), U256::from(10_000_000u64), &LEAN)
    else {
        panic!("a trade")
    };
    assert_eq!(size, free.size);
    assert!(gross > U256::zero());
    assert_eq!(beyond_cap, U256::zero(), "nothing left under no cap");
    assert_eq!(beyond_steps, U256::zero(), "the walk finished within its steps");

    let cap = free.size / 4;
    let SizedOutcome::Trade { size, walked, beyond_cap, .. } = sized_outcome(&c, &snap, &terms(cap), U256::from(10_000_000u64), &LEAN) else {
        panic!("a capped trade")
    };
    assert_eq!(size, cap);
    assert!(walked.capped);
    assert!(beyond_cap > U256::zero(), "the cap left value");
}

#[test]
fn no_gap_and_a_floor_too_high_are_no_trades() {
    let (snap, c) = weth_route();
    let flat = book(vec![pool(UNI, Venue::UniswapV3, -197_350, 500), pool(CAKE, Venue::PancakeV3, -197_350, 100)]);
    let (_, cycles) = frontier::build(ChainId(8453), WETH, &flat);
    for cycle in cycles.values() {
        assert_eq!(sized_outcome(cycle, &flat, &terms(U256::MAX), U256::from(10_000_000u64), &LEAN), SizedOutcome::NoTrade(0));
    }
    // At a million gwei a gas, the reads and swaps cost more than the gap pays.
    let dear = U256::from(1_000_000_000_000_000u64);
    assert_eq!(sized_outcome(&c, &snap, &terms(U256::MAX), dear, &LEAN), SizedOutcome::NoTrade(1));
    let mut gone = snap.clone();
    gone.remove(&c.legs[1].pool);
    assert_eq!(sized_outcome(&c, &gone, &terms(U256::MAX), U256::one(), &LEAN), SizedOutcome::NoTrade(2));
}

// ------------------------------------------------- P0-1: LeanExecutor4

const EXECUTOR4: Address = address!("00000000000000000000000000000000000e3e04");

fn terms4(cap: U256) -> SizedTerms {
    use apex_runtime::armed::lines::Plan4;
    use apex_runtime::live::gas::{HOOK_SAVING4, SIZED4};
    SizedTerms { plan4: Some(Plan4 { hook_saving: HOOK_SAVING4, step_gas: SIZED4.step, cached: 0 }), ..terms(cap) }
}

/// Plan 4's terms with the trigger's hooked hop expected cached (P0-7).
fn terms4_cached(cap: U256) -> SizedTerms {
    let mut t = terms4(cap);
    t.plan4 = t.plan4.map(|p| apex_runtime::armed::lines::Plan4 { cached: 1, ..p });
    t
}

#[test]
fn a_plan4_call_carries_the_cycle_its_terms_and_no_lender() {
    use apex_exec::lean4::{lean4_commitment, run4_calldata, Hop4Kind};
    use apex_runtime::live::gas::HOOK_SAVING4;
    let (snap, c) = weth_route();
    let call = sized_call(&c, &snap, &terms4(U256::exp10(18) * 5), EXECUTOR4, 8453, 1_793_900_000, Lean2Lender::Balancer, &LEAN).unwrap();
    let CallPlan::Lean4(plan) = call.plan() else { panic!("a LeanExecutor4 plan") };
    assert_eq!((plan.start, plan.cap, plan.rate, plan.deadline), (WETH, 5 * 10u128.pow(18), 0, 1_793_900_000));
    assert_eq!(
        (plan.gas_overhead, plan.swap_gas, plan.hook_saving, plan.l1_bound, plan.min_net, plan.max_steps),
        (60_000, 250_000, HOOK_SAVING4, 3_000_000_000, 1, 8)
    );
    assert_eq!(plan.hops.len(), 2);
    assert_eq!(plan.hops[1].token_out, WETH, "ends in its start");
    let kinds: Vec<Hop4Kind> = plan.hops.iter().map(|h| h.kind).collect();
    let want: Vec<Hop4Kind> =
        c.legs.iter().map(|l| if l.venue == Venue::UniswapV3 { Hop4Kind::UniswapV3 } else { Hop4Kind::PancakeV3 }).collect();
    assert_eq!(kinds, want);
    for (h, l) in plan.hops.iter().zip(&c.legs) {
        assert_eq!((h.pool, h.fee, h.tick_spacing, u64::from(h.cross_gas)), (l.pool, l.fee_ppm, 10, cross_gas(l, &LEAN)));
    }
    assert_eq!(call.data(), &run4_calldata(plan).unwrap()[..]);
    assert_eq!((call.to(), call.chain_id()), (EXECUTOR4, 8453));
    assert_eq!(call.commitment(), lean4_commitment(plan, 8453, EXECUTOR4).unwrap(), "committed to its executor and chain");
    // The same terms with no plan 4 are LeanExecutor3's.
    let three = sized_call(&c, &snap, &terms(U256::exp10(18) * 5), EXECUTOR3, 8453, 1_793_900_000, Lean2Lender::Balancer, &LEAN).unwrap();
    assert!(matches!(three.plan(), CallPlan::Lean3(_)));
}

/// A USDC route on plan 4 carries the rate, as plan 3's, and its v4 hop needs
/// no lender: hop 0's pool, or PoolManager's unlock, pays first.
#[test]
fn a_plan4_usdc_route_with_a_v4_hop_carries_its_rate_and_key() {
    use apex_exec::lean4::Hop4Kind;
    use apex_runtime::live::v4::{key_address, V4Key, POOL_MANAGER};
    let id = B256::repeat_byte(0x11);
    let mut v4 = pool(key_address(id), Venue::UniswapV4, -289_960, 100);
    (v4.spec.token0, v4.factory) = (AXIS, POOL_MANAGER);
    v4.spec.v4 = Some(V4Key { pool_id: id, fee: 100, tick_spacing: 1, hooks: ALPHA, native: false });
    let mut v3 = pool(UNI, Venue::UniswapV3, -289_900, 500);
    v3.spec.token0 = AXIS;
    let snap = book(vec![v4, v3]);
    let (_, cycles) = frontier::build_starts(ChainId(8453), &[USDC], &snap);
    let c = cycles.into_values().find(|c| c.legs[0].venue == Venue::UniswapV4).unwrap();
    let mut t = terms4(U256::from(12_000_000_000u64));
    t.rate = Some((U256::from(3u64), U256::from(1_000_000_000u64)));
    let call = sized_call(&c, &snap, &t, EXECUTOR4, 8453, 1_793_900_000, Lean2Lender::Morpho, &LEAN).unwrap();
    let CallPlan::Lean4(plan) = call.plan() else { panic!("a LeanExecutor4 plan") };
    assert_eq!((plan.start, plan.rate), (USDC, 3_150_000_000));
    let h = plan.hops[0];
    assert_eq!((h.kind, h.pool, h.fee, h.tick_spacing), (Hop4Kind::UniswapV4, ALPHA, 100, 1), "the key's hooks, fee and spacing");
}

#[test]
fn a_plan4_hop_carries_the_fees_plan3_read_on_chain() {
    use apex_exec::lean4::Hop4Kind;
    use apex_runtime::live::book::DynamicFee;
    use apex_runtime::live::calls::lean4_hop;
    use apex_runtime::live::v4::V4Key;
    let (_, c) = weth_route();
    let mut leg = c.legs[0].clone();
    let mut p = pool(leg.pool, leg.venue, -197_350, 500);
    p.state.tick_spacing = 60;
    let kinds = [
        (Venue::UniswapV3, Hop4Kind::UniswapV3, leg.fee_ppm),
        (Venue::PancakeV3, Hop4Kind::PancakeV3, leg.fee_ppm),
        (Venue::Slipstream, Hop4Kind::Slipstream, 0),
        (Venue::SlipstreamV3, Hop4Kind::Slipstream, 0),
    ];
    for (venue, kind, fee) in kinds {
        leg.venue = venue;
        let h = lean4_hop(&leg, &p, 30_000).unwrap();
        assert_eq!((h.kind, h.pool, h.fee, h.tick_spacing, h.cross_gas), (kind, leg.pool, fee, 60, 30_000), "{venue:?}");
    }
    // Aerodrome v2: the book's fee, 30 bps as 3,000 ppm, and no spacing.
    leg.venue = Venue::AerodromeV2;
    p.state.fee_ppm = 3_000;
    let h = lean4_hop(&leg, &p, 0).unwrap();
    assert_eq!((h.kind, h.fee, h.tick_spacing), (Hop4Kind::AerodromeV2, 3_000, 0));
    // The hooked pool: what the block's first swap pays, at the pool's tick.
    leg.venue = Venue::SlipstreamHook;
    p.state.fee_ppm = 2_500;
    assert_eq!(lean4_hop(&leg, &p, 0).unwrap().fee, 2_500, "with no fee module read, the book's fee");
    let module = DynamicFee { base: 400, cap: 10_000, scaling: 2_000_000, initial: None, seconds_ago: 1_800, twap_tick: Some(-197_300) };
    p.dynamic_fee = Some(module);
    // 400 + |−197,350 − (−197,300)| × 2: 500.
    let h = lean4_hop(&leg, &p, 0).unwrap();
    assert_eq!((h.kind, h.fee), (Hop4Kind::SlipstreamHooked, 500));
    p.dynamic_fee = Some(DynamicFee { initial: Some(9_000), ..module });
    assert_eq!(lean4_hop(&leg, &p, 0).unwrap().fee, 9_000, "the first swap's fee, when the pool sets one");
    p.dynamic_fee = Some(DynamicFee::FREE);
    assert_eq!(lean4_hop(&leg, &p, 0).unwrap().fee, 1, "1 ppm, never 0: 0 would have the executor run fee()");
    assert!(lean4_hop(&leg, &p, 70_000).is_err(), "a crossing's gas past two bytes");
    // v4: the key's hooks, fee and spacing; native ETH is kind 5.
    leg.venue = Venue::UniswapV4;
    leg.v4 = Some(V4Key { pool_id: B256::repeat_byte(1), fee: 3_000, tick_spacing: 60, hooks: ALPHA, native: false });
    let h = lean4_hop(&leg, &p, 0).unwrap();
    assert_eq!((h.kind, h.pool, h.fee, h.tick_spacing), (Hop4Kind::UniswapV4, ALPHA, 3_000, 60));
    leg.v4 = leg.v4.map(|k| V4Key { native: true, ..k });
    assert_eq!(lean4_hop(&leg, &p, 0).unwrap().kind, Hop4Kind::UniswapV4Native);
    leg.v4 = None;
    assert!(lean4_hop(&leg, &p, 0).is_err(), "a v4 pool with no key");
}

/// P0-2: a plan 4 trade's gas counts each boundary past the first at the
/// model's step, beyond its crossings; plan 3's model has no such term. The
/// gas limit pays each step at it too.
#[test]
fn a_plan4_trade_pays_its_steps_and_its_limit_covers_them() {
    use apex_math::walk::Walked;
    use apex_runtime::live::gas::SIZED4;
    let (three, four) = (terms(U256::MAX), terms4(U256::MAX));
    let w = |steps| Walked { size: U256::one(), steps, capped: false, truncated: false, ladder_end: false, cross_gas: 50_000, work: Default::default() };
    assert_eq!(three.walk_gas(&w(3)), 50_000);
    assert_eq!(four.walk_gas(&w(3)), 50_000 + 2 * SIZED4.step);
    assert_eq!(four.walk_gas(&w(1)), 50_000, "the first boundary is in the swap's own figure");
    assert_eq!(four.walk_gas(&w(0)), 50_000);
    assert_eq!(four.trade_gas(&w(3)), 30_000 + 250_000 + 60_000 + 50_000 + 2 * SIZED4.step);
    let (_, c) = weth_route();
    let extra = u64::from(four.max_steps) * (SIZED4.step - apex_runtime::live::gas::SIZED.step);
    assert_eq!(four.gas_limit(&c, &LEAN), (three.gas_limit(&c, &LEAN) * 4 / 5 + extra) * 5 / 4);
    // P0-7: a hooked trigger's hop expected cached is priced `hookSaving`
    // less; the limit stays at the block's first swap's.
    let cached = terms4_cached(U256::MAX);
    let saving = u64::from(apex_runtime::live::gas::HOOK_SAVING4);
    assert_eq!(cached.trade_gas(&w(3)), four.trade_gas(&w(3)) - saving);
    assert_eq!(cached.walk_gas(&w(3)), four.walk_gas(&w(3)));
    assert_eq!(cached.gas_limit(&c, &LEAN), four.gas_limit(&c, &LEAN));
    let tiny = SizedTerms { read_gas: 0, swap_gas: 0, overhead: 0, ..cached };
    assert_eq!(tiny.trade_gas(&w(0)), 0, "never below nothing");
}

/// The mirror's early exit counts the same steps: a floor plan 3's model
/// clears to the wei, plan 4's misses by the steps past the first. Ticks
/// every 10 between the two prices: the trade crosses some on each pool.
#[test]
fn a_plan4_floor_counts_its_steps() {
    let ticks: Vec<(i32, i128)> = (-197_400..=-197_240).step_by(10).map(|t| (t, 0)).collect();
    let shallow = |addr, venue, tick, fee| {
        let mut p = pool(addr, venue, tick, fee);
        p.state.liquidity = L / 1_000;
        p.ladder = TickLadder::new(ticks.clone(), tick - 20_000, tick + 20_000);
        p
    };
    let snap = book(vec![shallow(UNI, Venue::UniswapV3, -197_350, 500), shallow(CAKE, Venue::PancakeV3, -197_290, 100)]);
    let (_, cycles) = frontier::build(ChainId(8453), WETH, &snap);
    let price = U256::from(10_000_000u64);
    let (c, gross, walked) = cycles
        .into_values()
        .find_map(|c| match sized_outcome(&c, &snap, &terms(U256::MAX), price, &LEAN) {
            SizedOutcome::Trade { gross, walked, .. } => Some((c, gross, walked)),
            SizedOutcome::NoTrade(_) => None,
        })
        .expect("a paying direction");
    assert!(walked.steps > 1, "{} steps: the trade crosses ticks", walked.steps);
    let three = terms(U256::MAX);
    let cost = U256::from(three.trade_gas(&walked)) * price + U256::from(three.l1_bound);
    let min_net = (gross - cost).as_u64();
    let at = |t: SizedTerms| sized_outcome(&c, &snap, &SizedTerms { min_net, ..t }, price, &LEAN);
    assert!(matches!(at(terms(U256::MAX)), SizedOutcome::Trade { .. }), "plan 3's floor is the gross, met");
    assert_eq!(at(terms4(U256::MAX)), SizedOutcome::NoTrade(1), "plan 4's is {} gas higher", u64::from(walked.steps - 1) * 21_000);
    let missed_by = U256::from(terms4(U256::MAX).trade_gas(&walked) - three.trade_gas(&walked)) * price;
    let lower = SizedTerms { min_net: min_net - missed_by.as_u64(), ..terms4(U256::MAX) };
    assert!(matches!(sized_outcome(&c, &snap, &lower, price, &LEAN), SizedOutcome::Trade { .. }), "and met when the floor is that much lower");
    // P0-7: with the trigger's hooked hop cached the floor is `hookSaving`
    // lower, as the executor's: plan 4's floor above, met.
    let saving = U256::from(apex_runtime::live::gas::HOOK_SAVING4) * price;
    assert!(saving > missed_by, "the saving outweighs {} steps", walked.steps);
    assert!(matches!(at(terms4_cached(U256::MAX)), SizedOutcome::Trade { .. }));
    let just = SizedTerms { min_net: min_net + (saving - missed_by).as_u64(), ..terms4_cached(U256::MAX) };
    assert!(matches!(sized_outcome(&c, &snap, &just, price, &LEAN), SizedOutcome::Trade { .. }), "met to the wei");
    let over = SizedTerms { min_net: just.min_net + 1, ..just };
    assert_eq!(sized_outcome(&c, &snap, &over, price, &LEAN), SizedOutcome::NoTrade(1), "and missed by one");
}
