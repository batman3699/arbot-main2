//! P1-1: both engines on a census of 500 routes, the shape `--top 500` would
//! arm. A measurement, not a check: it asserts nothing about time and is
//! ignored.
//!
//! ```text
//! cargo test --release -p apex-runtime --test armed_capacity_bench -- --ignored --nocapture
//! ```
//!
//! The universe: one pair of eight pools (56 routes), ten of four (120),
//! fifty of three (300) and twelve of two (24): 500 routes over 222 pools,
//! 1,000 slots, every pool's ladder the same size. A "swap" moves a pool one
//! tick, as a new version of the book. Each engine prices on three threads,
//! the host's `workers()` (a c7i.xlarge, four vCPUs); the two engines run at
//! once there, so each has about half of the machine when both are busy.
//!
//! Measured 2026-12-06 on a four-core 2.3 GHz Xeon (not the host), at 100
//! and 1,000 initialized ticks a side (the ladder's size hardly matters):
//!
//! | 500 routes, 1,000 slots     | R39                         | sized               |
//! |-----------------------------|-----------------------------|---------------------|
//! | a cold book                 | 316-356 ms, 4 passes of 256 | 260-266 ms          |
//! | a pass with nothing stale   | 2.6-4.3 ms                  | 9.5-12 ms, choosing |
//! | 1 pool swapped, 28 slots    | 14-16 ms                    | 18-20 ms            |
//! | 10 pools, 136 slots         | 52-55 ms                    | 47-53 ms            |
//! | 30 pools, 300 slots         | 87-95 ms, 44 left waiting   | 83-90 ms            |
//! | 60 pools, 540 slots         | 85-100 ms, 284 left waiting | 139-154 ms          |
//!
//! Base on the same day, all five venues' `Swap` logs over 1,200 blocks in
//! four windows across five hours: of the 222 busiest pools, 3.7 swapped in
//! a block on average (p50 3, p90 8, the most 40). So 500 routes keep up in
//! ordinary blocks, with both engines' pricing well inside a 200 ms block,
//! and fall a block or two behind only when 30 or more of their pools move
//! in one block. R39 then leaves slots for its next pass (`REPRICE_BUDGET`),
//! and its arms already out keep their predicates meanwhile.
use alloy_primitives::{address, Address};
use apex_math::cl_math::get_sqrt_ratio_at_tick;
use apex_math::cl_state::ClPoolState;
use apex_math::cl_swap::TickLadder;
use apex_runtime::armed::engine::{Engine, EngineSettings, REPRICE_BUDGET, REPRICE_FOR};
use apex_runtime::armed::sized::{Reserve, SizedEngine, SizedSettings};
use apex_runtime::armed::threshold::{Pricing, SpikeTier};
use apex_runtime::econ::RouteCosts;
use apex_runtime::live::book::{Move, PoolSnapshot};
use apex_runtime::live::frontier::{self, WETH};
use apex_runtime::live::gas::LEAN;
use apex_runtime::live::inventory::{PoolSpec, Venue};
use apex_types::ids::ChainId;
use ethers_core::types::U256;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const USDC: Address = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
const L: u128 = 14_000_000_000_000_000_000;
const WORKERS: usize = 3;
/// (pairs, pools in each).
const SHAPE: [(usize, usize); 4] = [(1, 8), (10, 4), (50, 3), (12, 2)];
const VENUES: [Venue; 4] = [Venue::UniswapV3, Venue::PancakeV3, Venue::Slipstream, Venue::SlipstreamV3];
const FEES: [u32; 8] = [500, 100, 400, 300, 3_000, 500, 100, 2_500];

fn at(n: u32, lead: u8) -> Address {
    let mut b = [0u8; 20];
    b[0] = lead;
    b[16..].copy_from_slice(&n.to_be_bytes());
    Address::from(b)
}

