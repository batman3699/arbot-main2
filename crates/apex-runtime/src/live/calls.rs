//! The production `CallBuilder` (Task 8.5 R6, R29): a live cycle as the one
//! `run(plan)` the plane simulates and signs, for the lean executor.
//!
//! # A plan is built from the state it was priced against, or not at all
//!
//! Each hop is quoted again here, against the book, by the same arithmetic the
//! candidate was priced by ([`LiveCycle::hop_outputs`]), and the cycle's return
//! must be **exactly** the candidate's expected output. If the book has moved
//! since, the candidate's price is not the price of any plan that could be built
//! now, so it is declined as stale rather than built against a different state —
//! last-mile would refuse it in any case, because the route's pools moved.
//!
//! # Exact minimums
//!
//! The lean executor spends each hop's whole output on the next, so nothing is
//! left in the middle token, and each hop's minimum is a bound:
//!
//! - **hop 0** spends the loan and must return at least its quote;
//! - **hop 1** spends what hop 0 returned and must return at least the larger
//!   of its slippage bound and what the cycle owes: the loan plus the
//!   commitment's minimum profit;
//! - **an Aerodrome v2 hop**, at either place, is asked for exactly its quote.
//!   The executor asks the pool for the hop's minimum and passes on what it is
//!   paid, so a bound below the quote would leave the difference in the pool.
//!
//! In the priced state each hop returns its quote to the wei (the local pricer
//! matches the venues exactly), so the plan returns the candidate's output. In
//! any other state it either still clears its floor or reverts.
//!
//! # Every venue, by the callback its pools make
//!
//! Uniswap v3 and both Slipstream factories pay through `uniswapV3SwapCallback`,
//! PancakeSwap v3 through `pancakeV3SwapCallback`, and Aerodrome v2 is paid
//! first and asked for exactly its quote. The lean executor supports all five
//! by its code; there is no registry to read.
//!
//! # The lender is the commitment's
//!
//! Morpho Blue or Balancer's vault ([`crate::live::lenders`]); a commitment
//! naming any other source — or none — is refused rather than built into a plan
//! that reverts.

use crate::live::book::{PoolBook, PoolSnapshot};
use crate::live::frontier::{Cycle, Leg};
use crate::live::inventory::Venue;
use crate::live::pricing::LiveCycle;
use crate::plane::{CallBuilder, Decline};
use alloy_primitives::{B256, U256};
use apex_exec::call::ExecutorCall;
use apex_exec::encode::apply_slippage;
use apex_exec::lean::{lean_commitment, HopKind, LeanHop, LeanPlan, SignedLeanPlan};
use apex_types::candidate::Candidate;
use apex_types::commitment::ExecutionCommitment;
use apex_types::compat::{u256_to_alloy, u256_to_ethers};
use apex_types::time::DurationNanos;
use std::collections::BTreeMap;
use std::sync::Arc;

pub struct LiveCallBuilder {
    book: Arc<PoolBook>,
    /// By route hash: a candidate carries a commitment, not an id.
    cycles: BTreeMap<B256, Cycle>,
}

impl LiveCallBuilder {
    pub fn new(book: Arc<PoolBook>, cycles: impl IntoIterator<Item = Cycle>) -> Self {
        let cycles = cycles.into_iter().map(|c| (c.commitment.route_hash, c)).collect();
        Self { book, cycles }
    }
}

fn refuse(detail: impl Into<String>) -> Decline {
    Decline::Uncommittable { detail: detail.into() }
}

fn stale() -> Decline {
    Decline::StaleState { age: DurationNanos(0) }
}

fn u128_of(v: U256, what: &str) -> Result<u128, Decline> {
    u128::try_from(v).map_err(|_| refuse(format!("{what} {v} does not fit 128 bits")))
}

