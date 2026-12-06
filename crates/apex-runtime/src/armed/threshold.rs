//! Where an armed backrun's trigger sits, and what it trades there (R26).
//!
//! A slot is a cycle and the pool whose move opens its gap. The move goes
//! against the cycle's own swap on that pool. Profit at the best size grows
//! with the move, so the smallest move that clears the margin is found by
//! doubling and then bisecting. Rungs sit a few steps past it (R36): additive,
//! because a threshold that is large only because the pools already sit
//! apart says nothing about how far triggers move (the smoke run's 62-tick
//! threshold put a multiplied rung 3 at 248).

use crate::econ::{GasEstimate, RouteCosts, SettledRoute};
use crate::live::book::{Move, PoolSnapshot};
use crate::live::frontier::Cycle;
use crate::live::gas::SettlementGas;
use crate::live::pricing::{CostedCycle, LiveCycle};
use alloy_primitives::Address;
use apex_math::finite_size::{best_size, SearchBudget, Surplus};
use ethers_core::types::U256;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The furthest a trigger is searched: 2,000 ticks (about 20% of price) or
/// 2,000 bps.
pub const MAX_STEP: u32 = 2_000;

/// Each rung's move past the threshold, in ticks or bps.
///
/// R36: where ordinary moves land. R26's `0, 5, 20, 50, 100, 200` waited for
/// spikes: over 10.6 hours on 38 pools (2026-10-12/13) only 89 transactions
/// moved a price 20 ticks or more, and the canary period saw 8 fires. The
/// bots that take trigger-block arbitrage (R35) fire on ordinary moves, so
/// the rungs start at the threshold and double: a move between two still pays
/// the lower one.
pub const RUNG_OFFSETS: [u32; 6] = [0, 1, 2, 4, 8, 16];

#[derive(Clone, Copy, Debug)]
pub struct Pricing {
    pub costs: RouteCosts,
    pub gas: SettlementGas,
    /// What the lenders hold: the most any size may borrow, and from whom
    /// (R21, R27).
    pub lenders: Option<crate::live::lenders::Lenders>,
    /// What the surplus over base costs must exceed (`armed.margin_wei`);
    /// after [`Pricing::for_cycle`], in the cycle's start token.
    pub margin_wei: U256,
    /// R37: the book's USDC units a wei ([`start_per_eth`]); a USDC cycle is
    /// not priced without it.
    pub start_per_eth: Option<(U256, U256)>,
    /// R37: set by [`Pricing::for_cycle`] for a USDC cycle: its costs are
    /// converted at this rate.
    pub rate: Option<(U256, U256)>,
    /// R37: Morpho's USDC, a USDC cycle's lender.
    pub usdc_lenders: Option<crate::live::lenders::Lenders>,
    /// R37: PoolManager's WETH and USDC, a v4 route's lender.
    pub pool_manager: Option<(U256, U256)>,
}

impl Pricing {
    /// This pricing, for one cycle (R37). A USDC cycle is costed in USDC at
    /// the book's rate, its margin converted, Morpho's USDC its lender; a
    /// route with a v4 hop borrows from PoolManager, as `LeanExecutor2`
    /// does, up to its holding (the v4 hop's base gas carries the loan). None
    /// for a USDC cycle when the book has no rate.
    ///
    /// P1-3: None for a cycle that starts in any other token. R39's
    /// executors and plan 3 take WETH and USDC alone, and a cycle priced here
    /// without a rate would be costed as WETH. `LeanExecutor4`'s lane prices
    /// another start token with [`Pricing::for_start`].
    pub fn for_cycle(&self, cycle: &Cycle) -> Option<Self> {
        let usdc = cycle.start == apex_exec::lean2::USDC;
        if !usdc && cycle.start != crate::live::frontier::WETH {
            return None;
        }
        let v4 = cycle.legs.iter().any(|l| l.venue == crate::live::inventory::Venue::UniswapV4);
        let rate = if usdc { Some(self.start_per_eth?) } else { None };
        let lenders = if v4 {
            self.pool_manager.map(|(weth, usdc_held)| crate::live::lenders::Lenders {
                balancer: U256::zero(),
                morpho: Some(if usdc { usdc_held } else { weth }),
            })
        } else if usdc {
            self.usdc_lenders
        } else {
            self.lenders
        };
        let margin_wei = rate.map_or(self.margin_wei, |r| to_start(self.margin_wei, r));
        Some(Self { rate, lenders, margin_wei, ..*self })
    }

    /// P1-3: this pricing, for a cycle on `LeanExecutor4` that starts in a
    /// token other than WETH and USDC, at `rate`, the book's start units a
    /// wei ([`start_rate`]): costed in the start token as R37 costs USDC, its
    /// margin converted. No lender: plan 4 borrows nothing (hop 0's pool pays
    /// first), so nothing caps a size but the lane's own cap.
    pub fn for_start(&self, rate: (U256, U256)) -> Self {
        Self { rate: Some(rate), lenders: None, margin_wei: to_start(self.margin_wei, rate), ..*self }
    }

