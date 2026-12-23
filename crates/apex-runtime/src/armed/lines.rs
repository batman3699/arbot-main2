//! The armed ledger's lines (R26): one per arm, and one per renewal of an arm
//! whose window ended with nothing changed. Written by the engine, read by
//! `apex armed-eval`. Amounts are decimal strings, words 0x-hex.

use super::predicate::Predicate;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArmedLine {
    Arm(Box<Arm>),
    /// The arm's window extended. A renewal is a new transaction, re-signed
    /// with a fresh deadline: the arm's own lapses with its first window.
    /// Lines written before R26.1 carry neither.
    Renew {
        arm_id: u64,
        to_block: u64,
        at_ns: u64,
        #[serde(default)]
        deadline: Option<u64>,
        #[serde(default)]
        calldata: Option<String>,
    },
}

/// A renewal folded into its arm by `merge_renewals`: its own transaction,
/// valid in the blocks after `after_block` (the window before it).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Renewal {
    pub after_block: u64,
    pub to_block: u64,
    pub deadline: u64,
    pub calldata: String,
}

/// One storage word an arm watches, as it read when armed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Word {
    pub address: String,
    pub slot: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Arm {
    pub arm_id: u64,
    pub at_ns: u64,
    pub armed_block: u64,
    pub to_block: u64,
    pub route_hash: String,
    pub trigger_leg: u8,
    pub rung: u8,
    pub step: u32,
    /// The cycle's pools, in leg order, lowercase 0x: two, or P1-2's three
    /// or four on a `LeanExecutor4` arm.
    pub pools: Vec<String>,
    pub venues: Vec<String>,
    pub predicates: Vec<Predicate>,
    /// Every watched word's value when armed: the evaluator's starting state.
    pub start_words: Vec<Word>,
    /// The concentrated pools' ticks when armed, for Mint and Burn ranges.
    pub start_ticks: Vec<(String, i32)>,
    pub size_wei: String,
    /// Hop 1's output at the threshold: its minimum. Hop 2's fixed input
    /// under the R26 executor; the lean executor (R29) sells all hop 1 returns.
    pub mid: String,
    pub output_wei: String,
    pub surplus_wei: String,
    pub cost_wei: String,
    pub gas_expected: u64,
    pub gas_limit: u64,
    pub base_fee_wei: String,
    pub other_wei: String,
    pub deadline: u64,
    pub calldata: String,
    pub calldata_hash: String,
    pub sender_slot: u16,
    /// Who lends the size: "balancer" or "morpho" (R27). Lines before R27
    /// borrowed from Balancer.
    #[serde(default = "balancer")]
    pub lender: String,
    /// R36: the priority fee per gas the arm bids, and the share of the
    /// route's measured winners it outbids. Absent from earlier ledgers.
    #[serde(default)]
    pub bid_wei_per_gas: String,
    #[serde(default)]
    pub p_win: f64,
    /// Folded in by `merge_renewals`; never written with the arm.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renewals: Vec<Renewal>,
    /// R37: the cycle's start token when it is not WETH (USDC; P1-3, on
    /// `LeanExecutor4`, any other): its size, mid, output, surplus and cost
    /// are in that token's units. Absent: WETH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<alloy_primitives::Address>,
    /// R37: the executor the arm was built for, and the only one it is sent
    /// to. Absent from lines written before R37: the configured v1 executor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<alloy_primitives::Address>,
    /// Decision 4 (2026-10-29): a USDC arm's rate, the book's USDC units a
    /// wei as `[num, den]` in decimal, which its costs were converted at and
    /// its landing is valued at. Absent for WETH, and before decision 4.
    /// P1-3: another start token's, the same way: its units a wei, from the
    /// pool pairing it with WETH or USDC that the book holds deepest
    /// ([`super::threshold::start_rate`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_per_eth: Option<[String; 2]>,
    /// R38: the rule the bid came from: `best_bid`, `best_share`, or
    /// `best_bid (fallback: why)`. Absent before R38.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bid_model: Option<String>,
    /// R38: the other rule's bid and its chance, judged beside the sent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_bid_wei_per_gas: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_p_win: Option<f64>,
    /// R38: the census's contest sample the arm was priced with, when loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_version: Option<String>,
    /// R41: where each pool's start words stand, in `pools`' order: the
    /// evaluator replays a pool's writes only after it. Absent from lines
    /// written before R41, which are judged as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub start_at: Vec<StartAt>,
    /// R40.1: an arm for `LeanExecutor3`: what its plan carries beside the
    /// hops. Its `size_wei`, `mid` and `output_wei` are then the engine's
    /// prediction at the threshold, logged and never enforced. Absent: a
    /// fixed-size arm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sized: Option<SizedLine>,
    /// P0-6: a sized arm's concentrated trigger: its liquidity word and what
    /// the engine priced the threshold with, which a floor holds it to.
    /// Absent for a reserves trigger, a fixed-size arm, and before P0-6.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_liquidity: Option<TriggerLiquidity>,
}

