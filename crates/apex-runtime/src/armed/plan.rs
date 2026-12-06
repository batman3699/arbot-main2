//! An armed backrun's executor call (R26, R29). Floors only stop a trade that
//! cannot repay its loan: once included, the fee is spent either way.

use super::lines::Plan4;
use crate::live::book::PoolSnapshot;
use crate::live::calls::{lean2_hop, lean3_hop, lean4_hop, lean_hop};
use crate::live::gas::{SettlementGas, SEARCH4, SIZED};
use crate::live::frontier::Cycle;
use crate::live::lenders::LenderChoice;
use crate::live::pricing::LiveCycle;
use alloy_primitives::{Address, U256};
use apex_exec::call::ExecutorCall;
use apex_exec::lean::{lean_commitment, LeanHop, LeanPlan, SignedLeanPlan};
use apex_exec::lean2::{lean2_commitment, Lean2Hop, Lean2Lender, Lean2Plan, SignedLean2Plan, StartToken};
use apex_exec::lean3::{lean3_commitment, Lean3Plan, SignedLean3Plan};
use apex_exec::lean4::{lean4_commitment, Lean4Plan, SignedLean4Plan};
use apex_math::walk::search::{quote_route, search_work};
use apex_math::walk::{quote, walk, to_start, WalkLeg, WalkPrice, Walked};
use apex_types::compat::u256_to_alloy;
use ethers_core::types::U256 as EthersU256;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The cycle at `size`. Hop 0 must return `mid`, its output at the threshold:
/// less, and the cycle was not the one armed. Hop 1 sells all hop 0 returns,
/// and must return the loan plus one, and the plan a profit of at least one.
/// An Aerodrome v2 hop is asked for its armed quote instead (`mid`, or the
/// cycle's `output`): its pool pays exactly that.
#[allow(clippy::too_many_arguments)]
pub fn armed_call(
    cycle: &Cycle,
    size: EthersU256,
    mid: EthersU256,
    output: EthersU256,
    executor: Address,
    chain_id: u64,
    deadline: u64,
    lender: &LenderChoice,
) -> Result<ExecutorCall, String> {
    let hops = armed_hops(cycle, size, mid, output)?;
    let size = u256_to_alloy(size);
    let plan = LeanPlan {
        lender: lender.lender,
        amount: u128::try_from(size).map_err(|_| format!("the size {size} does not fit 128 bits"))?,
        deadline,
        min_profit: 1,
        hops: hops.to_vec(),
    };
    let declared = lean_commitment(&plan, chain_id, executor).map_err(|e| e.to_string())?;
    let checked = SignedLeanPlan::check(plan, declared, chain_id, executor).map_err(|e| e.to_string())?;
    Ok(ExecutorCall::from_lean(checked))
}

/// The armed call for `LeanExecutor2` (R37): `armed_call`'s floors, in the
/// cycle's start token. A route with a v4 hop borrows from PoolManager
/// whatever `lender` says: its swap runs only inside PoolManager's unlock.
#[allow(clippy::too_many_arguments)]
pub fn armed_call2(
    cycle: &Cycle,
    size: EthersU256,
    mid: EthersU256,
    output: EthersU256,
    executor: Address,
    chain_id: u64,
    deadline: u64,
    lender: Lean2Lender,
) -> Result<ExecutorCall, String> {
    let start = match cycle.start {
        s if s == crate::live::frontier::WETH => StartToken::Weth,
        s if s == apex_exec::lean2::USDC => StartToken::Usdc,
        s => return Err(format!("{s:#x} is not a start token LeanExecutor2 takes")),
    };
    let v4 = cycle.legs.iter().any(|l| l.venue == crate::live::inventory::Venue::UniswapV4);
    let hops = armed_hops2(cycle, size, mid, output)?;
    let size = u256_to_alloy(size);
    let plan = Lean2Plan {
        lender: if v4 { Lean2Lender::PoolManager } else { lender },
        start,
        amount: u128::try_from(size).map_err(|_| format!("the size {size} does not fit 128 bits"))?,
        deadline,
        min_profit: 1,
        hops: hops.to_vec(),
    };
    let declared = lean2_commitment(&plan, chain_id, executor).map_err(|e| e.to_string())?;
    let checked = SignedLean2Plan::check(plan, declared, chain_id, executor).map_err(|e| e.to_string())?;
    Ok(ExecutorCall::from_lean2(checked))
}