    /// A cost or tip in wei, in the start token (rounded up).
    pub fn in_start(&self, wei: U256) -> U256 {
        self.rate.map_or(wei, |r| to_start(wei, r))
    }

    /// A surplus in the start token, in wei (rounded down): what a bid per
    /// gas is measured against.
    pub fn in_wei(&self, start: U256) -> U256 {
        self.rate.map_or(start, |r| to_wei(start, r))
    }
}

/// R37: USDC units a wei, as `(sqrtP², 2^192)` (or its inverse when USDC is
/// token0), from the WETH/USDC pool with the most liquidity the book holds.
/// None when it holds none.
pub fn start_per_eth(snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>) -> Option<(U256, U256)> {
    let usdc = apex_exec::lean2::USDC;
    let p = snapshot
        .values()
        .filter(|p| p.reserves.is_none() && p.spec.pair() == (crate::live::frontier::WETH.min(usdc), crate::live::frontier::WETH.max(usdc)))
        .max_by_key(|p| p.state.liquidity)?;
    // Exact: sqrtP² fits 256 bits for any price below 2^64 a unit, and a
    // rate that would not fit is no rate.
    let sq = U256::try_from(p.state.sqrt_price_x96.full_mul(p.state.sqrt_price_x96)).ok()?;
    let two_192 = U256::one() << 192;
    if p.spec.token0 == crate::live::frontier::WETH { Some((sq, two_192)) } else { Some((two_192, sq)) }
}

/// P1-3: start tokens' rates, their units a wei, by token.
pub type StartRates = BTreeMap<Address, (U256, U256)>;

/// P1-3: each of `tokens`' [`start_rate`] on `snapshot`, where it has one.
pub fn start_rates(snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>, tokens: &std::collections::BTreeSet<Address>) -> StartRates {
    let usdc = start_per_eth(snapshot);
    tokens.iter().filter_map(|t| Some((*t, rate_with(snapshot, *t, usdc)?))).collect()
}

/// P1-3: the rate of a start token other than WETH and USDC, its units a
/// wei, for a cycle on `LeanExecutor4`: the price now of the pool pairing it
/// with WETH or USDC that the inventory holds deepest (`depth_usd`, then
/// in-range liquidity); through USDC, at [`start_per_eth`]'s rate. The
/// floor's cost is converted at it, with [`crate::armed::plan::RATE_CUSHION_PERCENT`]
/// added, and the bid's value in wei taken from it. None for WETH and USDC,
/// which [`Pricing::for_cycle`] prices, and when the book holds no such pool
/// or no rate that fits.
pub fn start_rate(snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>, token: Address) -> Option<(U256, U256)> {
    rate_with(snapshot, token, start_per_eth(snapshot))
}

fn rate_with(snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>, token: Address, usdc: Option<(U256, U256)>) -> Option<(U256, U256)> {
    let (weth, usdc_token) = (crate::live::frontier::WETH, apex_exec::lean2::USDC);
    if token == weth || token == usdc_token {
        return None;
    }
    snapshot
        .values()
        .filter_map(|p| {
            let other = match (p.spec.token0 == token, p.spec.token1 == token) {
                (true, false) => p.spec.token1,
                (false, true) => p.spec.token0,
                _ => return None,
            };
            let per_other = units_per(p, token)?;
            let rate = if other == weth {
                per_other
            } else if other == usdc_token {
                compose(per_other, usdc?)?
            } else {
                return None;
            };
            Some((p, rate))
        })
        .max_by(|(a, _), (b, _)| a.spec.depth_usd.total_cmp(&b.spec.depth_usd).then(a.state.liquidity.cmp(&b.state.liquidity)))
        .map(|(_, rate)| rate)
}

/// P1-3: `token`'s units per one unit of the pool's other token, at the
/// pool's price now: `sqrtP² / 2^192` or its inverse on a concentrated pool,
/// the reserves' ratio on a volatile Aerodrome v2 one (the universe holds no
/// stable one). None for a pool with nothing in range, or empty.
fn units_per(p: &PoolSnapshot, token: Address) -> Option<(U256, U256)> {
    let ours_is_1 = p.spec.token1 == token;
    let (num, den) = match &p.reserves {
        Some(r) => {
            if ours_is_1 { (r.reserve1, r.reserve0) } else { (r.reserve0, r.reserve1) }
        }
        None => {
            if p.state.liquidity == 0 {
                return None;
            }
            let sq = U256::try_from(p.state.sqrt_price_x96.full_mul(p.state.sqrt_price_x96)).ok()?;
            let two_192 = U256::one() << 192;
            if ours_is_1 { (sq, two_192) } else { (two_192, sq) }
        }
    };
    (!num.is_zero() && !den.is_zero()).then_some((num, den))
}

