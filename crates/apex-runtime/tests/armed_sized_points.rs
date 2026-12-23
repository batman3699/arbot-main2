//! R40.1: pricing a slot through the mirror: the threshold at the band's
//! adverse edge, the tiers, and the expected net across the move.

use alloy_primitives::{address, Address};
use apex_math::cl_math::get_sqrt_ratio_at_tick;
use apex_math::cl_state::ClPoolState;
use apex_math::cl_swap::TickLadder;
use apex_runtime::armed::engine::BidInputs;
use apex_runtime::armed::plan::SizedTerms;
use apex_runtime::armed::targets::RouteWinners;
use apex_runtime::armed::threshold::{adverse_edge, expected_net, net_at, sized_points, spike_point, Pricing, SpikeTier, MAX_STEP, SPIKE_TIER_BASE};
use apex_runtime::econ::RouteCosts;
use apex_runtime::live::book::PoolSnapshot;
use apex_runtime::live::frontier::{self, Cycle, WETH};
use apex_runtime::live::gas::LEAN;
use apex_runtime::live::inventory::{PoolSpec, Venue};
use apex_types::ids::ChainId;
use ethers_core::types::U256;
use std::collections::BTreeMap;
use std::sync::Arc;

const USDC: Address = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
const UNI: Address = address!("d0b53D9277642d899DF5C87A3966A349A798F224");
const CAKE: Address = address!("72AB388E2E2F6FaceF59E3C3FA2C4E29011c2D38");
const L: u128 = 1_400_000_000_000_000_000_000;