/// R40.1: what a sized plan carries beside its hops, and what predicting the
/// executor's choice needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizedTerms {
    /// The most the executor may size to: the size cap, or the lender's
    /// holding when that is less.
    pub cap: EthersU256,
    /// The book's USDC units a wei (`start_per_eth`); None for WETH.
    pub rate: Option<(EthersU256, EthersU256)>,
    pub overhead: u32,
    pub swap_gas: u32,
    pub l1_bound: u64,
    pub min_net: u64,
    pub max_steps: u8,
    /// The executor's reads and walk, as the gas model expects them: for
    /// predicting its early exit, and not in the plan.
    pub read_gas: u64,
    /// P0-1: a plan for `LeanExecutor4`, with what it carries beyond plan
    /// 3's terms; `None` for `LeanExecutor3`.
    pub plan4: Option<Plan4>,
}

/// The cushion on the USDC rate the plan carries: 5%, for the window it waits.
pub const RATE_CUSHION_PERCENT: u64 = 5;

impl SizedTerms {
    /// R57: the gas limit a sized arm on `cycle` carries: the plan's reads,
    /// swaps and overhead, then each of its `max_steps` at the dearer of the
    /// two pools' upward crossings (every venue's dearer way), plus the walk's
    /// own step (its model's: [`SIZED`]`.step`, or plan 4's), and a quarter
    /// more for refunds. The executor sizes at execution and may take every
    /// step, so the limit covers them all. Before R57 every sized arm carried
    /// 1,000,000: eight steps on a Slipstream pair need about 1.33M, on a
    /// hooked pool about 1.56M. A plan 4 hooked hop is limited as its block's
    /// first swap: `hookSaving` comes off only the floor, at execution.
    pub fn gas_limit(&self, cycle: &Cycle, gas: &SettlementGas) -> u64 {
        if cycle.legs.len() != 2 {
            return self.search_limit(cycle, gas);
        }
        let walk = self.plan4.map_or(SIZED.step, |p| p.step_gas);
        let step = gas.crossing_up.of(cycle.legs[0].venue).max(gas.crossing_up.of(cycle.legs[1].venue)).saturating_add(walk);
        let most = self
            .read_gas
            .saturating_add(u64::from(self.swap_gas))
            .saturating_add(u64::from(self.overhead))
            .saturating_add(u64::from(self.max_steps).saturating_mul(step));
        most.saturating_mul(5).div_ceil(4)
    }

    /// P1-2: a route of three or four hops' limit: [`SEARCH4`]'s ceiling at its
    /// steps in place of the walk's, each crossing but the first's budget at
    /// the dearest of its pools' upward crossings, and a quarter more.
    fn search_limit(&self, cycle: &Cycle, gas: &SettlementGas) -> u64 {
        let crossing = cycle.legs.iter().map(|l| gas.crossing_up.of(l.venue)).max().unwrap_or(0);
        let legs = u32::try_from(cycle.legs.len()).unwrap_or(u32::MAX);
        let most = self
            .read_gas
            .saturating_add(u64::from(self.swap_gas))
            .saturating_add(u64::from(self.overhead))
            .saturating_add(u64::from(self.max_steps.saturating_sub(1)).saturating_mul(crossing))
            .saturating_add(SEARCH4.ceiling(legs, u32::from(self.max_steps)));
        most.saturating_mul(5).div_ceil(4)
    }

    /// P0-2: the gas the walk's boundaries add to a trade: the crossings it
    /// takes, and, for a plan 4 arm, its model's step for each boundary past
    /// the first ([`crate::live::gas::SIZED4`]). Plan 3's model has no such
    /// term: its swap gas was fitted with the steps folded in.
    pub fn walk_gas(&self, walked: &Walked) -> u64 {
        // P1-2: three or four hops are sized by a search, whose evaluations
        // are the walk.
        if walked.work.evals > 0 {
            return walked.cross_gas.saturating_add(SEARCH4.of(&walked.work));
        }
        let steps = self.plan4.map_or(0, |p| u64::from(walked.steps.saturating_sub(1)).saturating_mul(p.step_gas));
        walked.cross_gas.saturating_add(steps)
    }