fn pool(address: Address, token1: Address, venue: Venue, tick: i32, fee_ppm: u32, ticks: usize) -> PoolSnapshot {
    let mut rows = Vec::new();
    for i in 1..=ticks as i32 {
        let net = (L / 400) as i128;
        rows.push((tick - 5 - 10 * i, (L / 400), net));
        rows.push((tick - 5 + 10 * i, (L / 400), -net));
    }
    PoolSnapshot {
        spec: PoolSpec { pool: address, venue, token0: WETH, token1, fee_ppm, depth_usd: 5_000_000.0, v4: None },
        state: ClPoolState {
            sqrt_price_x96: get_sqrt_ratio_at_tick(tick).unwrap(),
            liquidity: L,
            tick,
            tick_spacing: 10,
            fee_ppm,
            balance0: Some(U256::from(10u128.pow(24))),
            balance1: Some(U256::from(10u128.pow(16))),
        },
        ladder: TickLadder::with_gross(rows, tick - 40_000, tick + 40_000),
        decimals: (18, 6),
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

/// The book, and its pools busiest first: the eight-pool pair's, then the
/// four-pool pairs', and so on.
fn book(ticks: usize) -> (BTreeMap<Address, Arc<PoolSnapshot>>, Vec<Address>) {
    let (mut snap, mut order) = (BTreeMap::new(), Vec::new());
    let (mut pair, mut n) = (0u32, 0u32);
    for (pairs, pools) in SHAPE {
        for _ in 0..pairs {
            let token1 = if pair == 0 { USDC } else { at(pair, 0x90) };
            for i in 0..pools {
                n += 1;
                let p = pool(at(n, 0xb0), token1, VENUES[i % 4], -197_350 + i as i32, FEES[i % 8], ticks);
                order.push(p.spec.pool);
                snap.insert(p.spec.pool, Arc::new(p));
            }
            pair += 1;
        }
    }
    (snap, order)
}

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

fn threshold(cycles: &BTreeMap<apex_search::frontier::RouteId, frontier::Cycle>, reprice_for: Duration) -> Engine {
    // ops/canary.base.yaml's armed block.
    let settings = EngineSettings {
        max_arms: 16,
        rungs: 6,
        window_s: 10,
        block_time_ms: 200,
        band_cap_bps: 5,
        liquidity_floor_bps: 9_800,
        executor: Address::repeat_byte(0xe1),
        executor2: Some(Address::repeat_byte(0xe2)),
        chain_id: 8453,
        reprice_budget: REPRICE_BUDGET,
        reprice_for,
        workers: WORKERS,
        max_priority_wei_per_gas: 20_000_000_000,
        max_size_wei: 5 * 10u128.pow(18),
        max_size_usdc: 12_000_000_000,
    };
    Engine::new(cycles.clone(), settings, BTreeSet::new())
}

fn sized(cycles: &BTreeMap<apex_search::frontier::RouteId, frontier::Cycle>, reprice_for: Duration) -> SizedEngine {
    // The canary's sized block: one spike tier of three senders at 125 gwei.
    let tier = SpikeTier {
        least_net_wei: 47_000_000_000_000_000,
        bid_share_bps: 4_500,
        cap_wei_per_gas: 125_000_000_000,
        senders: 3,
        max_size_wei: 18 * 10u128.pow(18),
        max_size_usdc: 100_000_000_000,
        max_steps: 16,
    };
    let settings = SizedSettings {
        max_senders: 3,
        window_s: 10,
        block_time_ms: 200,
        band_cap_bps: 5,
        liquidity_floor_bps: 9_800,
        trigger_liquidity_floor_bps: None,
        tier2_multiple: 10,
        executor3: Address::repeat_byte(0xe3),
        executor4: None,
        chain_id: 8453,
        max_size_wei: 5 * 10u128.pow(18),
        max_size_usdc: 12_000_000_000,
        max_priority_wei_per_gas: 20_000_000_000,
        min_net_wei: 1,
        max_steps: 8,
        p_no_trade_ppm: 20_000,
        p_revert_ppm: 3_100,
        measured: BTreeMap::new(),
        reprice_for,
        workers: WORKERS,
        l1_fee_bound_wei: 1_000_000_000_000,
        tiers: vec![tier],
        reserve: Reserve::NoTrade,
        ordinary_budget_wei: 10_000_000_000_000_000,
    };
    SizedEngine::new(cycles.clone(), settings, BTreeSet::new())
}

/// `snap` with each of `pools` one tick on, as version `seq`.
fn swapped(snap: &BTreeMap<Address, Arc<PoolSnapshot>>, pools: &[Address], seq: u64) -> BTreeMap<Address, Arc<PoolSnapshot>> {
    let mut out = snap.clone();
    for a in pools {
        let p = &snap[a];
        let step = if seq.is_multiple_of(2) { 1 } else { -1 };
        let mut moved = p.moved(Move::Tick(p.state.tick + step)).unwrap();
        moved.seq = seq;
        out.insert(*a, Arc::new(moved));
    }
    out
}

/// The busiest `k` pools of `order`, one of each pair first: the pairs' first
/// pools, then their second, and so on.
fn spread(order: &[Address], k: usize) -> Vec<Address> {
    let mut firsts = Vec::new();
    let mut rest = Vec::new();
    let mut n = 0;
    for (pairs, pools) in SHAPE {
        for _ in 0..pairs {
            for i in 0..pools {
                if i == 0 {
                    firsts.push(order[n]);
                } else {
                    rest.push(order[n]);
                }
                n += 1;
            }
        }
    }
    firsts.into_iter().chain(rest).take(k).collect()
}

#[test]
#[ignore = "a measurement: run in release with --ignored --nocapture"]
fn both_engines_on_five_hundred_routes() {
    let (a_bal, mut now, mut seq) = (100_000_000_000_000_000u128, 1u64, 1u64);
    for ticks in [100usize, 1_000] {
        let (snap, order) = book(ticks);
        let (_, cycles) = frontier::build(ChainId(8453), WETH, &snap);
        eprintln!("=== {} pools, {} routes, {} slots, {ticks} initialized ticks a side", snap.len(), cycles.len(), 2 * cycles.len());

        // R39 prices REPRICE_BUDGET slots a pass at most, so a cold book takes
        // a few passes; unbounded in time here, to see what a slot costs.
        let e = threshold(&cycles, Duration::MAX);
        let (mut passes, t) = (0u64, Instant::now());
        loop {
            passes += 1;
            now += 50_000_000;
            e.tick(&snap, 1_000 + passes, 300_000, &px(), now);
            if e.stats().stale_waiting == 0 || passes > 200 {
                break;
            }
        }
        let cold = t.elapsed();
        let priced = e.stats().slots_priced;
        eprintln!("R39: cold book in {passes} passes, {cold:?}: {priced} slots, {:?} a slot on {WORKERS} threads", cold / priced.max(1) as u32);
        now += 50_000_000;
        let t = Instant::now();
        e.tick(&snap, 1_100, 300_000, &px(), now);
        eprintln!("R39: a pass with nothing stale {:?}", t.elapsed());
        for k in [1usize, 10, 30, 60] {
            seq += 1;
            now += 200_000_000;
            let moved = swapped(&snap, &spread(&order, k), seq);
            let before = e.stats().slots_priced;
            let t = Instant::now();
            e.tick(&moved, 1_101, 300_000, &px(), now);
            let took = t.elapsed();
            let st = e.stats();
            eprintln!("R39: {k:>2} pools swapped: {took:?}, {} slots repriced, {} left waiting", st.slots_priced - before, st.stale_waiting);
            // And back, until nothing waits: the next starts from the same book.
            loop {
                seq += 1;
                now += 200_000_000;
                e.tick(&swapped(&snap, &[], seq), 1_102, 300_000, &px(), now);
                if e.stats().stale_waiting == 0 {
                    break;
                }
            }
        }
        // The shadow's bounds, REPRICE_FOR and REPRICE_BUDGET, from cold.
        let e = threshold(&cycles, REPRICE_FOR);
        let (mut passes, t) = (0u64, Instant::now());
        loop {
            passes += 1;
            now += 50_000_000;
            e.tick(&snap, 1_000 + passes, 300_000, &px(), now);
            if e.stats().stale_waiting == 0 || passes > 200 {
                break;
            }
        }
        eprintln!("R39: cold start under REPRICE_FOR: {passes} passes, {:?}", t.elapsed());

        let e = sized(&cycles, Duration::MAX);
        let t = Instant::now();
        e.tick(&snap, 1_000, 300_000, &px(), now, a_bal, 1_500_000_000);
        let first = t.elapsed();
        let st = e.stats();
        eprintln!(
            "sized: first pass {first:?} (price {} µs, choose {} µs), {} slots priced, {:?} a slot on {WORKERS} threads",
            st.last_price_us,
            st.last_fill_us,
            st.slots_priced,
            first / st.slots_priced.max(1) as u32
        );
        now += 50_000_000;
        let t = Instant::now();
        e.tick(&snap, 1_001, 300_000, &px(), now, a_bal, 1_500_000_000);
        let st = e.stats();
        eprintln!("sized: a pass with nothing stale {:?} (choose {} µs)", t.elapsed(), st.last_fill_us);
        for k in [1usize, 10, 30, 60] {
            seq += 1;
            now += 200_000_000;
            let moved = swapped(&snap, &spread(&order, k), seq);
            let before = e.stats().slots_priced;
            let t = Instant::now();
            e.tick(&moved, 1_002, 300_000, &px(), now, a_bal, 1_500_000_000);
            let took = t.elapsed();
            let st = e.stats();
            eprintln!(
                "sized: {k:>2} pools swapped: {took:?} (price {} µs, choose {} µs), {} slots repriced",
                st.last_price_us,
                st.last_fill_us,
                st.slots_priced - before
            );
            seq += 1;
            now += 200_000_000;
            e.tick(&swapped(&snap, &[], seq), 1_003, 300_000, &px(), now, a_bal, 1_500_000_000);
        }
    }
}