fn pool(addr: Address, venue: Venue, tick: i32, fee_ppm: u32, liquidity: u128) -> PoolSnapshot {
    PoolSnapshot {
        spec: PoolSpec { pool: addr, venue, token0: WETH, token1: USDC, fee_ppm, depth_usd: 5_000_000.0, v4: None },
        state: ClPoolState {
            sqrt_price_x96: get_sqrt_ratio_at_tick(tick).unwrap(),
            liquidity,
            tick,
            tick_spacing: 10,
            fee_ppm,
            balance0: Some(U256::from(10u128.pow(24))),
            balance1: Some(U256::from(10u128.pow(16))),
        },
        ladder: TickLadder::new(vec![], tick - 30_000, tick + 30_000),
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

fn px() -> Pricing {
    Pricing {
        costs: RouteCosts { other_wei: 20_000_000_000, wei_per_gas: 5_000_000 },
        gas: LEAN,
        lenders: None,
        margin_wei: U256::zero(),
        start_per_eth: None,
        rate: None,
        usdc_lenders: None,
        pool_manager: None,
    }
}

fn terms() -> SizedTerms {
    SizedTerms { cap: U256::exp10(18) * 5, rate: None, overhead: 60_000, swap_gas: 250_000, l1_bound: 3_000_000_000, min_net: 1, max_steps: 8, read_gas: 30_000, plan4: None }
}

/// Both pools at one price: a slot whose trigger must move to open a gap.
fn slot(liquidity: u128) -> ([Arc<PoolSnapshot>; 2], Cycle) {
    let a = pool(UNI, Venue::UniswapV3, -197_350, 500, liquidity);
    let b = pool(CAKE, Venue::PancakeV3, -197_350, 100, liquidity);
    let snap: BTreeMap<Address, Arc<PoolSnapshot>> = [(UNI, Arc::new(a)), (CAKE, Arc::new(b))].into_iter().collect();
    let (_, cycles) = frontier::build(ChainId(8453), WETH, &snap);
    let c = cycles.into_values().next().unwrap();
    ([Arc::clone(&snap[&c.legs[0].pool]), Arc::clone(&snap[&c.legs[1].pool])], c)
}

const NONE: &[u128] = &[];
/// A move record that says nothing: a spike bid falls back to its threshold's net.
const NO_RECORD: fn(u32) -> f64 = |_| 0.0;

#[test]
fn the_threshold_pays_at_the_adverse_edge_and_not_a_step_before() {
    let (pair, c) = slot(L);
    let points = sized_points(&c, &pair, 0, &px(), &terms(), 5, 10, &BidInputs::winners(NONE), 20_000_000_000);
    let one = &points[0];
    assert_eq!(one.tier, 1);
    let edge = adverse_edge(&c, &pair, 0, 5).unwrap();
    let bid = one.bid.sent.per_gas;
    assert!(net_at(&c, &pair, 0, &edge, one.step, &px(), &terms(), bid).is_some(), "it pays at its threshold");
    assert!(net_at(&c, &pair, 0, &edge, one.step - 1, &px(), &terms(), bid).is_none(), "and not a step before");
}

#[test]
fn a_wider_band_raises_the_threshold() {
    let (pair, c) = slot(L);
    let step = |band| sized_points(&c, &pair, 0, &px(), &terms(), band, 10, &BidInputs::winners(NONE), 20_000_000_000)[0].step;
    assert!(step(10) > step(5));
    assert!(step(20) > step(10));
}

#[test]
fn the_adverse_edge_closes_the_gap_for_either_leg() {
    let (pair, c) = slot(L);
    for leg in 0..2 {
        let edge = adverse_edge(&c, &pair, leg, 20).unwrap();
        let other = &pair[1 - leg];
        let near = net_at(&c, &pair, leg, other, 60, &px(), &terms(), 0).expect("60 steps pay where the other pool is");
        let far = net_at(&c, &pair, leg, &edge, 60, &px(), &terms(), 0).map_or(U256::zero(), |n| n.net_wei);
        assert!(far < near.net_wei, "leg {leg}: the adverse edge pays less");
    }
}

#[test]
fn a_slot_nothing_pays_is_empty() {
    // A pool so thin no move within MAX_STEP pays its gas.
    let (pair, c) = slot(1_000_000);
    assert!(sized_points(&c, &pair, 0, &px(), &terms(), 5, 10, &BidInputs::winners(NONE), 20_000_000_000).is_empty());
    assert!(net_at(&c, &pair, 0, &pair[1], MAX_STEP, &px(), &terms(), 0).is_none());
}

#[test]
fn tier_two_needs_a_bid_at_least_twice_tier_ones() {
    let (pair, c) = slot(L);
    // No measured winners: every bid is zero, so tier 2 adds nothing.
    let flat = sized_points(&c, &pair, 0, &px(), &terms(), 5, 10, &BidInputs::winners(NONE), 20_000_000_000);
    assert_eq!(flat.len(), 1);
    // Winners bidding across three orders of magnitude: bids rise with the surplus.
    let winners: Vec<u128> = (0u32..60).map(|i| 1_000_000u128 * 10u128.pow(i % 4) * u128::from(1 + i / 4)).collect();
    let mut sorted = winners.clone();
    sorted.sort_unstable();
    let points = sized_points(&c, &pair, 0, &px(), &terms(), 5, 10, &BidInputs::winners(&sorted), 20_000_000_000);
    assert_eq!(points.len(), 2, "a second tier");
    let (one, two) = (&points[0], &points[1]);
    assert_eq!(two.tier, 2);
    assert!(two.step > one.step);
    assert!(two.bid.sent.per_gas >= one.bid.sent.per_gas * 2);
}

/// R41.2: a point bids against the winners of gaps its size: under an edge
/// above every net, that band's; over an edge at nothing, the band above's;
/// never R36's list beside them.
#[test]
fn a_point_bids_against_its_own_bands_winners() {
    let (pair, c) = slot(L);
    let winners: Vec<u128> = (0u32..60).map(|i| 1_000_000u128 * 10u128.pow(i % 4) * u128::from(1 + i / 4)).collect();
    let mut sorted = winners.clone();
    sorted.sort_unstable();
    let sent = |inputs: &BidInputs| -> Vec<u128> {
        sized_points(&c, &pair, 0, &px(), &terms(), 5, 10, inputs, 20_000_000_000).iter().map(|p| p.bid.sent.per_gas).collect()
    };
    let banded = |edge: u128, under: &[u128], over: &[u128]| RouteWinners {
        all: NONE.to_vec().into(),
        bands: Some((vec![edge].into(), vec![under.to_vec().into(), over.to_vec().into()])),
    };
    let by = |w: &RouteWinners| sent(&BidInputs { winners: &w.all, banded: Some(w), ..BidInputs::winners(NONE) });
    let plain = sent(&BidInputs::winners(&sorted));
    assert!(plain.iter().any(|b| *b > 0), "the winners price some bid");
    assert_eq!(by(&banded(u128::MAX, &sorted, NONE)), plain, "under the edge: that band's winners");
    assert_eq!(by(&banded(0, NONE, &sorted)), plain, "over an edge at nothing: the band above's");
}

#[test]
fn the_grid_grows_with_the_move_until_the_cap_holds_it() {
    let (pair, c) = slot(L);
    let p = &sized_points(&c, &pair, 0, &px(), &terms(), 5, 10, &BidInputs::winners(NONE), 20_000_000_000)[0];
    for w in p.grid.windows(2) {
        assert!(w[1].1 >= w[0].1, "{:?}", p.grid);
        assert!(w[1].0 > w[0].0);
    }
    let mut small = terms();
    small.cap = U256::exp10(15);
    let capped = &sized_points(&c, &pair, 0, &px(), &small, 5, 10, &BidInputs::winners(NONE), 20_000_000_000)[0];
    assert!(capped.grid[5].1 < p.grid[5].1, "the cap holds the biggest move's net down");
}

#[test]
fn expected_net_weights_each_bucket_by_its_chance() {
    let grid = [(1, 1.0), (2, 5.0), (4, 10.0)];
    let p = |s: u32| match s {
        1 => 0.5,
        2 => 0.2,
        _ => 0.1,
    };
    // 0.3 × 1 + 0.1 × 5 + 0.1 × 10.
    assert!((expected_net(&grid, p) - 1.8).abs() < 1e-12);
    assert_eq!(expected_net(&grid, |_| 0.0), 0.0);
}

// ------------------------------------------------------------- R43: spike tiers

const GWEI: u128 = 1_000_000_000;

fn spike(least_net_wei: u128, bid_share_bps: u32, cap_wei_per_gas: u128) -> SpikeTier {
    SpikeTier { least_net_wei, bid_share_bps, cap_wei_per_gas, senders: 1, max_size_wei: 5 * 10u128.pow(18), max_size_usdc: 12_000_000_000, max_steps: 8 }
}

/// The smallest move whose net, before any tip and with the other pool where
/// it is, reaches `least`: found one step at a time.
fn reach(pair: &[Arc<PoolSnapshot>; 2], c: &Cycle, least: u128) -> (u32, apex_runtime::armed::threshold::NetAt) {
    (1..=MAX_STEP)
        .find_map(|s| net_at(c, pair, 0, &pair[1], s, &px(), &terms(), 0).filter(|n| n.net_wei >= U256::from(least)).map(|n| (s, n)))
        .expect("the least net is within reach")
}

/// R43: a spike tier sits at the smallest move that opens its least net, and
/// tips its share of that net over the gas the trade is expected to use.
#[test]
fn a_spike_tier_sits_where_the_net_reaches_its_least_and_tips_its_share() {
    let (pair, c) = slot(L);
    let least = 10u128.pow(16);
    let tier = spike(least, 2_500, 200 * GWEI);
    let p = spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &tier, 1, &BidInputs::winners(NONE), &NO_RECORD).expect("within reach");
    assert_eq!(p.tier, SPIKE_TIER_BASE);
    let (at, net) = reach(&pair, &c, least);
    assert!(p.step >= at, "never before the least net: {} against {at}", p.step);
    let share = net.net_wei.as_u128() / 4 / u128::from(net.gas);
    assert!(share > 0);
    assert_eq!(p.bid.sent.per_gas, share, "a quarter of the net, per gas");
    assert_eq!(p.bid.choice.label(), "tier_share");
    // It still pays its own bid with the other pool at the band's adverse edge.
    let edge = adverse_edge(&c, &pair, 0, 5).unwrap();
    assert!(net_at(&c, &pair, 0, &edge, p.step, &px(), &terms(), share).is_some());
    assert!(p.grid[0].1 > 0.0, "{:?}", p.grid);
}

/// R43: the tier's own cap holds its bid, whatever the share asks.
#[test]
fn a_spike_tiers_bid_stops_at_its_own_cap() {
    let (pair, c) = slot(L);
    let p = spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &spike(10u128.pow(16), 2_500, GWEI), 1, &BidInputs::winners(NONE), &NO_RECORD).unwrap();
    assert_eq!(p.bid.sent.per_gas, GWEI);
}