    /// The gas a trade of `walked` uses, as the model has it: the reads, the
    /// swaps, the overhead and the walk, less `hook_saving` for each hooked
    /// hop a plan 4 arm expects cached (P0-7), as the executor's floor takes
    /// it off at execution.
    pub fn trade_gas(&self, walked: &Walked) -> u64 {
        let saving = self.plan4.map_or(0, |p| u64::from(p.cached).saturating_mul(u64::from(p.hook_saving)));
        self.read_gas
            .saturating_add(u64::from(self.swap_gas))
            .saturating_add(u64::from(self.overhead))
            .saturating_add(self.walk_gas(walked))
            .saturating_sub(saving)
    }

    /// The plan's rate: start units per 1e18 wei, the book's plus
    /// [`RATE_CUSHION_PERCENT`], rounded up. None for WETH, which the plan
    /// carries as 0.
    pub fn plan_rate(&self) -> Option<EthersU256> {
        let (num, den) = self.rate?;
        let scaled = ethers_core::types::U512::from(num) * ethers_core::types::U512::from(10u64).pow(18.into())
            * ethers_core::types::U512::from(100 + RATE_CUSHION_PERCENT);
        let d = ethers_core::types::U512::from(den) * ethers_core::types::U512::from(100u64);
        EthersU256::try_from((scaled + d - 1) / d).ok()
    }
}

/// R40.1: what `LeanExecutor3` would do on `book`, as the mirror computes it.
// Returned by value from the pricing pass, many times a tick: a box would add
// an allocation to each for a variant that lives a moment.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizedOutcome {
    /// It trades `size` for `gross` over the loan, in the start token; `mid`
    /// is hop 0's output. What a walk with no cap, and one of 64 steps, would
    /// add to the gross is what each limit left.
    Trade { size: EthersU256, mid: EthersU256, gross: EthersU256, walked: Walked, beyond_cap: EthersU256, beyond_steps: EthersU256 },
    /// Its `NoTrade` reason: 0 no gap, 1 below the floor, 2 unsupported.
    NoTrade(u8),
}

fn walk_leg<'a>(leg: &crate::live::frontier::Leg, p: &'a PoolSnapshot, gas: &SettlementGas) -> WalkLeg<'a> {
    match &p.reserves {
        Some(r) => {
            let (reserve_in, reserve_out) = if leg.zero_for_one { (r.reserve0, r.reserve1) } else { (r.reserve1, r.reserve0) };
            WalkLeg::Reserves { reserve_in, reserve_out, fee_ppm: p.state.fee_ppm }
        }
        None => WalkLeg::Cl { state: &p.state, ladder: &p.ladder, zero_for_one: leg.zero_for_one, cross_gas: cross_gas(leg, gas) },
    }
}

/// One tick crossed on `leg`: the gas model's mean in its direction.
pub fn cross_gas(leg: &crate::live::frontier::Leg, gas: &SettlementGas) -> u64 {
    if leg.zero_for_one { gas.crossing_down.of(leg.venue) } else { gas.crossing_up.of(leg.venue) }
}

/// The executor's choice at `book` and `wei_per_gas`: the walk, its exact
/// quote, and its early exit predicted with `terms.read_gas`, with what the cap
/// and the step limit left: the evaluator's.
pub fn sized_outcome(
    cycle: &Cycle,
    book: &BTreeMap<Address, Arc<PoolSnapshot>>,
    terms: &SizedTerms,
    wei_per_gas: EthersU256,
    gas: &SettlementGas,
) -> SizedOutcome {
    outcome(cycle, book, terms, wei_per_gas, gas, true)
}

/// The same, without the two walks that measure what the limits left: the
/// engine's, which prices a slot with dozens of these.
pub fn sized_trade(
    cycle: &Cycle,
    book: &BTreeMap<Address, Arc<PoolSnapshot>>,
    terms: &SizedTerms,
    wei_per_gas: EthersU256,
    gas: &SettlementGas,
) -> SizedOutcome {
    outcome(cycle, book, terms, wei_per_gas, gas, false)
}