/// P1-3: one rate times another, both scaled down until each fits 256 bits:
/// the ratio is kept to 2^-200 or better.
fn compose((a, b): (U256, U256), (c, d): (U256, U256)) -> Option<(U256, U256)> {
    let (mut n, mut m) = (a.full_mul(c), b.full_mul(d));
    let bits = n.bits().max(m.bits());
    if bits > 256 {
        n >>= bits - 256;
        m >>= bits - 256;
    }
    let (n, m) = (U256::try_from(n).ok()?, U256::try_from(m).ok()?);
    (!n.is_zero() && !m.is_zero()).then_some((n, m))
}

/// P1-3: a size cap in `start`'s units: WETH's (`wei`) and USDC's (`usdc`)
/// as configured (R37); another start token's the wei cap at `rate`, its
/// units a wei, rounded up. The engine caps a plan at it and the live worker
/// holds the plan to it at the arm's own rate, so the two agree. None for
/// another token without a rate.
pub fn cap_in(start: Address, wei: u128, usdc: u128, rate: Option<(U256, U256)>) -> Option<U256> {
    if start == crate::live::frontier::WETH {
        Some(U256::from(wei))
    } else if start == apex_exec::lean2::USDC {
        Some(U256::from(usdc))
    } else {
        rate.map(|r| to_start(U256::from(wei), r))
    }
}

/// A wei amount in the start token, rounded up: a cost.
pub fn to_start(wei: U256, (num, den): (U256, U256)) -> U256 {
    let v = wei.full_mul(num);
    let d = ethers_core::types::U512::from(den);
    U256::try_from((v + d - 1) / d).unwrap_or(U256::MAX)
}

/// A start-token amount in wei, rounded down: a surplus.
pub fn to_wei(start: U256, (num, den): (U256, U256)) -> U256 {
    if num.is_zero() {
        return U256::zero();
    }
    U256::try_from(start.full_mul(den) / ethers_core::types::U512::from(num)).unwrap_or(U256::MAX)
}

/// The best size at one state, and what it would settle for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Point {
    pub size: U256,
    /// Hop 1's output at `size`: hop 2's fixed input.
    pub mid: U256,
    pub output: U256,
    /// Base gas and the L1 fee at `size`.
    pub cost: U256,
    /// `output − size − cost`.
    pub surplus: U256,
    pub gas: GasEstimate,
}

#[derive(Clone, Debug)]
pub struct Rung {
    /// 1 to 6: the threshold, and [`RUNG_OFFSETS`] past it.
    pub index: u8,
    /// The move, in ticks or bps.
    pub step: u32,
    pub point: Point,
    /// The trigger pool at this rung's threshold.
    pub trigger: PoolSnapshot,
}

/// The trigger moves against the cycle's own swap on its pool: up when the
/// cycle sells token0 there.
pub fn trigger_up(cycle: &Cycle, leg: usize) -> bool {
    cycle.legs[leg].zero_for_one
}

/// `step` ticks (or bps) from `p`'s price, up or down.
pub fn move_of(p: &PoolSnapshot, up: bool, step: u32) -> Move {
    if p.reserves.is_some() {
        Move::Bps { up, bps: step }
    } else {
        let s = i32::try_from(step).unwrap_or(i32::MAX);
        Move::Tick(if up { p.state.tick.saturating_add(s) } else { p.state.tick.saturating_sub(s) })
    }
}

fn map_of(cycle: &Cycle, pools: [Arc<PoolSnapshot>; 2]) -> BTreeMap<Address, Arc<PoolSnapshot>> {
    cycle.legs.iter().map(|l| l.pool).zip(pools).collect()
}

/// The best size with the trigger leg's pool replaced by `trigger`, if its
/// surplus exceeds the margin.
pub fn best_at(cycle: &Cycle, pair: &[Arc<PoolSnapshot>; 2], leg: usize, trigger: PoolSnapshot, px: &Pricing) -> Option<Point> {
    let mut pools = pair.clone();
    pools[leg] = Arc::new(trigger);
    // R37: sized in the start token's own units (USDC's six decimals).
    let first = &pools[0];
    let decimals = if first.spec.token0 == cycle.start { first.decimals.0 } else { first.decimals.1 };
    let live = LiveCycle::new(cycle, &map_of(cycle, pools))?;
    let route = CostedCycle::new(live, px.costs, px.gas).lent(px.lenders).in_start(px.rate);
    let best = best_size(&route, SearchBudget::for_decimals(decimals)).ok()?;
    let Surplus::Gain(surplus) = best.net else { return None };
    if surplus <= px.margin_wei {
        return None;
    }
    let gas = route.gas_at(best.amount_in)?;
    let [mid, output] = route.cycle().hop_outputs(best.amount_in)?;
    let cost = px.in_start(U256::from(px.costs.with_gas(gas.expected)));
    Some(Point { size: best.amount_in, mid, output, cost, surplus, gas })
}