/// R43: a least net no move within reach opens is no arm: the size cap holds
/// the net of even the furthest move below it.
#[test]
fn a_spike_tier_out_of_reach_is_no_point() {
    let (pair, c) = slot(L);
    assert!(spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &spike(10u128.pow(20), 2_500, 200 * GWEI), 1, &BidInputs::winners(NONE), &NO_RECORD).is_none());
}

/// R43: the share is a floor under the model's bid, not a ceiling over it:
/// winners measured above the share are bid against as before.
#[test]
fn a_spike_tier_keeps_the_models_bid_when_it_is_higher() {
    let (pair, c) = slot(L);
    let least = 10u128.pow(16);
    let winners: Vec<u128> = (1u128..=40).map(|i| i * 50_000_000).collect();
    let p = spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &spike(least, 1, 200 * GWEI), 1, &BidInputs::winners(&winners), &NO_RECORD).unwrap();
    let (_, net) = reach(&pair, &c, least);
    let share = net.net_wei.as_u128() / 10_000 / u128::from(net.gas);
    assert!(p.bid.sent.per_gas > share, "{} against the share's {share}", p.bid.sent.per_gas);
    assert_eq!(p.bid.choice.label(), "best_bid");
    assert!(p.bid.sent.p_win > 0.0);
}