fn outcome(
    cycle: &Cycle,
    book: &BTreeMap<Address, Arc<PoolSnapshot>>,
    terms: &SizedTerms,
    wei_per_gas: EthersU256,
    gas: &SettlementGas,
    limits: bool,
) -> SizedOutcome {
    if cycle.legs.len() != 2 {
        return outcome_n(cycle, book, terms, wei_per_gas, gas, limits);
    }
    // R51: a v4 pool with a protocol fee on is walked at its composed fee, the
    // book's (R50), which the executor composes the same way at execution
    // (`LeanPools3.load`). R43's deployed LeanExecutor3 refused such a pool.
    let (Some(a), Some(b)) = (book.get(&cycle.legs[0].pool), book.get(&cycle.legs[1].pool)) else { return SizedOutcome::NoTrade(2) };
    let legs = [walk_leg(&cycle.legs[0], a, gas), walk_leg(&cycle.legs[1], b, gas)];
    let price = WalkPrice { wei_per_gas, rate: terms.plan_rate() };
    let gross_at = |cap: EthersU256, steps: u32| -> Option<(Walked, EthersU256, EthersU256)> {
        let w = walk(legs, cap, price, steps)?;
        let [mid, out] = quote(legs, w.size)?;
        Some((w, mid, out.saturating_sub(w.size)))
    };
    let Some((walked, mid, gross)) = gross_at(terms.cap, u32::from(terms.max_steps)) else { return SizedOutcome::NoTrade(0) };
    if walked.size.is_zero() {
        return SizedOutcome::NoTrade(0);
    }
    // P0-2: a plan 4 floor counts its walk's steps as they are spent: the
    // reads before it, the swaps after.
    let ahead = terms.trade_gas(&walked);
    let cost = EthersU256::from(ahead).saturating_mul(wei_per_gas).saturating_add(EthersU256::from(terms.l1_bound));
    let floor = to_start(cost, price.rate).unwrap_or(EthersU256::MAX).saturating_add(EthersU256::from(terms.min_net));
    if gross < floor {
        return SizedOutcome::NoTrade(1);
    }
    let more = |cap, steps| {
        if !limits {
            return EthersU256::zero();
        }
        gross_at(cap, steps).map_or(EthersU256::zero(), |(_, _, g)| g.saturating_sub(gross))
    };
    SizedOutcome::Trade {
        size: walked.size,
        mid,
        gross,
        walked,
        beyond_cap: more(EthersU256::MAX, u32::from(terms.max_steps)),
        beyond_steps: more(terms.cap, 64),
    }
}

/// P1-2: `LeanExecutor4` on three or four hops: `LeanSizerN`'s search as
/// [`apex_math::walk::search`] mirrors it, its gas the search's
/// ([`SizedTerms::walk_gas`]), and the floor checked as on two. Only plan 4
/// trades them: under plan 3, or on more than four hops, `NoTrade(2)`.
fn outcome_n(
    cycle: &Cycle,
    book: &BTreeMap<Address, Arc<PoolSnapshot>>,
    terms: &SizedTerms,
    wei_per_gas: EthersU256,
    gas: &SettlementGas,
    limits: bool,
) -> SizedOutcome {
    if terms.plan4.is_none() || !(3..=apex_exec::lean4::MAX_HOPS).contains(&cycle.legs.len()) {
        return SizedOutcome::NoTrade(2);
    }
    let Some(legs) = cycle.legs.iter().map(|l| book.get(&l.pool).map(|p| walk_leg(l, p, gas))).collect::<Option<Vec<_>>>() else {
        return SizedOutcome::NoTrade(2);
    };
    let price = WalkPrice { wei_per_gas, rate: terms.plan_rate() };
    let gross_at = |cap: EthersU256, steps: u32| -> Option<(Walked, EthersU256, EthersU256)> {
        let (s, work) = search_work(&legs, cap, price, steps)?;
        let walked = Walked {
            size: s.size,
            steps: s.steps,
            capped: s.capped,
            truncated: s.truncated,
            ladder_end: s.ladder_end,
            cross_gas: s.cross_gas,
            work,
        };
        if s.size.is_zero() {
            return Some((walked, EthersU256::zero(), EthersU256::zero()));
        }
        // Each pool's own swap at the size: what the route returns.
        let outs = quote_route(&legs, s.size)?;
        let (mid, out) = (*outs.first()?, *outs.last()?);
        Some((walked, mid, out.saturating_sub(s.size)))
    };
    let Some((walked, mid, gross)) = gross_at(terms.cap, u32::from(terms.max_steps)) else { return SizedOutcome::NoTrade(0) };
    if walked.size.is_zero() {
        return SizedOutcome::NoTrade(0);
    }
    let ahead = terms.trade_gas(&walked);
    let cost = EthersU256::from(ahead).saturating_mul(wei_per_gas).saturating_add(EthersU256::from(terms.l1_bound));
    let floor = to_start(cost, price.rate).unwrap_or(EthersU256::MAX).saturating_add(EthersU256::from(terms.min_net));
    if gross < floor {
        return SizedOutcome::NoTrade(1);
    }
    let more = |cap, steps| {
        if !limits {
            return EthersU256::zero();
        }
        gross_at(cap, steps).map_or(EthersU256::zero(), |(_, _, g)| g.saturating_sub(gross))
    };
    SizedOutcome::Trade {
        size: walked.size,
        mid,
        gross,
        walked,
        beyond_cap: more(EthersU256::MAX, u32::from(terms.max_steps)),
        beyond_steps: more(terms.cap, u32::from(apex_exec::lean3::MAX_STEPS_LIMIT)),
    }
}