impl CallBuilder for LiveCallBuilder {
    fn build(&self, c: &Candidate, k: &ExecutionCommitment) -> Result<ExecutorCall, Decline> {
        if k.route_hash != c.route.route_hash {
            return Err(refuse("the commitment is for another route"));
        }
        let cycle = self.cycles.get(&k.route_hash).ok_or_else(|| refuse("no live cycle for this route"))?;
        let lender = crate::live::lenders::by_id(k.flash_source)
            .ok_or_else(|| refuse(format!("flash source {} is not wired", k.flash_source.0)))?;
        let [input] = k.exact_inputs[..] else {
            return Err(refuse(format!("a cycle has one exact input, not {}", k.exact_inputs.len())));
        };
        let [_, slippage_out] = k.slippage_constraints[..] else {
            return Err(refuse(format!(
                "a two-hop cycle has two slippage bounds, not {}",
                k.slippage_constraints.len()
            )));
        };

        let snapshot = self.book.snapshot();
        let live = LiveCycle::new(cycle, &snapshot).ok_or_else(stale)?;
        let [mid, out] = live.hop_outputs(u256_to_ethers(input)).ok_or_else(stale)?;
        let (mid, out) = (u256_to_alloy(mid), u256_to_alloy(out));
        if out != c.expected_output {
            return Err(stale());
        }
        let floor = input.saturating_add(k.min_profit);
        if out < floor {
            return Err(refuse(format!(
                "the cycle returns {out}, below the loan plus its minimum profit, {floor}"
            )));
        }
        let bound = apply_slippage(out, slippage_out).map_err(|e| refuse(e.to_string()))?;

        let plan = LeanPlan {
            lender: lender.lender,
            amount: u128_of(input, "the loan")?,
            deadline: k.deadline,
            min_profit: u128_of(k.min_profit, "the minimum profit")?,
            hops: vec![
                lean_hop(&cycle.legs[0], mid, mid).map_err(refuse)?,
                lean_hop(&cycle.legs[1], out, floor.max(bound)).map_err(refuse)?,
            ],
        };
        let declared = lean_commitment(&plan, k.chain_id.0, k.executor_address).map_err(|e| refuse(e.to_string()))?;
        let checked = SignedLeanPlan::check(plan, declared, k.chain_id.0, k.executor_address)
            .map_err(|e| refuse(e.to_string()))?;
        Ok(ExecutorCall::from_lean(checked))
    }
}

/// One hop of a cycle as `LeanExecutor2`'s (R37): v1's rules, and a v4 pool
/// swapped by its key, exact input like v3, held to `min_out`.
/// R40.1: a hop as `LeanExecutor3` runs it. `spacing` is the pool's, from the
/// book (a v4 key carries its own); `cross_gas` is one tick crossed on it.
/// v3's and PancakeSwap's fees travel in the plan; Slipstream's and
/// Aerodrome's are read at execution, so theirs is 0.
pub fn lean3_hop(leg: &Leg, spacing: i32, cross_gas: u64) -> Result<apex_exec::lean3::Lean3Hop, String> {
    use apex_exec::lean3::{Hop3Kind, Lean3Hop};
    let cross_gas = u16::try_from(cross_gas).map_err(|_| format!("a crossing's gas {cross_gas} does not fit two bytes"))?;
    let (kind, pool, fee, tick_spacing) = match leg.venue {
        Venue::UniswapV3 => (Hop3Kind::UniswapV3, leg.pool, leg.fee_ppm, spacing),
        Venue::PancakeV3 => (Hop3Kind::PancakeV3, leg.pool, leg.fee_ppm, spacing),
        Venue::Slipstream | Venue::SlipstreamV3 | Venue::SlipstreamHook => (Hop3Kind::Slipstream, leg.pool, 0, spacing),
        Venue::AerodromeV2 => (Hop3Kind::AerodromeV2, leg.pool, 0, 0),
        Venue::UniswapV4 => {
            let k = leg.v4.ok_or_else(|| format!("the v4 pool {:#x} has no key", leg.pool))?;
            // R60: native ETH, named WETH in the plan, is unwrapped and wrapped.
            let kind = if k.native { Hop3Kind::UniswapV4Native } else { Hop3Kind::UniswapV4 };
            (kind, k.hooks, k.fee, k.tick_spacing)
        }
    };
    Ok(Lean3Hop { kind, pool, token_out: leg.token_out, fee, tick_spacing, cross_gas })
}