/// R43: a tier starts no earlier than the point before it.
#[test]
fn a_spike_tier_starts_no_earlier_than_asked() {
    let (pair, c) = slot(L);
    let tier = spike(10u128.pow(16), 2_500, 200 * GWEI);
    let free = spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &tier, 1, &BidInputs::winners(NONE), &NO_RECORD).unwrap();
    let held = spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &tier, free.step + 7, &BidInputs::winners(NONE), &NO_RECORD).unwrap();
    assert_eq!(held.step, free.step + 7);
}

// ------------------------------------------------------------ R57 gas limit

/// R57: a sized arm's gas limit is what its own route can use: the plan's
/// reads, swaps and overhead, then every step the plan allows at the dearer
/// of the two pools' crossings (either way) plus the walk's own step, and a
/// quarter more for refunds. Before R57 every sized arm carried 1,000,000,
/// short of eight steps on a Slipstream or hooked pool.
#[test]
fn a_sized_arm_s_limit_is_its_route_s_steps_and_a_quarter_more() {
    use apex_runtime::live::gas::SIZED;
    let (_, c) = slot(L);
    // Uniswap v3 and PancakeSwap: PancakeSwap's upward crossing is dearest.
    let step = LEAN.crossing_up.pancake_v3 + SIZED.step;
    assert_eq!(step, 36_300 + 15_000);
    let most = 30_000 + 250_000 + 60_000 + 8 * step;
    assert_eq!(terms().gas_limit(&c, &LEAN), (most * 5).div_ceil(4));
}

#[test]
fn the_limit_grows_by_each_step_the_plan_allows() {
    use apex_runtime::live::gas::SIZED;
    let (_, c) = slot(L);
    let at = |max_steps| SizedTerms { max_steps, ..terms() }.gas_limit(&c, &LEAN);
    let step = LEAN.crossing_up.pancake_v3 + SIZED.step;
    assert_eq!(at(16) - at(8), (8 * step * 5).div_ceil(4));
    assert!(at(1) < at(8));
}