/// P1-2: what each hop of `cycle` is given at `size` on `book`: the size, then
/// each hop's output in turn. `None` when a pool is not in the book or refuses.
pub fn hop_inputs(cycle: &Cycle, book: &BTreeMap<Address, Arc<PoolSnapshot>>, size: EthersU256, gas: &SettlementGas) -> Option<Vec<EthersU256>> {
    let legs = cycle.legs.iter().map(|l| book.get(&l.pool).map(|p| walk_leg(l, p, gas))).collect::<Option<Vec<_>>>()?;
    let outs = quote_route(&legs, size)?;
    Some(std::iter::once(size).chain(outs).take(cycle.legs.len()).collect())
}

/// R40.1: the call for `LeanExecutor3`: no size, no hop minimums. A route with
/// a v4 hop borrows from PoolManager whatever `lender` says, as R37's does.
/// P0-1: with `terms.plan4`, the call for `LeanExecutor4` at `executor`
/// instead ([`sized_call4`]), and `lender` is not used.
#[allow(clippy::too_many_arguments)]
pub fn sized_call(
    cycle: &Cycle,
    book: &BTreeMap<Address, Arc<PoolSnapshot>>,
    terms: &SizedTerms,
    executor: Address,
    chain_id: u64,
    deadline: u64,
    lender: Lean2Lender,
    gas: &SettlementGas,
) -> Result<ExecutorCall, String> {
    if let Some(p4) = terms.plan4 {
        return sized_call4(cycle, book, terms, p4, executor, chain_id, deadline, gas);
    }
    if cycle.legs.len() != 2 {
        return Err(format!("LeanExecutor3 trades two hops, not {}", cycle.legs.len()));
    }
    let executor3 = executor;
    let start = match cycle.start {
        s if s == crate::live::frontier::WETH => StartToken::Weth,
        s if s == apex_exec::lean2::USDC => StartToken::Usdc,
        s => return Err(format!("{s:#x} is not a start token LeanExecutor3 takes")),
    };
    let v4 = cycle.legs.iter().any(|l| l.venue == crate::live::inventory::Venue::UniswapV4);
    let hop = |i: usize| {
        let leg = &cycle.legs[i];
        let spacing = book.get(&leg.pool).map(|p| p.state.tick_spacing).ok_or_else(|| format!("{:#x} is not in the book", leg.pool))?;
        lean3_hop(leg, spacing, cross_gas(leg, gas))
    };
    let narrow = |v: EthersU256, what: &str| u128::try_from(u256_to_alloy(v)).map_err(|_| format!("the {what} {v} does not fit 128 bits"));
    let plan = Lean3Plan {
        lender: if v4 { Lean2Lender::PoolManager } else { lender },
        start,
        cap: narrow(terms.cap, "cap")?,
        deadline,
        rate: terms.plan_rate().map_or(Ok(0), |r| narrow(r, "rate"))?,
        gas_overhead: terms.overhead,
        swap_gas: terms.swap_gas,
        l1_bound: terms.l1_bound,
        min_net: terms.min_net,
        max_steps: terms.max_steps,
        hops: [hop(0)?, hop(1)?],
    };
    let declared = lean3_commitment(&plan, chain_id, executor3).map_err(|e| e.to_string())?;
    let checked = SignedLean3Plan::check(plan, declared, chain_id, executor3).map_err(|e| e.to_string())?;
    Ok(ExecutorCall::from_lean3(checked))
}