fn at(cycle: &Cycle, pair: &[Arc<PoolSnapshot>; 2], leg: usize, px: &Pricing, step: u32) -> Option<(Point, PoolSnapshot)> {
    let moved = pair[leg].triggered(move_of(&pair[leg], trigger_up(cycle, leg), step))?;
    Some((best_at(cycle, pair, leg, moved.clone(), px)?, moved))
}

/// The threshold and up to `count` rungs past it ([`RUNG_OFFSETS`]). Empty
/// when no move within [`MAX_STEP`] clears the margin.
pub fn rungs(cycle: &Cycle, pair: &[Arc<PoolSnapshot>; 2], leg: usize, px: &Pricing, count: u8) -> Vec<Rung> {
    let mut hi = 1u32;
    let mut found = None;
    while hi <= MAX_STEP {
        if let Some(x) = at(cycle, pair, leg, px, hi) {
            found = Some(x);
            break;
        }
        hi = hi.saturating_mul(2);
    }
    let Some((mut point, mut trigger)) = found else { return Vec::new() };
    let mut lo = hi / 2;
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        match at(cycle, pair, leg, px, mid) {
            Some((p, t)) => (hi, point, trigger) = (mid, p, t),
            None => lo = mid,
        }
    }
    let mut out = vec![Rung { index: 1, step: hi, point, trigger }];
    for index in 2..=count.min(RUNG_OFFSETS.len() as u8) {
        let step = hi.saturating_add(RUNG_OFFSETS[usize::from(index - 1)]);
        let Some((point, trigger)) = (step <= MAX_STEP).then(|| at(cycle, pair, leg, px, step)).flatten() else { break };
        out.push(Rung { index, step, point, trigger });
    }
    out
}

/// The other pool's band, and the plan that pays across it.
#[derive(Clone, Debug)]
pub struct Band {
    /// The other pool at its lower and upper edge, in price.
    pub edges: [PoolSnapshot; 2],
    /// The rung's size with the plan's `mid`, as expected with the trigger at
    /// its threshold and the other pool where it is now.
    pub point: Point,
}

fn with(pair: &[Arc<PoolSnapshot>; 2], leg: usize, trigger: &PoolSnapshot, other: &PoolSnapshot) -> [Arc<PoolSnapshot>; 2] {
    let mut pools = pair.clone();
    pools[leg] = Arc::new(trigger.clone());
    pools[1 - leg] = Arc::new(other.clone());
    pools
}

/// The other pool's band: the widest of 5, 2 and 1 steps (at most
/// `cap_steps`) at which the rung's fixed size, with the trigger at its
/// threshold, still clears the margin at both edges.
///
/// With the trigger on hop 2's pool, the band is on hop 1's, and hop 1
/// returns less at its adverse edge. The plan's `mid` (hop 2's fixed input)
/// is then the least hop 1 returns across the band, so hop 1 always covers
/// it while the band's predicates hold; otherwise every adverse edge would
/// revert. With the trigger on hop 1's pool, `mid` is the rung's.
pub fn band(cycle: &Cycle, pair: &[Arc<PoolSnapshot>; 2], leg: usize, rung: &Rung, px: &Pricing, cap_steps: u32) -> Option<Band> {
    let other = 1 - leg;
    let size = rung.point.size;
    for j in [5u32, 2, 1].into_iter().filter(|j| *j <= cap_steps) {
        let (Some(lo), Some(hi)) =
            (pair[other].moved(move_of(&pair[other], false, j)), pair[other].moved(move_of(&pair[other], true, j)))
        else {
            continue;
        };
        let mid = if other == 0 {
            let first = |edge: &PoolSnapshot| {
                LiveCycle::new(cycle, &map_of(cycle, with(pair, leg, &rung.trigger, edge)))?.hop_outputs(size).map(|[m, _]| m)
            };
            let (Some(a), Some(b)) = (first(&lo), first(&hi)) else { continue };
            a.min(b).min(rung.point.mid)
        } else {
            rung.point.mid
        };
        if [&lo, &hi].iter().all(|edge| fixed(cycle, pair, leg, &rung.trigger, edge, size, mid, px).is_some()) {
            let point = fixed(cycle, pair, leg, &rung.trigger, &pair[other], size, mid, px)?;
            return Some(Band { edges: [lo, hi], point });
        }
    }
    None
}