/// P0-6: the trigger pool's in-range liquidity word, the liquidity the engine
/// priced the arm's threshold with, and the floor its predicates hold the
/// word to, if any.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerLiquidity {
    /// Whose storage the word is, lowercase 0x: the pool's, or PoolManager's
    /// for a v4 pool.
    pub address: String,
    pub slot: String,
    /// Decimal.
    pub threshold: String,
    /// `armed.sized.trigger_liquidity_floor_bps` when the arm was built: its
    /// predicates hold the word to that share of `threshold`. Absent: the
    /// floor is measured, not enforced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floor_bps: Option<u32>,
}

/// R40.1: a sized arm's plan terms, decimal strings for the amounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizedLine {
    /// 1 or 2.
    pub tier: u8,
    pub cap: String,
    /// The plan's rate: start units per 1e18 wei; "0" for WETH.
    pub rate: String,
    pub gas_overhead: u32,
    pub swap_gas: u32,
    pub l1_bound: u64,
    pub min_net: u64,
    pub max_steps: u8,
    /// P0-1: what a plan 4 (`LeanExecutor4`) arm carries beyond plan 3's
    /// terms. Absent: a plan 3 arm, priced with [`crate::live::gas::SIZED`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan4: Option<Plan4>,
}

/// P0-1: a plan 4 arm's own terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan4 {
    /// P0-7: the plan's `hookSaving`, what a hooked hop saves when its pool
    /// has already swapped in the block.
    pub hook_saving: u32,
    /// P0-2: the model's gas for each boundary the walk reaches past the
    /// first, beyond the pool's own crossing ([`crate::live::gas::SIZED4`]).
    pub step_gas: u64,
    /// P0-7: the hooked hops the model expects the hook to have cached by
    /// execution: the trigger's, when its pool is under the hook, since a
    /// backrun follows its trigger in the block. Each is priced
    /// `hook_saving` less in the model (the bid, the net, the mirror's
    /// floor), as the executor's floor prices it then; the plan's `swapGas`
    /// and the gas limit stay at the block's first swap's.
    #[serde(default)]
    pub cached: u8,
}

/// R41: a pool's start point: its newest applied log, `(block, log_index)`,
/// or, with no log index, the block its state was read at, which holds every
/// write of that block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartAt {
    pub pool: String,
    pub block: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_index: Option<u64>,
}

impl StartAt {
    /// Whether a write to this pool at `(block, log_index)` is already in the
    /// start words.
    pub fn holds(&self, block: u64, log_index: u64) -> bool {
        (block, log_index) <= (self.block, self.log_index.unwrap_or(u64::MAX))
    }
}

fn balancer() -> String {
    "balancer".into()
}

impl Arm {
    /// The calldata that would execute in `block`: the latest renewal's whose
    /// window it falls past, else the arm's own.
    pub fn calldata_at(&self, block: u64) -> &str {
        self.renewals.iter().rev().find(|r| block > r.after_block).map_or(&self.calldata, |r| &r.calldata)
    }

    /// R44: what a `NoTrade` on this arm's route uses, by the venues its line
    /// names; a venue this build does not know, the dearest pair's. P0-1: by
    /// the executor's own model, a plan 4 arm's [`crate::live::gas::SIZED4`].
    pub fn no_trade_gas(&self) -> u64 {
        use crate::live::{gas::{SIZED, SIZED4}, inventory::Venue};
        let model = if self.plan4().is_some() { SIZED4 } else { SIZED };
        match self.venues.iter().map(|v| Venue::named(v)).collect::<Option<Vec<Venue>>>() {
            Some(venues) => model.no_trade_route(&venues),
            None => model.no_trade_route_ceiling(self.venues.len()),
        }
    }

    /// P0-1: a plan 4 arm's own terms; `None` for any other arm.
    pub fn plan4(&self) -> Option<Plan4> {
        self.sized.as_ref().and_then(|s| s.plan4)
    }
}