/// P0-1: the call for `LeanExecutor4`: plan 3's terms, no lender (hop 0's
/// pool pays first), any start token the rate prices, and the fees plan 4
/// carries that plan 3 read on chain ([`lean4_hop`]).
#[allow(clippy::too_many_arguments)]
fn sized_call4(
    cycle: &Cycle,
    book: &BTreeMap<Address, Arc<PoolSnapshot>>,
    terms: &SizedTerms,
    p4: Plan4,
    executor4: Address,
    chain_id: u64,
    deadline: u64,
    gas: &SettlementGas,
) -> Result<ExecutorCall, String> {
    let hop = |i: usize| {
        let leg = &cycle.legs[i];
        let pool = book.get(&leg.pool).ok_or_else(|| format!("{:#x} is not in the book", leg.pool))?;
        lean4_hop(leg, pool, cross_gas(leg, gas))
    };
    let narrow = |v: EthersU256, what: &str| u128::try_from(u256_to_alloy(v)).map_err(|_| format!("the {what} {v} does not fit 128 bits"));
    let plan = Lean4Plan {
        start: cycle.start,
        cap: narrow(terms.cap, "cap")?,
        deadline,
        rate: terms.plan_rate().map_or(Ok(0), |r| narrow(r, "rate"))?,
        gas_overhead: terms.overhead,
        swap_gas: terms.swap_gas,
        hook_saving: p4.hook_saving,
        l1_bound: terms.l1_bound,
        min_net: terms.min_net,
        max_steps: terms.max_steps,
        hops: (0..cycle.legs.len()).map(hop).collect::<Result<Vec<_>, String>>()?,
    };
    // P1-3: the executor charges its costs at the plan's rate, and 1:1, as
    // wei, at 0. A plan from any start token but WETH without one would be
    // floored in the wrong units: never built.
    if plan.rate == 0 && cycle.start != crate::live::frontier::WETH {
        return Err(format!("a plan from {:#x} carries no rate", cycle.start));
    }
    let declared = lean4_commitment(&plan, chain_id, executor4).map_err(|e| e.to_string())?;
    let checked = SignedLean4Plan::check(plan, declared, chain_id, executor4).map_err(|e| e.to_string())?;
    Ok(ExecutorCall::from_lean4(checked))
}

/// The armed plan's two hops, as `LeanExecutor2` runs them (R37).
fn armed_hops2(cycle: &Cycle, size: EthersU256, mid: EthersU256, output: EthersU256) -> Result<[Lean2Hop; 2], String> {
    two_hops(cycle)?;
    let (size, mid, output) = (u256_to_alloy(size), u256_to_alloy(mid), u256_to_alloy(output));
    let repay = size.checked_add(U256::from(1)).ok_or("the size overflows")?;
    Ok([lean2_hop(&cycle.legs[0], mid, mid)?, lean2_hop(&cycle.legs[1], output, repay)?])
}

/// The armed plan's two hops, each with its minimum.
fn armed_hops(cycle: &Cycle, size: EthersU256, mid: EthersU256, output: EthersU256) -> Result<[LeanHop; 2], String> {
    two_hops(cycle)?;
    let (size, mid, output) = (u256_to_alloy(size), u256_to_alloy(mid), u256_to_alloy(output));
    let repay = size.checked_add(U256::from(1)).ok_or("the size overflows")?;
    Ok([lean_hop(&cycle.legs[0], mid, mid)?, lean_hop(&cycle.legs[1], output, repay)?])
}

/// P1-2: R36's plans and the executors before `LeanExecutor4` trade two hops.
fn two_hops(cycle: &Cycle) -> Result<(), String> {
    if cycle.legs.len() == 2 {
        Ok(())
    } else {
        Err(format!("this plan trades two hops, not {}", cycle.legs.len()))
    }
}

/// The gross of the armed plan on `book`, in its start token (R36, R37): its
/// hops run as the lean executors run them, against the minimums
/// [`armed_call`] and [`armed_call2`] encode (the same for every hop both
/// take; a v4 hop is exact input, as v3's). An error names why the plan would
/// revert there.
pub fn armed_gross(
    cycle: &Cycle,
    book: &BTreeMap<Address, Arc<PoolSnapshot>>,
    size: EthersU256,
    mid: EthersU256,
    output: EthersU256,
) -> Result<EthersU256, String> {
    let [a, b] = armed_hops2(cycle, size, mid, output)?;
    let live = LiveCycle::new(cycle, book).ok_or("a pool left its ladder")?;
    let q = live.quote_lean(size, [EthersU256::from(a.min_out), EthersU256::from(b.min_out)]).ok_or("a hop returns less than its minimum: it would revert")?;
    q.outputs[1].checked_sub(size).filter(|g| !g.is_zero()).ok_or_else(|| "below the loan plus one: it would revert".into())
}