/// The rung's band when it must pay `tip_wei` on top of the margin (R36):
/// a fire anywhere inside it nets at least nothing after its own tip.
pub fn band_paying(
    cycle: &Cycle,
    pair: &[Arc<PoolSnapshot>; 2],
    leg: usize,
    rung: &Rung,
    px: &Pricing,
    cap_steps: u32,
    tip_wei: U256,
) -> Option<Band> {
    let paying = Pricing { margin_wei: px.margin_wei.saturating_add(tip_wei), ..*px };
    band(cycle, pair, leg, rung, &paying, cap_steps)
}

/// The plan at `size` and `mid` with the trigger and the other pool as given,
/// if it clears the margin: strictly, as `best_at` requires.
#[allow(clippy::too_many_arguments)]
pub fn fixed(
    cycle: &Cycle,
    pair: &[Arc<PoolSnapshot>; 2],
    leg: usize,
    trigger: &PoolSnapshot,
    other: &PoolSnapshot,
    size: U256,
    mid: U256,
    px: &Pricing,
) -> Option<Point> {
    let live = LiveCycle::new(cycle, &map_of(cycle, with(pair, leg, trigger, other)))?;
    let q = live.quote_fixed(size, mid)?;
    let gas = px.gas.estimate(&q.hops);
    let cost = px.in_start(U256::from(px.costs.with_gas(gas.expected)));
    let surplus = q.outputs[1].checked_sub(size)?.checked_sub(cost)?;
    (surplus > px.margin_wei).then_some(Point { size, mid, output: q.outputs[1], cost, surplus, gas })
}

// ------------------------------------------------- R40.1: sized arms

/// How far past the no-tip threshold tier 1's bid is priced: where ordinary
/// moves land (R36's rungs).
pub const TIER1_BID_STEPS: u32 = 4;
/// The bands the engine chooses among, in steps, up to `band_cap_bps`.
pub const BAND_WIDTHS: [u32; 3] = [5, 10, 20];
/// Past the threshold, where a slot's expected net is measured.
pub const NET_GRID: [u32; 6] = RUNG_OFFSETS;

/// A sized trade at one state: what it nets in wei after its gas at the base
/// fee plus its bid and the L1 and other costs, its gas, and its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetAt {
    pub net_wei: U256,
    pub gas: u64,
    pub size: U256,
}

/// The trade `LeanExecutor3` would make with the trigger `step` from where it
/// is and the other pool as `other`, bidding `bid_wei_per_gas` over the base
/// fee: the mirror's walk, quote and early exit. None when it would not trade,
/// or would net nothing. A two-leg cycle's: [`net_across`] for any.
#[allow(clippy::too_many_arguments)]
pub fn net_at(
    cycle: &Cycle,
    pair: &[Arc<PoolSnapshot>; 2],
    leg: usize,
    other: &PoolSnapshot,
    step: u32,
    px: &Pricing,
    terms: &super::plan::SizedTerms,
    bid_wei_per_gas: u128,
) -> Option<NetAt> {
    let mut at = pair.clone();
    at[1usize.checked_sub(leg)?] = Arc::new(other.clone());
    net_across(cycle, pair, leg, &at, step, px, terms, bid_wei_per_gas)
}

/// P1-2: [`net_at`] on a cycle of any length, every pool but the trigger as
/// `at` holds it (in leg order; the trigger's place is not read).
#[allow(clippy::too_many_arguments)]
pub fn net_across(
    cycle: &Cycle,
    pools: &[Arc<PoolSnapshot>],
    leg: usize,
    at: &[Arc<PoolSnapshot>],
    step: u32,
    px: &Pricing,
    terms: &super::plan::SizedTerms,
    bid_wei_per_gas: u128,
) -> Option<NetAt> {
    let here = pools.get(leg)?;
    let trigger = here.triggered(move_of(here, trigger_up(cycle, leg), step))?;
    let mut book: BTreeMap<Address, Arc<PoolSnapshot>> = cycle.legs.iter().map(|l| l.pool).zip(at.iter().cloned()).collect();
    book.insert(cycle.legs.get(leg)?.pool, Arc::new(trigger));
    let price = U256::from(px.costs.wei_per_gas.saturating_add(bid_wei_per_gas));
    let super::plan::SizedOutcome::Trade { gross, walked, size, .. } = super::plan::sized_trade(cycle, &book, terms, price, &px.gas)
    else {
        return None;
    };
    let gas = terms.trade_gas(&walked);
    let cost = U256::from(gas).saturating_mul(price).saturating_add(U256::from(px.costs.other_wei));
    let net_wei = px.in_wei(gross).checked_sub(cost).filter(|n| !n.is_zero())?;
    Some(NetAt { net_wei, gas, size })
}

/// The other pool at its adverse edge: `band` steps the way that closes the
/// gap, against the cycle's swap there. A two-leg cycle's: [`adverse_pools`]
/// for any.
pub fn adverse_edge(cycle: &Cycle, pair: &[Arc<PoolSnapshot>; 2], leg: usize, band: u32) -> Option<PoolSnapshot> {
    let other = 1usize.checked_sub(leg)?;
    pair[other].moved(move_of(&pair[other], !trigger_up(cycle, other), band))
}