/// P0-1: a hop as `LeanExecutor4` runs it. `pool` is the leg's pool in the
/// book: its tick spacing, and two fees plan 4 carries that plan 3 read on
/// chain. An Aerodrome v2 pool's is the book's, the factory's in basis points
/// times 100, which is exact when read. The pool charges the factory's at
/// execution, and one raised past the plan's fails its k check, so a sized
/// arm is held to it ([`crate::armed::predicate::aerodrome_fee`]). A hooked
/// Slipstream pool's is what the block's
/// first swap on it would pay at its tick ([`DynamicFee::first_in_block`]):
/// the executor uses it only when the pool has not swapped in the block, and
/// reads the hook's cache when it has. A pool the hook charges nothing is
/// carried at 1 ppm: 0 would have the executor run `fee()` (about 104k gas,
/// which [`crate::live::gas::SIZED4`] does not count) to learn the same, and
/// 1 ppm only has it expect a hair less than the pool pays.
///
/// [`DynamicFee::first_in_block`]: crate::live::book::DynamicFee::first_in_block
pub fn lean4_hop(leg: &Leg, pool: &PoolSnapshot, cross_gas: u64) -> Result<apex_exec::lean4::Lean4Hop, String> {
    use apex_exec::lean4::{Hop4Kind, Lean4Hop};
    let cross_gas = u16::try_from(cross_gas).map_err(|_| format!("a crossing's gas {cross_gas} does not fit two bytes"))?;
    let spacing = pool.state.tick_spacing;
    let (kind, address, fee, tick_spacing) = match leg.venue {
        Venue::UniswapV3 => (Hop4Kind::UniswapV3, leg.pool, leg.fee_ppm, spacing),
        Venue::PancakeV3 => (Hop4Kind::PancakeV3, leg.pool, leg.fee_ppm, spacing),
        Venue::Slipstream | Venue::SlipstreamV3 => (Hop4Kind::Slipstream, leg.pool, 0, spacing),
        Venue::SlipstreamHook => {
            let fee = pool.dynamic_fee.map_or(pool.state.fee_ppm, |d| d.first_in_block(pool.state.tick));
            (Hop4Kind::SlipstreamHooked, leg.pool, fee.max(1), spacing)
        }
        Venue::AerodromeV2 => (Hop4Kind::AerodromeV2, leg.pool, pool.state.fee_ppm, 0),
        Venue::UniswapV4 => {
            let k = leg.v4.ok_or_else(|| format!("the v4 pool {:#x} has no key", leg.pool))?;
            let kind = if k.native { Hop4Kind::UniswapV4Native } else { Hop4Kind::UniswapV4 };
            (kind, k.hooks, k.fee, k.tick_spacing)
        }
    };
    Ok(Lean4Hop { kind, pool: address, token_out: leg.token_out, fee, tick_spacing, cross_gas })
}

pub fn lean2_hop(leg: &Leg, quote: U256, min_out: U256) -> Result<apex_exec::lean2::Lean2Hop, String> {
    use apex_exec::lean2::{Hop2Kind, Lean2Hop, V4HopKey};
    let (kind, min_out, v4) = match leg.venue {
        Venue::UniswapV3 | Venue::Slipstream | Venue::SlipstreamV3 | Venue::SlipstreamHook => {
            (Hop2Kind::UniswapV3Style, min_out, None)
        }
        Venue::PancakeV3 => (Hop2Kind::PancakeV3, min_out, None),
        Venue::AerodromeV2 => (Hop2Kind::AerodromeV2, quote, None),
        Venue::UniswapV4 => {
            let k = leg.v4.ok_or_else(|| format!("the v4 pool {:#x} has no key", leg.pool))?;
            // R60: its key would name WETH, another pool or none.
            if k.native {
                return Err(format!("the v4 pool {:#x} is native ETH's: only LeanExecutor3 wraps it", leg.pool));
            }
            (Hop2Kind::UniswapV4, min_out, Some(V4HopKey { fee: k.fee, tick_spacing: k.tick_spacing, hooks: k.hooks }))
        }
    };
    let min_out = u128::try_from(min_out).map_err(|_| format!("a hop's minimum {min_out} does not fit 128 bits"))?;
    Ok(Lean2Hop { kind, pool: leg.pool, token_out: leg.token_out, min_out, v4 })
}

/// One hop of a cycle as the lean executor's: shared by the reactive plan and
/// the armed one (R26). A v3 pool pays what the swap returns, held to
/// `min_out`; an Aerodrome v2 pool pays exactly what it is asked for, so it is
/// asked for the hop's `quote`.
pub fn lean_hop(leg: &Leg, quote: U256, min_out: U256) -> Result<LeanHop, String> {
    let (kind, min_out) = match leg.venue {
        Venue::UniswapV3 | Venue::Slipstream | Venue::SlipstreamV3 | Venue::SlipstreamHook => (HopKind::UniswapV3Style, min_out),
        Venue::PancakeV3 => (HopKind::PancakeV3, min_out),
        Venue::AerodromeV2 => (HopKind::AerodromeV2, quote),
        // v1's plan has no v4 hop: only LeanExecutor2 runs one (R37).
        Venue::UniswapV4 => return Err("a v4 hop needs LeanExecutor2's plan".into()),
    };
    let min_out = u128::try_from(min_out).map_err(|_| format!("a hop's minimum {min_out} does not fit 128 bits"))?;
    Ok(LeanHop { kind, pool: leg.pool, token_out: leg.token_out, min_out })
}