#[test]
fn a_slipstream_route_s_limit_is_above_the_old_fixed_million() {
    use apex_runtime::live::gas::SIZED;
    let a = pool(UNI, Venue::UniswapV3, -197_350, 500, L);
    let b = pool(CAKE, Venue::Slipstream, -197_350, 100, L);
    let snap: BTreeMap<Address, Arc<PoolSnapshot>> = [(UNI, Arc::new(a)), (CAKE, Arc::new(b))].into_iter().collect();
    let (_, cycles) = frontier::build(ChainId(8453), WETH, &snap);
    let c = cycles.into_values().next().unwrap();
    // The engine's own figures for this pair: its venues' reads and hops.
    let t = SizedTerms {
        read_gas: SIZED.read.uniswap_v3 + SIZED.read.slipstream,
        swap_gas: u32::try_from(LEAN.hop.uniswap_v3 + LEAN.hop.slipstream).unwrap(),
        overhead: u32::try_from(SIZED.overhead).unwrap(),
        ..terms()
    };
    let limit = t.gas_limit(&c, &LEAN);
    let most = SIZED.read.uniswap_v3 + SIZED.read.slipstream + LEAN.hop.uniswap_v3 + LEAN.hop.slipstream + SIZED.overhead
        + 8 * (LEAN.crossing_up.slipstream + SIZED.step);
    assert_eq!(limit, (most * 5).div_ceil(4));
    assert!(limit > 1_000_000, "{limit}");
}

/// R57's limit prices every step at the upward crossing: on every venue it
/// is the dearer way. If a table ever says otherwise, the limit must take the
/// larger of the two.
#[test]
fn every_venue_s_upward_crossing_is_its_dearer() {
    for v in [Venue::UniswapV3, Venue::Slipstream, Venue::SlipstreamV3, Venue::SlipstreamHook, Venue::PancakeV3, Venue::AerodromeV2, Venue::UniswapV4] {
        assert!(LEAN.crossing_up.of(v) >= LEAN.crossing_down.of(v), "{v:?}");
    }
}

// ------------------------------------------------------ R57.1 the fire's net

/// R57.1: a spike tier tips its share of the net a fire is expected to open:
/// the net at the threshold and at half again, twice, four and eight times
/// its move, each weighted by the chance the move ends there once it reached
/// the threshold. On 11-21 every spike fire lost to rivals bidding 102 to 231
/// gwei a gas while the arms bid 9 to 67, a share of the least net.
#[test]
fn a_spike_tier_bids_its_share_of_the_net_expected_once_it_fires() {
    let (pair, c) = slot(L);
    let least = 10u128.pow(16);
    let (at, net) = reach(&pair, &c, least);
    // Two windows in five reach `at`; a move that did reaches `s` with the
    // chance at / s.
    let chance = move |s: u32| 0.4 * if s <= at { 1.0 } else { f64::from(at) / f64::from(s) };
    let p = spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &spike(least, 2_500, 1_000 * GWEI), 1, &BidInputs::winners(NONE), &chance)
        .expect("within reach");
    let steps = [at, at * 3 / 2, at * 2, at * 4, at * 8];
    let nets: Vec<f64> = steps.iter().map(|s| net_at(&c, &pair, 0, &pair[1], *s, &px(), &terms(), 0).unwrap().net_wei.as_u128() as f64).collect();
    let ps: Vec<f64> = steps.iter().map(|s| chance(*s)).collect();
    let fire = (0..5).map(|i| (ps[i] - ps.get(i + 1).copied().unwrap_or(0.0)) * nets[i]).sum::<f64>() / ps[0];
    let share = (fire as u128) * 2_500 / 10_000 / u128::from(net.gas);
    assert_eq!(p.bid.sent.per_gas, share);
    assert!(share > net.net_wei.as_u128() / 4 / u128::from(net.gas), "above the threshold net's quarter");
    assert_eq!(p.bid.choice.label(), "tier_share");
    // The threshold moves out until the fire still pays that bid with the
    // other pool at the band's adverse edge.
    let edge = adverse_edge(&c, &pair, 0, 5).unwrap();
    assert!(net_at(&c, &pair, 0, &edge, p.step, &px(), &terms(), share).is_some());
    assert!(net_at(&c, &pair, 0, &edge, p.step - 1, &px(), &terms(), share).is_none(), "and not a step before");
}