/// P1-2: every pool but the trigger at its adverse edge, together, in leg
/// order (the trigger where it is): the worst the predicates let them be.
pub fn adverse_pools(cycle: &Cycle, pools: &[Arc<PoolSnapshot>], leg: usize, band: u32) -> Option<Vec<Arc<PoolSnapshot>>> {
    pools
        .iter()
        .enumerate()
        .map(|(i, p)| if i == leg { Some(Arc::clone(p)) } else { p.moved(move_of(p, !trigger_up(cycle, i), band)).map(Arc::new) })
        .collect()
}

/// P1-2: each pool but the trigger at its band's lower and upper edge, in
/// price, in leg order.
pub fn band_edges(pools: &[Arc<PoolSnapshot>], leg: usize, band: u32) -> Option<Vec<[PoolSnapshot; 2]>> {
    pools
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != leg)
        .map(|(_, p)| Some([p.moved(move_of(p, false, band))?, p.moved(move_of(p, true, band))?]))
        .collect()
}

/// The smallest step from `from` at which `pays` holds, `pays` growing with
/// the step: doubling, then bisecting. None when nothing up to [`MAX_STEP`]
/// does.
fn smallest(from: u32, pays: impl Fn(u32) -> bool) -> Option<u32> {
    let from = from.max(1);
    let mut hi = from;
    while !pays(hi) {
        if hi >= MAX_STEP {
            return None;
        }
        hi = hi.saturating_mul(2).min(MAX_STEP);
    }
    // Nothing pays below `from`, nor at half of `hi`: it doubled from a step
    // that did not, or was clamped above one.
    let mut lo = (from - 1).max(hi / 2);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if pays(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Some(hi)
}

/// One sized arm a slot can hold: its tier, its threshold and band, its bid,
/// and its net across [`NET_GRID`] past the threshold, in wei.
#[derive(Clone, Debug)]
pub struct SizedArmPoint {
    pub tier: u8,
    pub step: u32,
    /// The trigger pool at the threshold.
    pub trigger: PoolSnapshot,
    /// Each other pool at its band's lower and upper edge, in price, in leg
    /// order: one for a two-leg cycle.
    pub edges: Vec<[PoolSnapshot; 2]>,
    pub bid: crate::armed::bid::ArmBid,
    pub gas: u64,
    pub grid: [(u32, f64); 6],
}

/// Tier 1 and, when it can pay, tier 2, for the slot (`cycle`, trigger
/// `leg`) with the other pool's band `band` steps wide. Empty when no move up
/// to [`MAX_STEP`] pays.
///
/// Tier 1 sits at the smallest move that pays its own bid with the other pool
/// at its adverse edge, so whenever its predicates hold, the trade pays. Its
/// bid is priced [`TIER1_BID_STEPS`] past the no-tip threshold, since a
/// threshold's own surplus is near zero. Tier 2 sits where the net reaches
/// `tier2_multiple` times that reference, and exists only when its bid is at
/// least twice tier 1's.
#[allow(clippy::too_many_arguments)]
pub fn sized_points(
    cycle: &Cycle,
    pools: &[Arc<PoolSnapshot>],
    leg: usize,
    px: &Pricing,
    terms: &super::plan::SizedTerms,
    band: u32,
    tier2_multiple: u32,
    inputs: &crate::armed::engine::BidInputs,
    cap_wei_per_gas: u128,
) -> Vec<SizedArmPoint> {
    // P1-2: every other pool at its adverse edge at once, and each one's band.
    let (Some(adverse), Some(edges)) = (adverse_pools(cycle, pools, leg, band), band_edges(pools, leg, band)) else {
        return Vec::new();
    };
    let at = |o: &[Arc<PoolSnapshot>], step: u32, bid: u128| net_across(cycle, pools, leg, o, step, px, terms, bid);
    let Some(bare) = smallest(1, |s| at(&adverse, s, 0).is_some()) else { return Vec::new() };
    let Some(reference) = at(pools, bare + TIER1_BID_STEPS, 0) else { return Vec::new() };
    let bid_for = |n: &NetAt| {
        // R41.2: against the winners of gaps the point's size.
        let winners = inputs.winners_at(n.net_wei);
        let bid = crate::armed::bid::arm_bid(winners, inputs.sample, inputs.model, n.net_wei, n.gas, cap_wei_per_gas);
        // P0-3: never under the validity pool's floor; the threshold below
        // then moves out to where the lifted bid still pays.
        crate::armed::bid::lift_to_floor(bid, winners, inputs.floor_wei_per_gas, cap_wei_per_gas)
    };
    let point = |tier: u8, step: u32, bid: crate::armed::bid::ArmBid| arm_point(cycle, pools, leg, px, terms, &edges, tier, step, bid, reference.gas);
    let Some(one_bid) = bid_for(&reference) else { return Vec::new() };
    let Some(one) = smallest(bare, |s| at(&adverse, s, one_bid.sent.per_gas).is_some()) else { return Vec::new() };
    let Some(first) = point(1, one, one_bid) else { return Vec::new() };
    let mut out = vec![first];
    let target = reference.net_wei.saturating_mul(U256::from(tier2_multiple));
    let big = smallest(one, |s| at(pools, s, one_bid.sent.per_gas).is_some_and(|n| n.net_wei >= target));
    if let Some(two_step) = big {
        if let Some(two_bid) = at(pools, two_step, 0).and_then(|surplus| bid_for(&surplus)) {
            let doubled = two_bid.sent.per_gas >= one_bid.sent.per_gas.saturating_mul(2) && two_bid.sent.per_gas > one_bid.sent.per_gas;
            let pays = at(&adverse, two_step, two_bid.sent.per_gas).is_some();
            if doubled && pays {
                out.extend(point(2, two_step, two_bid));
            }
        }
    }
    out
}

/// A point at `step`: the trigger there, the band's edges, and the net across
/// [`NET_GRID`] past it at the point's own bid. `gas` stands in when the
/// threshold itself does not trade where the other pool is.
#[allow(clippy::too_many_arguments)]
fn arm_point(
    cycle: &Cycle,
    pools: &[Arc<PoolSnapshot>],
    leg: usize,
    px: &Pricing,
    terms: &super::plan::SizedTerms,
    edges: &[[PoolSnapshot; 2]],
    tier: u8,
    step: u32,
    bid: crate::armed::bid::ArmBid,
    gas: u64,
) -> Option<SizedArmPoint> {
    let at = |s: u32| net_across(cycle, pools, leg, pools, s, px, terms, bid.sent.per_gas);
    let here = pools.get(leg)?;
    let trigger = here.triggered(move_of(here, trigger_up(cycle, leg), step))?;
    let mut grid = [(0u32, 0f64); 6];
    // The grid's first point is the threshold itself: its trade is priced once.
    let mut at_step = None;
    for (g, off) in grid.iter_mut().zip(NET_GRID) {
        let s = step.saturating_add(off).min(MAX_STEP);
        let n = at(s);
        if s == step {
            at_step = n;
        }
        *g = (s, n.map_or(0.0, |n| n.net_wei.as_u128() as f64));
    }
    let gas = at_step.map_or(gas, |n| n.gas);
    Some(SizedArmPoint { tier, step, trigger, edges: edges.to_vec(), bid, gas, grid })
}

/// R43: the first spike tier's number: 1 and 2 are [`sized_points`]'.
pub const SPIKE_TIER_BASE: u8 = 3;

/// R43: a tier for large moves. Ordinary tiers sit where a trade first pays;
/// a spike tier sits where it pays at least `least_net_wei`, and tips a set
/// share of it. The trades it waits for are a few a day, too few on any one
/// route for a measured bid: over 2026-11-03..09, 41 trades of $100 or more
/// held 56% of our shape's value, and their winners tipped a median 8%.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpikeTier {
    /// What the move must open before any tip, in wei.
    pub least_net_wei: u128,
    /// The share the arm tips, in basis points, of the net a fire is
    /// expected to open (R57.1; before it, of the least net): a floor under
    /// the model's bid.
    pub bid_share_bps: u32,
    /// The tier's own priority cap, wei per gas.
    pub cap_wei_per_gas: u128,
    /// The senders held for it, funded for its cap.
    pub senders: usize,
    /// The most its plan may size to, in WETH's and USDC's units.
    pub max_size_wei: u128,
    pub max_size_usdc: u128,
    /// R57.3: the most boundaries its plan may walk.
    pub max_steps: u8,
}

impl SpikeTier {
    /// P1-3: its size cap in `start`'s units ([`cap_in`]); zero for another
    /// start token without a rate, which prices nothing.
    pub fn max_size(&self, start: Address, rate: Option<(U256, U256)>) -> U256 {
        cap_in(start, self.max_size_wei, self.max_size_usdc, rate).unwrap_or_default()
    }
}

/// R57.1: where a fire's expected net is read, as multiples of the
/// threshold's move: the threshold, half again, twice, four and eight times.
pub const FIRE_GRID: [(u32, u32); 5] = [(1, 1), (3, 2), (2, 1), (4, 1), (8, 1)];

/// R57.1: what a fire at `reach` is expected to net, before any tip and with
/// the other pool where it is. Each step of [`FIRE_GRID`] counts at its own
/// net (`net`), by the chance the move ends between it and the next once it
/// reached `reach`; `chance(step)` is the share of windows that moved at least
/// `step`, and the last step holds the tail. A step no net is read at ends the
/// grid. `at_reach` when the record says nothing: no chance at `reach`, or
/// none falling past it (a pool never observed answers one share at every
/// move).
pub fn fire_net(reach: u32, at_reach: U256, chance: &dyn Fn(u32) -> f64, net: impl Fn(u32) -> Option<U256>) -> U256 {
    let mut points = vec![(chance(reach), at_reach.as_u128() as f64)];
    let mut last = reach;
    for (num, den) in &FIRE_GRID[1..] {
        let s = (reach.saturating_mul(*num) / den).min(MAX_STEP);
        if s <= last {
            continue;
        }
        let Some(n) = net(s) else { break };
        points.push((chance(s), n.as_u128() as f64));
        last = s;
    }
    let (p0, p_last) = (points[0].0, points[points.len() - 1].0);
    if p0 > 0.0 && p_last < p0 {
        let sum: f64 = points.iter().enumerate().map(|(i, (p, n))| (p - points.get(i + 1).map_or(0.0, |x| x.0)) * n).sum();
        U256::from((sum / p0) as u128)
    } else {
        at_reach
    }
}