/// A record that says nothing, no chance of the threshold or one share at
/// every move (a pool never observed), leaves the bid on the threshold's net.
#[test]
fn a_move_record_that_says_nothing_bids_from_the_threshold_net() {
    let (pair, c) = slot(L);
    let least = 10u128.pow(16);
    let (_, net) = reach(&pair, &c, least);
    let threshold = net.net_wei.as_u128() / 4 / u128::from(net.gas);
    for chance in [(|_| 0.0) as fn(u32) -> f64, |_| 0.5] {
        let p = spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &spike(least, 2_500, 1_000 * GWEI), 1, &BidInputs::winners(NONE), &chance).unwrap();
        assert_eq!(p.bid.sent.per_gas, threshold);
    }
}

// ------------------------------------------------------------- P0-3: the validity floor

/// P0-3: a point whose rules would bid under the validity pool's floor bids
/// the floor, and its threshold moves out to where that bid still pays at the
/// band's adverse edge, and not a step before; a cap under the floor leaves
/// no point.
#[test]
fn a_point_under_the_validity_floor_bids_it_and_moves_out() {
    let (pair, c) = slot(L);
    let bare = sized_points(&c, &pair, 0, &px(), &terms(), 5, 10, &BidInputs::winners(NONE), 20_000_000_000);
    assert_eq!(bare[0].bid.sent.per_gas, 0, "no winners measured: the rules bid nothing");
    let edge = adverse_edge(&c, &pair, 0, 5).unwrap();
    let there = net_at(&c, &pair, 0, &edge, bare[0].step, &px(), &terms(), 0).unwrap();
    // Just over the whole of the bare threshold's net a gas: it no longer pays there.
    let floor = there.net_wei.as_u128() / u128::from(there.gas) + 1;
    let floored = BidInputs { floor_wei_per_gas: floor, ..BidInputs::winners(NONE) };
    let one = &sized_points(&c, &pair, 0, &px(), &terms(), 5, 10, &floored, 20_000_000_000)[0];
    assert_eq!(one.bid.sent.per_gas, floor);
    assert_eq!(one.bid.choice.label(), "validity_floor");
    assert!(one.step > bare[0].step, "the floor's tip moves the threshold out");
    assert!(net_at(&c, &pair, 0, &edge, one.step, &px(), &terms(), floor).is_some(), "it pays the floor at its threshold");
    assert!(net_at(&c, &pair, 0, &edge, one.step - 1, &px(), &terms(), floor).is_none(), "and not a step before");
    assert!(sized_points(&c, &pair, 0, &px(), &terms(), 5, 10, &floored, floor - 1).is_empty(), "a cap under the floor");
}

/// P0-3: a spike tier's bid under the floor is lifted to it too; one over it
/// is its own.
#[test]
fn a_spike_point_never_bids_under_the_validity_floor() {
    let (pair, c) = slot(L);
    let tier = spike(10u128.pow(16), 2_500, 200 * GWEI);
    let own = spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &tier, 1, &BidInputs::winners(NONE), &NO_RECORD).unwrap();
    let under = BidInputs { floor_wei_per_gas: own.bid.sent.per_gas / 2, ..BidInputs::winners(NONE) };
    let same = spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &tier, 1, &under, &NO_RECORD).unwrap();
    assert_eq!((same.step, same.bid.sent.per_gas), (own.step, own.bid.sent.per_gas), "a floor under its bid changes nothing");
    let over = BidInputs { floor_wei_per_gas: own.bid.sent.per_gas + 1, ..BidInputs::winners(NONE) };
    let lifted = spike_point(&c, &pair, 0, &px(), &terms(), 5, SPIKE_TIER_BASE, &tier, 1, &over, &NO_RECORD).unwrap();
    assert_eq!(lifted.bid.sent.per_gas, own.bid.sent.per_gas + 1);
    assert_eq!(lifted.bid.choice.label(), "validity_floor");
    assert!(lifted.step >= own.step);
}