/// R43: `spec`'s point for the slot (`cycle`, trigger `leg`), numbered
/// `tier`, no earlier than `from`. `terms` are the tier's own: its size cap
/// and lender.
///
/// It sits at the smallest move whose net, with the other pool where it is
/// and nothing tipped, reaches the tier's least; its bid is the larger of the
/// model's and the tier's share of the net a fire there is expected to open
/// (R57.1, [`fire_net`], `chance` being the trigger's move record) over the
/// gas the trade uses at the threshold, under the tier's cap; and, as tier
/// 1's, the threshold then moves out to where the bid is still paid with the
/// other pool at the band's adverse edge. None when no move up to
/// [`MAX_STEP`] reaches the least net.
#[allow(clippy::too_many_arguments)]
pub fn spike_point(
    cycle: &Cycle,
    pools: &[Arc<PoolSnapshot>],
    leg: usize,
    px: &Pricing,
    terms: &super::plan::SizedTerms,
    band: u32,
    tier: u8,
    spec: &SpikeTier,
    from: u32,
    inputs: &crate::armed::engine::BidInputs,
    chance: &dyn Fn(u32) -> f64,
) -> Option<SizedArmPoint> {
    use crate::armed::bid::{arm_bid, share_below, ArmBid, Bid, BidChoice};
    let adverse = adverse_pools(cycle, pools, leg, band)?;
    let edges = band_edges(pools, leg, band)?;
    let at = |o: &[Arc<PoolSnapshot>], step: u32, bid: u128| net_across(cycle, pools, leg, o, step, px, terms, bid);
    let least = U256::from(spec.least_net_wei);
    let reach = smallest(from, |s| at(pools, s, 0).is_some_and(|n| n.net_wei >= least))?;
    let surplus = at(pools, reach, 0)?;
    let winners = inputs.winners_at(surplus.net_wei);
    let model = arm_bid(winners, inputs.sample, inputs.model, surplus.net_wei, surplus.gas, spec.cap_wei_per_gas);
    // R57.1: the share is of what a fire is expected to net, not of the least.
    let fire = fire_net(reach, surplus.net_wei, chance, |s| at(pools, s, 0).map(|n| n.net_wei));
    let share = fire.saturating_mul(U256::from(spec.bid_share_bps)) / U256::from(10_000u32) / U256::from(surplus.gas.max(1));
    let share = if share > U256::from(spec.cap_wei_per_gas) { spec.cap_wei_per_gas } else { share.as_u128() };
    let bid = if share > model.sent.per_gas {
        ArmBid { sent: Bid { per_gas: share, p_win: share_below(winners, share) }, alt: Some(model.sent), choice: BidChoice::TierShare }
    } else {
        model
    };
    // P0-3: never under the validity pool's floor; the threshold then moves
    // out to where the lifted bid still pays at the adverse edge.
    let bid = crate::armed::bid::lift_to_floor(bid, winners, inputs.floor_wei_per_gas, spec.cap_wei_per_gas)?;
    let step = smallest(reach, |s| at(&adverse, s, bid.sent.per_gas).is_some())?;
    arm_point(cycle, pools, leg, px, terms, &edges, tier, step, bid, surplus.gas)
}

/// Σ over the grid of P(the move ends in that bucket) × the net there:
/// `p_at_least(step)` is the chance the move reaches at least `step`.
pub fn expected_net(grid: &[(u32, f64)], p_at_least: impl Fn(u32) -> f64) -> f64 {
    let p: Vec<f64> = grid.iter().map(|(s, _)| p_at_least(*s)).collect();
    grid.iter()
        .enumerate()
        .map(|(i, (_, net))| {
            let next = p.get(i + 1).copied().unwrap_or(0.0);
            (p[i] - next).max(0.0) * net
        })
        .sum()
}
