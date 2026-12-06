//! `apex armed-eval` (R26): every closed arm judged against the chain, and a
//! verdict per arm, written to the verdict ledger.
//!
//! One run takes arms whose window closed at least [`settle_blocks`] ago and
//! after the cursor (`armed-eval.cursor` beside the verdicts). For each it:
//! 1. rebuilds the watched words from one `eth_getLogs` over the run's pools;
//! 2. finds the fire point and the rival (`eval::judge`), unless the arm's
//!    start words missed a write (`eval::stale_start`, R52): taken on a frozen
//!    book, it is recorded with that write and not judged;
//! 3. quotes the fire exactly: both pools loaded at the fire block's parent,
//!    that block's writes replayed up to the trigger, then the armed plan's
//!    hops as the lean executor runs them (`plan::armed_gross`);
//! 4. checks the quote with `eth_simulateV1`: the fire block's earlier
//!    transactions on those pools, then the armed call from the trader;
//! 5. places both in their flashblocks (the flashblock ledger) and judges the
//!    landing for every bid fraction and the arm's own bid: a fire that closed
//!    its flashblock is contested in the next one, by fee, and a rival that
//!    is the arm's own send is armed-live's landing (R37). R38: the other
//!    rule's bid the arm carried, and a 1-wei baseline, on the same fire.
//!
//! The lean executor sells all hop 1 returns, so a fire leaves no intermediate
//! residue: `residue` is absent from verdicts since R36's lean quote.

use super::eval::{
    self, bid_wei_per_gas, judge_or_stale, land_held, merge_renewals, net_wei, Landing, Logged, Placement, Point, TxEffect, Write, F_PERMILLE,
    TRIGGER_FLOORS_BPS,
};
use super::lines::{Arm, ArmedLine};
use super::predicate::{layout, price_mask};
use crate::live::book::{LiquidityWrite, PoolBook, StateWrite, SwapApplied, SwapWrite, SyncWrite};
use crate::live::feed::{
    decode_liquidity, decode_modify_liquidity, decode_swap, decode_sync, decode_v4_swap, BURN, MINT, MODIFY_LIQUIDITY, PANCAKE_SWAP, SWAP,
    SYNC, V4_SWAP,
};
use crate::live::v4::{key_address, liquidity_slot, state_slot, HookAllowlist, POOL_MANAGER};
use crate::live::frontier::{self, Cycle, WETH};
use crate::live::inventory::{self, PoolSpec, Venue};
use crate::live::reads::ChainReads;
use crate::shadow::config::ShadowConfig;
use crate::shadow::ledger;
use alloy_primitives::{keccak256, Address, B256};
use apex_chain::base::flashblock_stream::FlashblockSeen;
use apex_chain::rpc::failover::{FailoverSettings, FailoverTransport};
use apex_chain::rpc::ws::{parse_log, RawLog};
use apex_chain::rpc::RpcTransport;
use apex_search::frontier::RouteId;
use apex_types::compat::u256_to_ethers;
use apex_types::ids::ChainId;
use ethers_core::types::U256;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Blocks a window must have closed for before its arm is judged: a minute
/// in the configuration's blocks, 30 at 2 s and 300 at 200 ms (R41).
pub const fn settle_blocks(block_time_ms: u64) -> u64 {
    60_000 / if block_time_ms == 0 { 1 } else { block_time_ms }
}

/// R43.6: the stretch of chain one run judges, and how far before it a run
/// reads logs, in the configuration's blocks: half an hour and an hour, 9,000
/// and 18,000 at 200 ms. A run every five minutes then clears a backlog six
/// times as fast as it grows, on some 430 log queries a lane.
pub const fn run_span_blocks(block_time_ms: u64) -> (u64, u64) {
    let ms = if block_time_ms == 0 { 1 } else { block_time_ms };
    (1_800_000 / ms, 3_600_000 / ms)
}

/// R52: how far before an arm a run looks for a write its start words missed,
/// and the feed's delay it spares ([`eval::stale_start`]), in the
/// configuration's blocks: a minute and five seconds, 300 and 25 at 200 ms.
pub const fn stale_blocks(block_time_ms: u64) -> (u64, u64) {
    let ms = if block_time_ms == 0 { 1 } else { block_time_ms };
    (60_000 / ms, 5_000 / ms)
}

/// R43.6: what one run judges of the arms due.
#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    /// The arms to judge.
    pub arms: Vec<Arm>,
    /// The blocks their logs are read over: from `check` blocks before the
    /// earliest (R52).
    pub from: u64,
    pub to: u64,
    /// Where the cursor moves: the last window any of the batch closed in.
    pub cursor: u64,
    /// Arms passed over unjudged: armed before the lookback.
    pub skipped: usize,
}

/// R43.6: of `due`, the arms whose windows closed within `span` blocks of the
/// earliest to close; of those, the ones armed no more than `lookback` blocks
/// before it are judged, and the rest counted. None when nothing is due.
/// R52: logs are read from `check` blocks before the earliest arm, for the
/// writes a frozen book's start words missed ([`eval::stale_start`]).
///
/// Judging everything due at once holds only while runs keep up. After the
/// provider's outage two days of arms were due, a run asked for 860,000
/// blocks of logs, was stopped at its four minutes, and began again from the
/// same cursor. A span bounds the windows a run takes; the lookback bounds
/// the logs, which an arm renewed for hours would otherwise stretch to its
/// whole life. Such an arm's pools both stood still for all of it, or the
/// engine would have armed it again, so it did not fire.
pub fn batch(due: Vec<Arm>, span: u64, lookback: u64, check: u64) -> Option<Batch> {
    let first = due.iter().map(|a| a.to_block).min()?;
    let limit = first.saturating_add(span);
    let floor = first.saturating_sub(lookback);
    let taken: Vec<Arm> = due.into_iter().filter(|a| a.to_block <= limit).collect();
    let cursor = taken.iter().map(|a| a.to_block).max().unwrap_or(first);
    let all = taken.len();
    let arms: Vec<Arm> = taken.into_iter().filter(|a| a.armed_block >= floor).collect();
    let from = arms.iter().map(|a| (a.armed_block + 1).saturating_sub(check)).min().unwrap_or(cursor);
    let to = arms.iter().map(|a| a.to_block).max().unwrap_or(cursor);
    Some(Batch { skipped: all - arms.len(), arms, from, to, cursor })
}

/// R41: the unit a verdict's positions count in, so that offsets from
/// different eras are never pooled as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OffsetUnit {
    /// The flashblock ledger placed both.
    #[serde(rename = "flashblock")]
    Flashblock,
    /// Whole 2 s blocks: a pre-Denim fire the ledger did not place.
    #[serde(rename = "block_2s")]
    Block2s,
    /// Whole 200 ms blocks: a fire at or after the Denim fork block.
    #[serde(rename = "block_200ms")]
    Block200ms,
}

/// R41: the unit, from whether the ledger placed the fire and its rival, and
/// otherwise from the fire block's own timestamp.
pub fn unit_of(granular: bool, fire_timestamp: Option<u64>) -> Option<OffsetUnit> {
    if granular {
        return Some(OffsetUnit::Flashblock);
    }
    fire_timestamp.map(|t| if t >= crate::denim::DENIM_MAINNET_TS { OffsetUnit::Block200ms } else { OffsetUnit::Block2s })
}
/// Blocks per `eth_getLogs`.
const LOG_CHUNK: u64 = 500;
/// R43.4: addresses per `eth_getLogs`: publicnode, the keyed provider's
/// fallback, refuses a filter of more than ten (HTTP 403).
const LOG_ADDRESSES: usize = 10;

fn topic_i32(topic: &B256) -> i32 {
    i32::from_be_bytes(topic.0[28..32].try_into().unwrap_or([0; 4]))
}

fn data_u128(data: &[u8], i: usize) -> Option<u128> {
    let w = data.get(i * 32..i * 32 + 32)?;
    Some(u128::from_be_bytes(w[16..32].try_into().ok()?))
}

/// A transaction's hash, and its writes keyed by log index.
type TxWrites = (String, Vec<Logged>);

/// The watched pools' logs as per-transaction effects, in chain order. A
/// removed log, an unknown pool or an undecodable log adds nothing.
pub fn effects_of(logs: &[RawLog], venues: &BTreeMap<Address, Venue>) -> Vec<TxEffect> {
    let mut by_tx: BTreeMap<(u64, u64), TxWrites> = BTreeMap::new();
    for l in logs.iter().filter(|l| !l.removed) {
        let (Some(block), Some(txi), Some(li)) = (l.block_number, l.transaction_index, l.log_index) else { continue };
        let writes = if l.address == POOL_MANAGER {
            let Some(w) = v4_writes(l, venues) else { continue };
            w
        } else {
            let Some(venue) = venues.get(&l.address) else { continue };
            pool_writes(l, *venue)
        };
        let tx = l.transaction_hash.map_or_else(String::new, |h| format!("{h:#x}"));
        let pool = if l.address == POOL_MANAGER { l.topics.get(1).map(|id| key_address(*id)) } else { Some(l.address) };
        let Some(pool) = pool.map(|p| format!("{p:#x}")) else { continue };
        let entry = by_tx.entry((block, txi)).or_insert_with(|| (tx, Vec::new()));
        entry.1.extend(writes.into_iter().map(|write| Logged { log_index: li, pool: pool.clone(), write }));
    }
    by_tx
        .into_iter()
        .map(|((block, tx_index), (tx, mut writes))| {
            writes.sort_by_key(|w| w.log_index);
            TxEffect { block, tx_index, tx, writes }
        })
        .collect()
}

/// A watched v4 pool's Swap or ModifyLiquidity, as writes on PoolManager's
/// slots (R37); its tick, under the pool's key address. None for a pool not
/// watched.
fn v4_writes(l: &RawLog, venues: &BTreeMap<Address, Venue>) -> Option<Vec<Write>> {
    let id = *l.topics.get(1)?;
    let key = key_address(id);
    if venues.get(&key) != Some(&Venue::UniswapV4) {
        return None;
    }
    let slot = |b: B256| U256::from_big_endian(b.as_slice());
    let (pm, k) = (format!("{POOL_MANAGER:#x}"), format!("{key:#x}"));
    let ls = slot(liquidity_slot(id));
    let mut writes = Vec::new();
    match l.topics.first() {
        Some(t) if *t == V4_SWAP => {
            if let Some(s) = decode_v4_swap(l) {
                writes.push(Write::Set { address: pm.clone(), slot: slot(state_slot(id)), value: u256_to_ethers(s.sqrt_price_x96) });
                writes.push(Write::Set { address: pm, slot: ls, value: U256::from(s.liquidity) });
                writes.push(Write::Tick { address: k, tick: s.tick });
            }
        }
        Some(t) if *t == MODIFY_LIQUIDITY => {
            if let Some(p) = decode_modify_liquidity(l) {
                writes.push(Write::Liquidity { address: pm, slot: ls, pool: k, lower: p.tick_lower, upper: p.tick_upper, delta: p.delta });
            }
        }
        _ => {}
    }
    Some(writes)
}

/// A pool's own log, as writes on its own slots.
fn pool_writes(l: &RawLog, venue: Venue) -> Vec<Write> {
    let lay = layout(venue, l.address);
    let a = format!("{:#x}", l.address);
    let mut writes = Vec::new();
    match l.topics.first() {
        Some(t) if *t == SWAP || *t == PANCAKE_SWAP => {
            if let (Some(s), Some(ps), Some(ls)) = (decode_swap(l), lay.price_slot, lay.liquidity_slot) {
                writes.push(Write::Set { address: a.clone(), slot: ps, value: u256_to_ethers(s.sqrt_price_x96) });
                writes.push(Write::Set { address: a.clone(), slot: ls, value: U256::from(s.liquidity) });
                writes.push(Write::Tick { address: a.clone(), tick: s.tick });
            }
        }
        Some(t) if *t == SYNC => {
            if let (Some(s), Some((s0, s1))) = (decode_sync(l), lay.reserve_slots) {
                writes.push(Write::Set { address: a.clone(), slot: s0, value: u256_to_ethers(s.reserve0) });
                writes.push(Write::Set { address: a.clone(), slot: s1, value: u256_to_ethers(s.reserve1) });
            }
        }
        // Mint(sender, amount, amount0, amount1) and Burn(amount, amount0,
        // amount1), with the tick range in topics 2 and 3.
        Some(t) if (*t == MINT || *t == BURN) && l.topics.len() == 4 => {
            let amount = if *t == MINT { data_u128(&l.data, 1) } else { data_u128(&l.data, 0) };
            if let (Some(amount), Some(ls)) = (amount, lay.liquidity_slot) {
                let delta = i128::try_from(amount).unwrap_or(i128::MAX);
                writes.push(Write::Liquidity {
                    address: a.clone(),
                    slot: ls,
                    pool: a.clone(),
                    lower: topic_i32(&l.topics[2]),
                    upper: topic_i32(&l.topics[3]),
                    delta: if *t == MINT { delta } else { -delta },
                });
            }
        }
        _ => {}
    }
    writes
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerF {
    pub f_permille: u32,
    pub bid_wei_per_gas: String,
    pub landing: Landing,
    /// Net in wei when landed, from the exact quote; `None` when it did not price.
    pub net_wei: Option<String>,
}

/// R37: the arm's own bid, the one armed-live sends, judged like a fraction.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnBid {
    pub bid_wei_per_gas: String,
    pub landing: Landing,
    pub net_wei: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimCheck {
    pub ok: bool,
    pub gross_wei: Option<String>,
    pub gas_used: u64,
    pub agrees: bool,
    /// The replay wrote the arm's pools differently from the chain (R27). The
    /// simulation is then checked against a quote on the replay's own state.
    #[serde(default)]
    pub replay_diverged: bool,
}

/// How long the evaluator waits for one answer: a busy block replayed up to a
/// fire is a heavy simulation (block 52,526,060's 902 transactions outlasted
/// the default 3 s), and a timed-out one would leave its fire unchecked.
pub const EVAL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// A fire or rival position: block, transaction index, hash, flashblock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub block: u64,
    pub tx_index: u64,
    pub tx: String,
    pub flashblock: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Verdict {
    pub at_ns: u64,
    pub arm_id: u64,
    pub route_hash: String,
    pub trigger_leg: u8,
    pub rung: u8,
    pub fired: bool,
    /// The trigger was met in the window (by itself): unfired, the band missed.
    /// Absent from verdicts written before it was recorded.
    #[serde(default)]
    pub trigger_met: Option<bool>,
    /// A higher rung of the same slot fired on the same transaction: it, not
    /// this one, would execute first.
    pub shadowed: bool,
    pub fire: Option<Position>,
    /// The fire was its flashblock's last transaction: we could land in the
    /// next flashblock at the earliest. Absent when the ledger did not place
    /// it, and from verdicts before it was judged (R37).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fire_closes_flashblock: Option<bool>,
    /// R41: in whole blocks, the fire was its block's last transaction: ours
    /// lands in the next block at the earliest. Absent where the ledger
    /// placed the fire, and before R41.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fire_closes_block: Option<bool>,
    /// R41: the unit `fire` and `rival` are placed in. Absent before R41, and
    /// where the fire block could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_unit: Option<OffsetUnit>,
    pub rival: Option<Position>,
    /// The rival's effective priority fee per gas.
    pub rival_priority_wei: Option<String>,
    /// The rival was this arm's own send: armed-live landed it (R37).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ours: bool,
    /// The arm's own bid, judged (R37). Absent for an arm without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<OwnBid>,
    /// R38: the other rule's bid the arm carried, judged on the same fire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<OwnBid>,
    /// R38: a 1-wei bid on the same fire: what the fire was worth with no
    /// contest cost, the baseline both rules are measured from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<OwnBid>,
    /// WETH gross of the fire (hop 2's output less the loan).
    pub gross_wei: Option<String>,
    /// Hop 1's output beyond `mid`, left in the R26 executor. The lean
    /// executor (R29) sells it in hop 2: absent since R36's lean quote.
    pub residue: Option<String>,
    pub quote_error: Option<String>,
    pub sim: Option<SimCheck>,
    pub base_fee_wei: String,
    pub per_f: Vec<PerF>,
    pub weth_usd: f64,
    /// R37: the fire's start token when not WETH. Its gross is then
    /// `gross_start` of that token's units, and `gross_wei` their worth at
    /// the run's WETH price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<Address>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gross_start: Option<String>,
    /// R37: the gross in USD: USDC at 1:1, WETH at the run's price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gross_usd: Option<f64>,
    /// P1-3: a fire in a start token other than WETH and USDC: its arm's
    /// rate, the token's units a wei, which values its amounts in wei.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_per_eth: Option<[String; 2]>,
    /// R40.1: a sized arm's fire, as `LeanExecutor3` would size it there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sized: Option<SizedVerdict>,
    /// R52: the write the arm's start words missed: it was taken on a frozen
    /// book and is not judged (`fired` false, `trigger_met` absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_start: Option<Position>,
    /// P0-6: a sized fire's trigger liquidity, against what the engine priced
    /// the threshold with, and the swept floors it fell under. Absent for an
    /// unfired arm, a reserves trigger, and before P0-6.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_floor: Option<TriggerFloorVerdict>,
}

/// P0-6: what floors on the trigger pool's liquidity would have done to a fire.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerFloorVerdict {
    /// Decimal liquidity: what the engine priced the threshold with, and what
    /// the trigger pool held after the fire.
    pub threshold: String,
    pub at_fire: String,
    /// The floor the arm carried, in bps: its fires were held to it already,
    /// and no floor at or under it can fall on them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforced_bps: Option<u32>,
    /// Each floor of [`TRIGGER_FLOORS_BPS`] the fire fell under: the arm would
    /// not have fired there. A floor not listed held.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<RemovedFire>,
}

/// P0-6: a fire one floor holds back, and where the arm fires instead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedFire {
    pub floor_bps: u32,
    /// The first later transaction in the window after which every predicate
    /// and the floor held. Absent: the arm would not have fired at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refire: Option<Position>,
    /// The refire as the executor would size it there, and its net in wei at
    /// the arm's own bid as if it landed: its landing is not judged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refire_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refire_net_wei: Option<String>,
}

/// R40.1: what the executor would do at a sized arm's fire, by the mirror.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizedVerdict {
    /// `traded`, `capped`, `truncated`, or `early_exit` with its reason.
    pub outcome: String,
    pub size: String,
    pub gross: String,
    /// What a walk with no cap, and one of 64 steps, would add to the gross:
    /// what each limit left.
    pub beyond_cap: String,
    pub beyond_steps: String,
    pub steps: u32,
    /// The book's ladder ended before the walk: the mirror is short of the chain.
    pub ladder_end: bool,
    /// P0-5: the gas the model prices what the mirror did at: the trade's
    /// ([`super::plan::SizedTerms::trade_gas`] of its walk), or the route's
    /// `NoTrade` ([`Arm::no_trade_gas`]). Absent before P0-5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_gas: Option<u64>,
}

/// R40.1: the plan terms a sized arm carries, and the reads its venues cost:
/// by its executor's model, [`crate::live::gas::SIZED4`] for a plan 4 arm
/// (P0-1). None for a fixed-size arm, or a line that does not read.
pub fn sized_terms_of(arm: &Arm, cycle: &Cycle) -> Option<super::plan::SizedTerms> {
    let s = arm.sized.as_ref()?;
    let model = if s.plan4.is_some() { crate::live::gas::SIZED4 } else { crate::live::gas::SIZED };
    let rate = match &arm.start_per_eth {
        Some(_) => Some(arm_rate(arm)?),
        None => None,
    };
    Some(super::plan::SizedTerms {
        cap: U256::from_dec_str(&s.cap).ok()?,
        rate,
        overhead: s.gas_overhead,
        swap_gas: s.swap_gas,
        l1_bound: s.l1_bound,
        min_net: s.min_net,
        max_steps: s.max_steps,
        read_gas: cycle.legs.iter().map(|l| model.read.of(l.venue)).sum(),
        plan4: s.plan4,
    })
}

/// R40.1: the mirror's outcome as a verdict, and the gross it trades.
pub fn sized_verdict(outcome: super::plan::SizedOutcome) -> (U256, SizedVerdict) {
    use super::plan::SizedOutcome;
    match outcome {
        SizedOutcome::Trade { size, gross, walked, beyond_cap, beyond_steps, .. } => {
            let outcome = if walked.capped { "capped" } else if walked.truncated { "truncated" } else { "traded" };
            (gross, SizedVerdict {
                outcome: outcome.into(),
                size: size.to_string(),
                gross: gross.to_string(),
                beyond_cap: beyond_cap.to_string(),
                beyond_steps: beyond_steps.to_string(),
                steps: walked.steps,
                ladder_end: walked.ladder_end,
                model_gas: None,
            })
        }
        SizedOutcome::NoTrade(reason) => (U256::zero(), SizedVerdict {
            outcome: format!("early_exit {reason}"),
            size: "0".into(),
            gross: "0".into(),
            beyond_cap: "0".into(),
            beyond_steps: "0".into(),
            steps: 0,
            ladder_end: false,
            model_gas: None,
        }),
    }
}

/// P0-5: the gas the model prices `outcome` at: a trade's walk by `terms`,
/// or the route's `NoTrade`.
pub fn model_gas(arm: &Arm, terms: &super::plan::SizedTerms, outcome: &super::plan::SizedOutcome) -> u64 {
    match outcome {
        super::plan::SizedOutcome::Trade { walked, .. } => terms.trade_gas(walked),
        super::plan::SizedOutcome::NoTrade(_) => arm.no_trade_gas(),
    }
}

/// R54: the gas a fire pays. A sized arm that does not trade there is still
/// included, and exits early: it pays its route's `NoTrade` gas
/// ([`Arm::no_trade_gas`]), not the trade's whole gas.
pub fn fire_gas(arm: &Arm, sized: Option<&SizedVerdict>) -> u64 {
    match sized {
        Some(s) if s.outcome.starts_with("early_exit") => arm.no_trade_gas(),
        _ => arm.gas_expected,
    }
}

/// The arm's surplus in wei, which its bids per gas are swept on: a USDC
/// arm's USDC units at the run's WETH price (R37), and nothing without one.
/// P1-3: another start token's at its arm's rate.
pub fn surplus_in_wei(arm: &Arm, weth_usd: f64) -> U256 {
    let surplus = U256::from_dec_str(&arm.surplus_wei).unwrap_or_default();
    match arm.start {
        None => surplus,
        Some(_) => fire_gross(arm.start, arm_rate(arm), surplus, weth_usd).wei.unwrap_or_default(),
    }
}

/// P1-3: whether `start` is a start token other than WETH and USDC.
pub fn other_start(start: Option<Address>) -> bool {
    start.is_some_and(|t| t != WETH && t != apex_exec::lean2::USDC)
}

/// The arm's rate, its start token's units a wei as the book stood when it
/// was armed (R37's decision 4); None for WETH, or a line without one.
pub fn arm_rate(arm: &Arm) -> Option<(U256, U256)> {
    let [num, den] = arm.start_per_eth.as_ref()?;
    Some((U256::from_dec_str(num).ok()?, U256::from_dec_str(den).ok()?))
}

/// A fire's gross, in its start token's units, in wei, and in USD (R37).
#[derive(Clone, Debug, PartialEq)]
pub struct FireGross {
    /// A USDC fire's: its USDC units. None for WETH, whose units are wei.
    pub start_units: Option<U256>,
    /// None for a USDC fire without a WETH price.
    pub wei: Option<U256>,
    pub usd: Option<f64>,
}

/// `gross` of the start token `start` (None: WETH) valued: USDC at a dollar,
/// and in ETH at `weth_usd`; WETH at `weth_usd`. P1-3: another start token in
/// wei at `rate`, its arm's, and in USD from that at `weth_usd`; at nothing
/// without a rate. Before P1-3 every token but WETH was valued as USDC: six
/// decimals at a dollar. Reporting only: no arm is sized or sent on it.
pub fn fire_gross(start: Option<Address>, rate: Option<(U256, U256)>, gross: U256, weth_usd: f64) -> FireGross {
    let priced = weth_usd.is_finite() && weth_usd > 0.0;
    let units = gross.low_u128() as f64;
    match start {
        None => FireGross { start_units: None, wei: Some(gross), usd: priced.then(|| units * weth_usd / 1e18) },
        Some(t) if t == WETH => FireGross { start_units: None, wei: Some(gross), usd: priced.then(|| units * weth_usd / 1e18) },
        Some(t) if t == apex_exec::lean2::USDC => FireGross {
            start_units: Some(gross),
            wei: priced.then(|| U256::from((units * 1e12 / weth_usd) as u128)),
            usd: Some(units / 1e6),
        },
        Some(_) => {
            let wei = rate.map(|r| super::threshold::to_wei(gross, r));
            let usd = wei.filter(|_| priced).map(|w| w.low_u128() as f64 * weth_usd / 1e18);
            FireGross { start_units: Some(gross), wei, usd }
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct RunReport {
    pub judged: usize,
    pub fired: usize,
    pub quoted: usize,
    pub simulated: usize,
    pub sim_agreed: usize,
    pub cursor: u64,
    /// R43.6: arms the run passed over unjudged: armed before its lookback.
    #[serde(default)]
    pub skipped: usize,
    /// R52: arms taken on a frozen book, recorded and not judged.
    #[serde(default)]
    pub stale: usize,
    /// R40.1: the sized lane's run, when it is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sized: Option<Box<RunReport>>,
}

/// R40.1: one lane's arms, verdicts and cursor. Each lane keeps its own
/// cursor, so neither skips the other's arms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalLane {
    pub ledger: PathBuf,
    pub verdicts: PathBuf,
    pub cursor: &'static str,
}

/// R39's lane, then the sized lane's when `armed.sized` is set.
pub fn eval_lanes(config: &ShadowConfig) -> Vec<EvalLane> {
    let mut lanes =
        vec![EvalLane { ledger: config.armed.ledger.clone(), verdicts: config.armed.verdicts.clone(), cursor: "armed-eval.cursor" }];
    if let Some(sz) = &config.armed.sized {
        lanes.push(EvalLane { ledger: sz.ledger.clone(), verdicts: sz.verdicts.clone(), cursor: "armed-eval-sized.cursor" });
    }
    lanes
}

fn now_ns() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

fn hex_u128(v: &Value) -> Option<u128> {
    u128::from_str_radix(v.as_str()?.trim_start_matches("0x"), 16).ok()
}

/// The JSON lines of a daily ledger for `days` days up to `now`.
fn read_lines<T: serde::de::DeserializeOwned>(base: &Path, now: u64, days: u64) -> Vec<T> {
    let mut out = Vec::new();
    for d in (0..days).rev() {
        let path: PathBuf = ledger::daily_path(base, now.saturating_sub(d * 86_400_000_000_000));
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        out.extend(text.lines().filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str(l).ok()));
    }
    out
}

/// Judge every arm closed since the last run. P0-5: then hold the sized
/// lane's calibration to what was judged and what armed-live did.
pub async fn run(config: &ShadowConfig) -> Result<RunReport, String> {
    let mut lanes = eval_lanes(config).into_iter();
    let first = lanes.next().ok_or("no lane to judge")?;
    let (mut report, _) = run_lane(config, &first).await?;
    if let Some(sized) = lanes.next() {
        let (sized_report, judged) = run_lane(config, &sized).await?;
        if let Some(c) = config.armed.sized.as_ref().and_then(|sz| sz.calibration.as_ref()) {
            calibrate(c, config.evidence_ledger(), &judged, sized_report.cursor, now_ns() / 1_000_000)?;
        }
        report.sized = Some(Box::new(sized_report));
    }
    Ok(report)
}

/// P0-5: count a sized run's judged arms into the calibration file, once
/// (its cursor past the file's), with what armed-live's ledger says it did
/// with each, then derive and write it. It is written on every run, judged
/// arms or none, so that its age says whether the evaluator runs.
pub fn calibrate(
    c: &crate::shadow::config::CalibrationConfig,
    evidence: Option<&Path>,
    judged: &[(Arm, Verdict)],
    cursor: u64,
    now_ms: u64,
) -> Result<(), String> {
    use super::calibration::{Calibration, Judged, LiveRead};
    let what = |e: std::io::Error| format!("armed.sized.calibration {}: {e}", c.file.display());
    let mut cal = Calibration::load(&c.file).map_err(what)?.unwrap_or_default();
    let live = match evidence {
        Some(path) => LiveRead::of(path, now_ms).map_err(|e| format!("armed.sized.calibration's live ledger {}: {e}", path.display()))?,
        None => LiveRead { current: Vec::new(), archived: Vec::new() },
    };
    if cursor > cal.through_cursor {
        let view = live.view();
        let rows: Vec<Judged<'_>> = judged.iter().map(|(arm, verdict)| Judged { arm, verdict, live: view.of_arm(arm) }).collect();
        cal.count(&rows, now_ms);
        cal.through_cursor = cursor;
    }
    cal.live_ledger = evidence.map(Path::to_path_buf);
    cal.derive(now_ms, c.days, &live.current);
    cal.save(&c.file).map_err(what)
}

async fn run_lane(config: &ShadowConfig, lane: &EvalLane) -> Result<(RunReport, Vec<(Arm, Verdict)>), String> {
    let urls: Vec<String> = config.rpc_http.iter().map(|u| u.expose().clone()).collect();
    let rpc: Arc<dyn RpcTransport> = Arc::new(
        FailoverTransport::connect(
            &urls,
            config.chain_id,
            FailoverSettings { request_timeout: EVAL_REQUEST_TIMEOUT, ..FailoverSettings::default() },
        )
            .await
            .map_err(|e| e.to_string())?,
    );
    drop(urls);
    let reads = ChainReads::new(Arc::clone(&rpc));
    let head = reads.head().await.map_err(|e| e.to_string())?;
    let dir = lane.verdicts.parent().map(Path::to_path_buf).unwrap_or_default();
    let cursor_path = dir.join(lane.cursor);
    let cursor: u64 = std::fs::read_to_string(&cursor_path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let now = now_ns();

    // Today's and yesterday's arms: a window is seconds long.
    let lines: Vec<ArmedLine> = read_lines(&lane.ledger, now, 2);
    let due: Vec<Arm> = merge_renewals(lines)
        .into_iter()
        .filter(|a| a.to_block > cursor && a.to_block + settle_blocks(config.armed.block_time_ms) <= head)
        .collect();
    let mut report = RunReport { cursor, ..Default::default() };
    // R43.6: a span of what is due, so that a run ends and its cursor moves.
    let (span, lookback) = run_span_blocks(config.armed.block_time_ms);
    let (check, slack) = stale_blocks(config.armed.block_time_ms);
    let Some(Batch { arms: due, from, to, cursor: new_cursor, skipped }) = batch(due, span, lookback, check) else {
        return Ok((report, Vec::new()));
    };
    report.skipped = skipped;
    if due.is_empty() {
        report.cursor = new_cursor;
        std::fs::write(&cursor_path, report.cursor.to_string()).map_err(|e| e.to_string())?;
        return Ok((report, Vec::new()));
    }
    let pools: BTreeSet<Address> = due.iter().flat_map(|a| a.pools.iter().filter_map(|p| p.parse().ok())).collect();
    // R36: an armed pool may sit below the floor (a census target): every pool
    // that was armed is read whatever its depth.
    let hooks = config.universe.hooks()?;
    let specs = inventory::load(&config.inventory, config.universe.filter(), &pools, &hooks).map_err(|e| e.to_string())?;
    let venues: BTreeMap<Address, Venue> = specs.iter().map(|s| (s.pool, s.venue)).collect();
    let v4_ids: Vec<B256> = specs.iter().filter_map(|s| s.v4.map(|k| k.pool_id)).collect();
    let logs = get_logs(&*rpc, &pools, &v4_ids, from, to).await?;
    let effects = effects_of(&logs, &venues);
    let flashblocks: Vec<FlashblockSeen> = config.flashblocks.as_ref().map(|f| read_lines(&f.ledger, now, 2)).unwrap_or_default();
    let weth_usd = weth_usd(&reads, head).await.unwrap_or(0.0);

    let mut judged: Vec<(Arm, eval::Judged)> = Vec::new();
    for arm in due {
        let own: Vec<TxEffect> = effects
            .iter()
            .filter(|e| {
                // A v4 pool's words are PoolManager's: its writes carry the
                // pool's key address in a Tick or a Liquidity's `pool` (R37).
                e.writes.iter().any(|w| arm.pools.contains(&w.pool))
            })
            .cloned()
            .collect();
        if let Some(j) = judge_or_stale(&arm, &own, check, slack) {
            report.stale += usize::from(j.stale.is_some());
            judged.push((arm, j));
        }
    }
    // A slot's rungs that fire on one transaction: the highest executes first.
    let mut top: BTreeMap<(String, u8, u64, u64), (u8, u64)> = BTreeMap::new();
    for (a, j) in &judged {
        if let Some(f) = &j.fire {
            let e = top.entry((a.route_hash.clone(), a.trigger_leg, f.block, f.tx_index)).or_insert((a.rung, a.arm_id));
            if a.rung > e.0 {
                *e = (a.rung, a.arm_id);
            }
        }
    }
    let ctx = Ctx { reads: &reads, rpc: &*rpc, config, specs: &specs, hooks: &hooks, logs: &logs, flashblocks: &flashblocks, weth_usd, now };
    let shadowed: Vec<bool> = judged
        .iter()
        .map(|(arm, j)| {
            j.fire.as_ref().is_some_and(|f| {
                top.get(&(arm.route_hash.clone(), arm.trigger_leg, f.block, f.tx_index)).is_some_and(|(_, id)| *id != arm.arm_id)
            })
        })
        .collect();
    // R37: a sample of the run's fires is simulated; every one is quoted.
    let fired: Vec<(usize, (u64, String))> = judged
        .iter()
        .enumerate()
        .filter_map(|(i, (arm, j))| j.fire.as_ref().filter(|_| !shadowed[i]).map(|f| (i, (arm.arm_id, f.tx.clone()))))
        .collect();
    let keys: Vec<(u64, String)> = fired.iter().map(|(_, k)| k.clone()).collect();
    let simulate: BTreeSet<usize> =
        sample_for_simulation(&keys, config.armed.eval_simulations_per_run).into_iter().map(|k| fired[k].0).collect();
    let mut verdicts = Vec::with_capacity(judged.len());
    for (i, (arm, j)) in judged.iter().enumerate() {
        report.judged += 1;
        let v = verdict(&ctx, arm, j, shadowed[i], simulate.contains(&i), &mut report).await;
        ledger::append_line(&lane.verdicts, now, &v).map_err(|e| e.to_string())?;
        verdicts.push(v);
    }
    report.cursor = new_cursor;
    std::fs::write(&cursor_path, report.cursor.to_string()).map_err(|e| e.to_string())?;
    Ok((report, judged.into_iter().map(|(arm, _)| arm).zip(verdicts).collect()))
}

struct Ctx<'a> {
    reads: &'a ChainReads,
    rpc: &'a dyn RpcTransport,
    config: &'a ShadowConfig,
    specs: &'a [PoolSpec],
    hooks: &'a HookAllowlist,
    logs: &'a [RawLog],
    flashblocks: &'a [FlashblockSeen],
    weth_usd: f64,
    now: u64,
}

/// The `n` fires (arm ID, fire transaction) a run simulates, by index: the
/// `n` whose keccak is lowest, so the sample is spread evenly and fixed by the
/// fires themselves, whatever their order.
pub fn sample_for_simulation(fires: &[(u64, String)], n: usize) -> BTreeSet<usize> {
    let mut ranked: Vec<(B256, usize)> = fires
        .iter()
        .enumerate()
        .map(|(i, (arm_id, tx))| (keccak256([arm_id.to_be_bytes().as_slice(), tx.as_bytes()].concat()), i))
        .collect();
    ranked.sort();
    ranked.into_iter().take(n).map(|(_, i)| i).collect()
}

async fn verdict(ctx: &Ctx<'_>, arm: &Arm, j: &eval::Judged, shadowed: bool, simulate_it: bool, report: &mut RunReport) -> Verdict {
    let mut v = Verdict {
        at_ns: ctx.now,
        arm_id: arm.arm_id,
        route_hash: arm.route_hash.clone(),
        trigger_leg: arm.trigger_leg,
        rung: arm.rung,
        fired: j.fire.is_some(),
        trigger_met: j.stale.is_none().then_some(j.trigger_met),
        shadowed,
        fire: None,
        fire_closes_flashblock: None,
        fire_closes_block: None,
        offset_unit: None,
        rival: None,
        rival_priority_wei: None,
        ours: false,
        own: None,
        alt: None,
        base: None,
        gross_wei: None,
        residue: None,
        quote_error: None,
        sim: None,
        base_fee_wei: arm.base_fee_wei.clone(),
        per_f: Vec::new(),
        weth_usd: ctx.weth_usd,
        start: arm.start,
        gross_start: None,
        gross_usd: None,
        start_per_eth: arm.start_per_eth.clone().filter(|_| other_start(arm.start)),
        sized: None,
        stale_start: j.stale.as_ref().map(|p| Position { block: p.block, tx_index: p.tx_index, tx: p.tx.clone(), flashblock: None }),
        trigger_floor: None,
    };
    let Some(fire) = &j.fire else { return v };
    report.fired += 1;
    // The block's transactions only for a simulation: it replays them.
    let block = block_object(ctx.rpc, fire.block, simulate_it).await;
    let base_fee = block.as_ref().and_then(|b| hex_u128(b.get("baseFeePerGas")?)).unwrap_or(0);
    v.base_fee_wei = base_fee.to_string();

    // The exact quote at the fire, in its start token's units (R37).
    let mut quoted = None;
    match quote_at_fire(ctx.reads, ctx.specs, ctx.hooks, arm, fire, ctx.logs).await {
        Ok((gross, sized)) => {
            report.quoted += 1;
            v.sized = sized;
            let g = fire_gross(arm.start, arm_rate(arm), gross, ctx.weth_usd);
            v.gross_wei = g.wei.map(|w| w.to_string());
            v.gross_start = g.start_units.map(|u| u.to_string());
            v.gross_usd = g.usd;
            quoted = Some(gross.to_string());
        }
        Err(e) => v.quote_error = Some(e),
    }
    // The simulation check, on the run's sample.
    if let Some(b) = block.as_ref().filter(|_| simulate_it) {
        if let Some((sim, replay)) = simulate(ctx.rpc, ctx.config, arm, fire, b).await {
            report.simulated += 1;
            // A replayed transaction can run differently from the chain (its
            // amounts can hang on one that fails in replay). The quote is the
            // chain's; the simulation is held to a quote on its own state.
            let pools: Vec<Address> = arm.pools.iter().filter_map(|p| p.parse().ok()).collect();
            let diverged = replay_diverged(ctx.logs, &replay, fire.block, fire.tx_index, &pools);
            // Both in the start token's units: the executor's Profit is.
            let expected = if diverged {
                quote_at_fire(ctx.reads, ctx.specs, ctx.hooks, arm, fire, &replay).await.ok().map(|(g, _)| g.to_string())
            } else {
                quoted.clone()
            };
            let agrees = expected.is_some() && expected.as_deref() == sim.gross_wei.as_deref();
            report.sim_agreed += usize::from(agrees);
            v.sim = Some(SimCheck { agrees, replay_diverged: diverged, ..sim });
        }
    }
    // Positions and the rival's bid. Flashblocks when the ledger places both;
    // otherwise whole blocks (R41): the fire block's own transaction count
    // says whether the trigger closed it, and its time which era's blocks
    // the offsets count.
    let fire_fb = locate(ctx.flashblocks, fire.block, fire.tx_index);
    let rival_fb = j.rival.as_ref().map(|r| locate(ctx.flashblocks, r.block, r.tx_index));
    let granular = fire_fb.is_some() && rival_fb.is_none_or(|x| x.is_some());
    v.fire = Some(Position { block: fire.block, tx_index: fire.tx_index, tx: fire.tx.clone(), flashblock: fire_fb });
    v.fire_closes_flashblock = closes_flashblock(ctx.flashblocks, fire.block, fire.tx_index);
    let fire_time = block.as_ref().and_then(|b| u64::try_from(hex_u128(b.get("timestamp")?)?).ok());
    v.offset_unit = unit_of(granular, fire_time);
    if !granular {
        v.fire_closes_block = block.as_ref().and_then(|b| closes_block(fire.tx_index, b));
    }
    let mut rival_at = None;
    let mut rival_block = None;
    let mut rival_bid = 0u128;
    if let Some(r) = &j.rival {
        let r_fb = rival_fb.flatten();
        let tx = rival_tx(ctx.rpc, r).await;
        rival_bid = tx.as_ref().map_or(0, |t| t.priority);
        let executor = arm.executor.unwrap_or(ctx.config.executor.address);
        v.ours = tx.as_ref().is_some_and(|t| is_own_send(arm, executor, t.to, &t.input));
        v.rival = Some(Position { block: r.block, tx_index: r.tx_index, tx: r.tx.clone(), flashblock: r_fb });
        v.rival_priority_wei = Some(rival_bid.to_string());
        rival_at = Some((r.block, r_fb.unwrap_or(0)));
        rival_block = Some(r.block);
    }
    let placement = if granular {
        Placement::Flashblocks {
            fire: (fire.block, fire_fb.unwrap_or(0)),
            closes: v.fire_closes_flashblock == Some(true),
            rival: rival_at,
        }
    } else {
        Placement::Blocks { fire: fire.block, closes: v.fire_closes_block == Some(true), rival: rival_block }
    };
    let ours = v.ours;
    // R54: a bid under the validity pool's floor is not held.
    let floor = ctx.config.armed.validity_floor_wei_per_gas;
    let judge_bid = |bid: u128| land_held(&placement, ours, bid, rival_bid, floor);
    let surplus = surplus_in_wei(arm, ctx.weth_usd);
    let gross = v.gross_wei.as_deref().and_then(|g| U256::from_dec_str(g).ok());
    let other: u128 = arm.other_wei.parse().unwrap_or(0);
    let gas = fire_gas(arm, v.sized.as_ref());
    let net = |bid: u128| gross.map(|g| net_wei(g, gas, base_fee, bid, other).to_string());
    for f in F_PERMILLE {
        let bid = bid_wei_per_gas(surplus, arm.gas_expected, f);
        v.per_f.push(PerF { f_permille: f, bid_wei_per_gas: bid.to_string(), landing: judge_bid(bid), net_wei: net(bid) });
    }
    let judged = |bid: u128| OwnBid { bid_wei_per_gas: bid.to_string(), landing: judge_bid(bid), net_wei: net(bid) };
    v.own = arm.bid_wei_per_gas.parse::<u128>().ok().map(judged);
    v.alt = arm.alt_bid_wei_per_gas.as_deref().and_then(|b| b.parse::<u128>().ok()).map(judged);
    v.base = Some(judged(1));
    // P0-6: the trigger's liquidity at the fire, and each floor it fell under.
    if let Some(floors) = &j.floors {
        let bid = arm.bid_wei_per_gas.parse::<u128>().unwrap_or(0);
        v.trigger_floor = Some(trigger_floor(ctx, arm, fire, floors, base_fee, bid).await);
    }
    v
}

/// P0-6: a fire's trigger liquidity, and each swept floor it fell under, with
/// where the arm would have fired instead: that refire quoted at the arm's
/// own bid, as if it landed. A refire several floors share is quoted once.
async fn trigger_floor(ctx: &Ctx<'_>, arm: &Arm, fire: &Point, floors: &eval::TriggerFloors, base_fee: u128, bid: u128) -> TriggerFloorVerdict {
    let mut valued: BTreeMap<(u64, u64), (Option<String>, Option<String>)> = BTreeMap::new();
    let mut removed = Vec::new();
    for (floor_bps, at) in floors.removed(fire) {
        let (refire_outcome, refire_net_wei) = match at {
            Some(r) => match valued.get(&(r.block, r.tx_index)) {
                Some(known) => known.clone(),
                None => {
                    let value = refire_value(ctx, arm, r, (fire.block, base_fee), bid).await;
                    valued.insert((r.block, r.tx_index), value.clone());
                    value
                }
            },
            None => (None, None),
        };
        let refire = at.map(|r| Position { block: r.block, tx_index: r.tx_index, tx: r.tx.clone(), flashblock: locate(ctx.flashblocks, r.block, r.tx_index) });
        removed.push(RemovedFire { floor_bps, refire, refire_outcome, refire_net_wei });
    }
    TriggerFloorVerdict {
        threshold: floors.threshold.to_string(),
        at_fire: floors.at_fire.to_string(),
        enforced_bps: arm.trigger_liquidity.as_ref().and_then(|t| t.floor_bps),
        removed,
    }
}

/// P0-6: a refire as the executor would size it there, and what it nets in
/// wei at `bid` if it lands: its outcome, and its net. The fire's base fee
/// stands for its own block's.
async fn refire_value(ctx: &Ctx<'_>, arm: &Arm, at: &Point, (fire_block, fire_base_fee): (u64, u128), bid: u128) -> (Option<String>, Option<String>) {
    let Ok((gross, sized)) = quote_at_fire(ctx.reads, ctx.specs, ctx.hooks, arm, at, ctx.logs).await else { return (None, None) };
    let base_fee = if at.block == fire_block {
        fire_base_fee
    } else {
        block_object(ctx.rpc, at.block, false).await.and_then(|b| hex_u128(b.get("baseFeePerGas")?)).unwrap_or(fire_base_fee)
    };
    let other: u128 = arm.other_wei.parse().unwrap_or(0);
    let gas = fire_gas(arm, sized.as_ref());
    let net = fire_gross(arm.start, arm_rate(arm), gross, ctx.weth_usd).wei.map(|g| net_wei(g, gas, base_fee, bid, other).to_string());
    (sized.map(|z| z.outcome), net)
}

/// The book of `pools` as it stood after transaction `tx_index` of `block`: the
/// pools at `block`'s parent, then that block's writes to them through that
/// transaction ([`apply_through`]).
pub async fn book_after(
    reads: &ChainReads,
    specs: &[PoolSpec],
    hooks: &HookAllowlist,
    pools: &[Address],
    block: u64,
    tx_index: u64,
    logs: &[RawLog],
) -> Result<Arc<BTreeMap<Address, Arc<crate::live::book::PoolSnapshot>>>, String> {
    let mine: Vec<PoolSpec> = specs.iter().filter(|s| pools.contains(&s.pool)).cloned().collect();
    let (book, unloaded) = PoolBook::load_with_hooks(reads, &mine, block - 1, hooks).await.map_err(|e| e.to_string())?;
    if !unloaded.is_empty() {
        return Err("a pool did not load at the block's parent".into());
    }
    let parent = book.snapshot();
    apply_through(&book, pools, block, tx_index, logs)?;
    Ok(Arc::new(keep_block_fees(&parent, &book.snapshot())))
}

/// R44: `after`, the book once a block's writes are applied to `parent`, with
/// each pool whose venue fixes its fee for the block charging what it charged
/// at the block's start. The book states a fee from the tick on every write,
/// which is the next block's fee: within the block, a hooked pool's is the
/// one its first swap found, at the parent's tick. (Its TWAP is the parent
/// block's, one block older than the one that swap read.)
pub fn keep_block_fees(
    parent: &BTreeMap<Address, Arc<crate::live::book::PoolSnapshot>>,
    after: &BTreeMap<Address, Arc<crate::live::book::PoolSnapshot>>,
) -> BTreeMap<Address, Arc<crate::live::book::PoolSnapshot>> {
    after
        .iter()
        .map(|(a, p)| match parent.get(a) {
            Some(was) if p.spec.venue.fee_is_the_blocks() && was.state.fee_ppm != p.state.fee_ppm => {
                let mut kept = (**p).clone();
                kept.state.fee_ppm = was.state.fee_ppm;
                (*a, Arc::new(kept))
            }
            _ => (*a, Arc::clone(p)),
        })
        .collect()
}

/// `block`'s writes to `pools` through transaction `tx_index`, applied to
/// `book`: swaps, syncs, and Mints and Burns as the live book applies them
/// (R28.1). A position change the book cannot apply exactly refuses, because
/// the book would need a read at the block to price it. A v4 pool's are
/// PoolManager's logs, keyed by its pool ID (R37).
pub fn apply_through(book: &PoolBook, pools: &[Address], block: u64, tx_index: u64, logs: &[RawLog]) -> Result<(), String> {
    let pool_of = |l: &RawLog| if l.address == POOL_MANAGER { l.topics.get(1).map(|id| key_address(*id)) } else { Some(l.address) };
    let mut writes = Vec::new();
    for l in logs.iter().filter(|l| {
        !l.removed
            && l.block_number == Some(block)
            && pool_of(l).is_some_and(|p| pools.contains(&p))
            && l.transaction_index.is_some_and(|i| i <= tx_index)
    }) {
        let at = (block, l.log_index.unwrap_or(0));
        match l.topics.first() {
            Some(t) if (*t == SWAP || *t == PANCAKE_SWAP) && l.address != POOL_MANAGER => {
                let s = decode_swap(l).ok_or("an undecodable swap")?;
                writes.push(StateWrite::Swap(SwapWrite { pool: s.pool, sqrt_price_x96: s.sqrt_price_x96, liquidity: s.liquidity, tick: s.tick, at }));
            }
            Some(t) if *t == V4_SWAP && l.address == POOL_MANAGER => {
                let s = decode_v4_swap(l).ok_or("an undecodable v4 swap")?;
                writes.push(StateWrite::Swap(SwapWrite { pool: s.pool, sqrt_price_x96: s.sqrt_price_x96, liquidity: s.liquidity, tick: s.tick, at }));
            }
            Some(t) if *t == MODIFY_LIQUIDITY && l.address == POOL_MANAGER => {
                let p = decode_modify_liquidity(l).ok_or("a v4 position change past 128 bits")?;
                writes.push(StateWrite::Liquidity(LiquidityWrite {
                    pool: p.pool,
                    tick_lower: p.tick_lower,
                    tick_upper: p.tick_upper,
                    delta: p.delta,
                    at,
                }));
            }
            Some(t) if *t == SYNC && l.address != POOL_MANAGER => {
                let s = decode_sync(l).ok_or("an undecodable sync")?;
                writes.push(StateWrite::Sync(SyncWrite { pool: s.pool, reserve0: s.reserve0, reserve1: s.reserve1, at }));
            }
            Some(t) if (*t == MINT || *t == BURN) && l.address != POOL_MANAGER => {
                let p = decode_liquidity(l).ok_or("an undecodable mint or burn")?;
                writes.push(StateWrite::Liquidity(LiquidityWrite {
                    pool: p.pool,
                    tick_lower: p.tick_lower,
                    tick_upper: p.tick_upper,
                    delta: p.delta,
                    at,
                }));
            }
            _ => {}
        }
    }
    let applied = book.apply_writes(&writes);
    if writes.iter().zip(&applied).any(|(w, a)| matches!(w, StateWrite::Liquidity(_)) && *a == SwapApplied::NeedsReload) {
        return Err("a mint or burn before the trigger the book cannot apply exactly".into());
    }
    Ok(())
}

/// The fire, quoted exactly: both pools at the fire block's parent, that
/// block's writes to them up to and including the trigger, then the armed
/// plan's hops. The gross, in the start token's units (R37).
async fn quote_at_fire(
    reads: &ChainReads,
    specs: &[PoolSpec],
    hooks: &HookAllowlist,
    arm: &Arm,
    fire: &Point,
    logs: &[RawLog],
) -> Result<(U256, Option<SizedVerdict>), String> {
    let pools: Vec<Address> = arm.pools.iter().filter_map(|p| p.parse().ok()).collect();
    let snap = book_after(reads, specs, hooks, &pools, fire.block, fire.tx_index, logs).await?;
    let cycles = arm_cycles(arm, &snap)?;
    let cycle = cycle_through(&cycles, arm.start.unwrap_or(WETH), &arm.pools).ok_or("the route is not in the reloaded pools")?;
    let wei = |s: &str| U256::from_dec_str(s).map_err(|e| e.to_string());
    // R40.1: a sized arm is judged at the size the executor would compute
    // there, at its own gas price: base fee and bid.
    if arm.sized.is_some() {
        let terms = sized_terms_of(arm, cycle).ok_or("the sized arm's terms do not read")?;
        let price = wei(&arm.base_fee_wei)?.saturating_add(wei(&arm.bid_wei_per_gas).unwrap_or_default());
        let outcome = super::plan::sized_outcome(cycle, &snap, &terms, price, &crate::live::gas::LEAN);
        let gas = model_gas(arm, &terms, &outcome);
        let (gross, mut verdict) = sized_verdict(outcome);
        verdict.model_gas = Some(gas);
        return Ok((gross, Some(verdict)));
    }
    Ok((super::plan::armed_gross(cycle, &snap, wei(&arm.size_wei)?, wei(&arm.mid)?, wei(&arm.output_wei)?)?, None))
}

/// The cycle from `start` through `pools` in leg order. Not by route hash:
/// that carries each pool's fee, and a Slipstream fee moves with the tick,
/// while the armed plan names only the pools. By its start too (R37): WETH
/// into a WETH/USDC pool, then out of another, and USDC into the first, then
/// out of the second, pass the same pools in the same order, and are opposite
/// trades.
pub fn cycle_through<'a>(cycles: &'a BTreeMap<RouteId, Cycle>, start: Address, pools: &[String]) -> Option<&'a Cycle> {
    let pools: Vec<Address> = pools.iter().map(|p| p.parse().ok()).collect::<Option<_>>()?;
    cycles.values().find(|c| c.start == start && c.legs.iter().map(|l| l.pool).eq(pools.iter().copied()))
}

/// The cycles an arm's route can be on `snap`, its pools reloaded: every
/// two-pool cycle from WETH or USDC, and P1-2's route through the arm's
/// pools when it names more than two. P1-3: and the route through them from
/// its start token when that is another token: no two-pool cycle is
/// enumerated from one.
pub fn arm_cycles(arm: &Arm, snap: &BTreeMap<Address, Arc<crate::live::book::PoolSnapshot>>) -> Result<BTreeMap<RouteId, Cycle>, String> {
    let pools: Vec<Address> = arm.pools.iter().map(|p| p.parse().map_err(|_| format!("the arm's pool {p} does not read"))).collect::<Result<_, _>>()?;
    let named = pools.len() > 2 || other_start(arm.start);
    let routes: Vec<(Address, Vec<Address>)> = if named { vec![(arm.start.unwrap_or(WETH), pools)] } else { Vec::new() };
    Ok(frontier::build_routes(ChainId::BASE, &[WETH, apex_exec::lean2::USDC], &routes, snap).1)
}

/// The armed call simulated where it would have run: the fire block's earlier
/// transactions on the arm's pools replayed, then the call from the trader.
/// Call objects as `live::sim` sends them (`data`, proven on BlockPI).
/// Every transaction of `block` up to and including `fire_tx_index`, in order,
/// as `eth_simulateV1` calls (a creation without `to`). The whole block so far,
/// not only what touched the arm's pools: a transaction that touched them can
/// depend on one that did not, and replaying only the first made 22 exact fires
/// revert on 2026-10-12. `None` when the block has no transaction list.
pub fn replay_calls(block: &Value, fire_tx_index: u64) -> Option<Vec<Value>> {
    let calls = block
        .get("transactions")?
        .as_array()?
        .iter()
        .filter(|t| t.get("transactionIndex").and_then(hex_u128).is_some_and(|i| i <= u128::from(fire_tx_index)))
        .map(|t| {
            let mut c = json!({"from": t["from"], "data": t["input"], "value": t["value"], "gas": t["gas"]});
            if let Some(to) = t.get("to").filter(|to| !to.is_null()) {
                c["to"] = to.clone();
            }
            c
        })
        .collect();
    Some(calls)
}

/// The `eth_simulateV1` request for `arm` firing at `fire`: on the parent
/// block's state, the fire's block so far ([`replay_calls`]), then the
/// transaction that would execute in that block ([`Arm::calldata_at`]) from
/// `signer` at the arm's gas limit. With `pre`, the executor is simulated
/// before its deploy (R37): its code put at `executor`, and its constructor's
/// work done by overrides (`executors[signer]`, slot 1's mapping; a recipient
/// in slot 2) and by its approvals to Morpho Blue, called before ours.
pub fn simulate_request(arm: &Arm, fire: &Point, block: &Value, signer: Address, executor: Address, pre: Option<&PreDeploy>) -> Option<Value> {
    let mut calls = replay_calls(block, fire.tx_index)?;
    if pre.is_some() {
        let approve = format!("0x095ea7b3{:0>64}{}", alloy_primitives::hex::encode(crate::live::lenders::MORPHO_BLUE), "f".repeat(64));
        for token in [WETH, apex_exec::lean2::USDC] {
            calls.push(json!({"from": format!("{executor:#x}"), "to": format!("{token:#x}"), "data": approve}));
        }
    }
    let mut ours = json!({
        "from": format!("{signer:#x}"),
        "to": format!("{executor:#x}"),
        "data": arm.calldata_at(fire.block),
        "gas": format!("{:#x}", arm.gas_limit),
    });
    // R40.1: `LeanExecutor3` prices its floor at `tx.gasprice`, so a sized
    // arm is simulated at its own: the block's base fee and its bid. At zero
    // the floor would pass anything, and the check would mean nothing.
    if arm.sized.is_some() {
        let base = hex_u128(block.get("baseFeePerGas")?)?;
        let bid: u128 = arm.bid_wei_per_gas.parse().unwrap_or(0);
        ours["maxPriorityFeePerGas"] = json!(format!("{bid:#x}"));
        ours["maxFeePerGas"] = json!(format!("{:#x}", base.saturating_mul(2).saturating_add(bid)));
    }
    calls.push(ours);
    let mut state = json!({
        "blockOverrides": {
            "number": format!("{:#x}", fire.block),
            "time": block["timestamp"],
            "baseFeePerGas": block["baseFeePerGas"],
        },
        "calls": calls,
    });
    if arm.sized.is_some() {
        // Its fee is paid from the signer's balance, which a simulation need not know.
        state["stateOverrides"] = json!({ format!("{signer:#x}"): { "balance": "0x56bc75e2d63100000" } });
    }
    if let Some(p) = pre {
        let mut key = [0u8; 64];
        key[12..32].copy_from_slice(signer.as_slice());
        key[63] = 1;
        let overrides = state.as_object_mut()?.entry("stateOverrides").or_insert_with(|| json!({}));
        overrides[format!("{executor:#x}")] = json!({
            "code": p.code,
            "stateDiff": {
                format!("{:#x}", keccak256(key)): format!("0x{:064x}", 1),
                format!("0x{:064x}", 2): format!("0x{:0>64}", alloy_primitives::hex::encode(signer)),
            },
        });
    }
    Some(json!([{ "blockStateCalls": [state], "validation": false }, format!("{:#x}", fire.block.checked_sub(1)?)]))
}

/// R37: `LeanExecutor2`'s runtime code, simulated at its address before it
/// is deployed (`armed.executor2.runtime_code`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreDeploy {
    pub code: String,
}

/// The simulation's check, and the logs its replay wrote to the arm's pools.
async fn simulate(
    rpc: &dyn RpcTransport,
    config: &ShadowConfig,
    arm: &Arm,
    fire: &Point,
    block: &Value,
) -> Option<(SimCheck, Vec<RawLog>)> {
    // R37: the executor the arm was built for; LeanExecutor2 before its
    // deploy runs its configured code. Code that does not read is no check.
    let executor = arm.executor.unwrap_or(config.executor.address);
    // R40.1: `LeanExecutor3` before its deploy runs its configured code too,
    // and P0-1's `LeanExecutor4`.
    let sized = config.armed.sized.as_ref();
    let deployments = [config.armed.executor2.as_ref(), sized.map(|s| &s.executor3), sized.and_then(|s| s.executor4.as_ref())];
    let pre = match deployments.into_iter().flatten().find(|e| e.address == executor) {
        Some(e) => match &e.runtime_code {
            Some(path) => Some(PreDeploy { code: format!("0x{}", std::fs::read_to_string(path).ok()?.trim().trim_start_matches("0x")) }),
            None => None,
        },
        None => None,
    };
    let params = simulate_request(arm, fire, block, config.signer.address, executor, pre.as_ref())?;
    let out = rpc.call("eth_simulateV1", params).await.ok()?;
    let calls = out.get(0)?.get("calls")?.as_array()?;
    let last = calls.last()?.clone();
    let pools: Vec<Address> = arm.pools.iter().filter_map(|p| p.parse().ok()).collect();
    let replayed = calls.len() - 1 - if pre.is_some() { 2 } else { 0 };
    let replay = replayed_logs(block, fire.tx_index, &calls[..replayed], &pools);
    let ok = last.get("status").and_then(Value::as_str) == Some("0x1");
    let gas_used = last.get("gasUsed").and_then(hex_u128).map_or(0, |g| u64::try_from(g).unwrap_or(u64::MAX));
    let gross = simulated_gross(&last);
    Some((SimCheck { ok, gross_wei: gross.map(|g| g.to_string()), gas_used, agrees: false, replay_diverged: false }, replay))
}

/// The gross a simulated call's executor reported: the lean executor's
/// `Profit(uint256 gross)` (R29), R40.1's `Traded`'s `out − amountIn −
/// lenderFee`, or P0-1's `out − amountIn`: `LeanExecutor4` borrows nothing.
pub fn simulated_gross(call: &Value) -> Option<U256> {
    let profit = keccak256(b"Profit(uint256)");
    let traded: B256 = crate::canary::chain::TRADED.parse().ok()?;
    let traded4: B256 = crate::canary::chain::TRADED4.parse().ok()?;
    call.get("logs").and_then(Value::as_array).and_then(|logs| {
        logs.iter().find_map(|l| {
            let t0: B256 = l.get("topics")?.get(0)?.as_str()?.parse().ok()?;
            let data = l.get("data")?.as_str()?;
            let word = |i: usize| U256::from_str_radix(data.get(2 + 64 * i..2 + 64 * (i + 1))?, 16).ok();
            if t0 == profit {
                word(0)
            } else if t0 == traded {
                word(2)?.checked_sub(word(1)?)?.checked_sub(word(3)?)
            } else if t0 == traded4 {
                word(2)?.checked_sub(word(1)?)
            } else {
                None
            }
        })
    })
}

/// What the replay itself wrote to `pools`, as the book applies it (R27):
/// each Swap, Sync, Mint or Burn from a replayed transaction, under that
/// transaction's real index and hash, in order. `results` are the replay's
/// calls, as many as `block` has transactions up to `tx_index`.
pub fn replayed_logs(block: &Value, tx_index: u64, results: &[Value], pools: &[Address]) -> Vec<RawLog> {
    let number = block.get("number").and_then(hex_u128).and_then(|n| u64::try_from(n).ok());
    let txs: Vec<(u64, Option<B256>)> = block
        .get("transactions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let i = u64::try_from(t.get("transactionIndex").and_then(hex_u128)?).ok()?;
            (i <= tx_index).then(|| (i, t.get("hash").and_then(|h| h.as_str()?.parse().ok())))
        })
        .collect();
    let applied = [SWAP, PANCAKE_SWAP, SYNC, MINT, BURN];
    let mut out = Vec::new();
    let mut log_index = 0u64;
    for ((index, hash), r) in txs.iter().zip(results) {
        for l in r.get("logs").and_then(Value::as_array).into_iter().flatten() {
            let Some(address) = l.get("address").and_then(|a| a.as_str()?.parse::<Address>().ok()) else { continue };
            let topics: Vec<B256> =
                l.get("topics").and_then(Value::as_array).into_iter().flatten().filter_map(|t| t.as_str()?.parse().ok()).collect();
            let Some(data) = l.get("data").and_then(Value::as_str).and_then(|d| alloy_primitives::hex::decode(d).ok()) else { continue };
            if !pools.contains(&address) || !topics.first().is_some_and(|t| applied.contains(t)) {
                continue;
            }
            out.push(RawLog {
                pending: false,
                removed: false,
                address,
                topics,
                data,
                block_number: number,
                transaction_hash: *hash,
                log_index: Some(log_index),
                transaction_index: Some(*index),
            });
            log_index += 1;
        }
    }
    out
}

/// Whether the replay's writes to `pools` in `block`, through `tx_index`,
/// differ from the chain's (R27).
pub fn replay_diverged(chain: &[RawLog], replay: &[RawLog], block: u64, tx_index: u64, pools: &[Address]) -> bool {
    let writes = |logs: &[RawLog]| {
        logs.iter()
            .filter(|l| {
                !l.removed
                    && l.block_number == Some(block)
                    && pools.contains(&l.address)
                    && l.transaction_index.is_some_and(|i| i <= tx_index)
            })
            .map(|l| (l.address, l.transaction_index, l.topics.first().copied(), l.data.clone()))
            .collect::<Vec<_>>()
    };
    writes(chain) != writes(replay)
}

/// Whether a provider refused a log query for returning too many results
/// (BlockPI: "query exceeds max results 20000"; geth-style: "query returned
/// more than 10000 results"): a narrower range will do.
fn too_many_logs(error: &str) -> bool {
    error.contains("exceeds max results") || error.contains("returned more than")
}

/// The watched pools' logs over `from..=to`, in block order, `LOG_CHUNK`
/// blocks a query. A range with more logs than the provider returns at once is
/// halved until it fits: a failed run never advances the cursor, so one busy
/// stretch would otherwise stall the verdicts for good. Any other failure is
/// returned at once.
/// R37: and PoolManager's Swap and ModifyLiquidity for the v4 pools `v4_ids`,
/// by pool ID in topic 1. In chain order.
pub async fn get_logs(rpc: &dyn RpcTransport, pools: &BTreeSet<Address>, v4_ids: &[B256], from: u64, to: u64) -> Result<Vec<RawLog>, String> {
    let addresses: Vec<String> = pools.iter().map(|a| format!("{a:#x}")).collect();
    let topics: Vec<String> = [SWAP, PANCAKE_SWAP, SYNC, MINT, BURN].iter().map(|t| format!("{t:#x}")).collect();
    let mut out = Vec::new();
    for some in addresses.chunks(LOG_ADDRESSES) {
        out.extend(logs_of(rpc, &json!({"address": some, "topics": [topics]}), from, to).await?);
    }
    // In chain order, whichever query a log came back in.
    if addresses.len() > LOG_ADDRESSES {
        out.sort_by_key(|l| (l.block_number, l.transaction_index, l.log_index));
    }
    if !v4_ids.is_empty() {
        let topics0: Vec<String> = [V4_SWAP, MODIFY_LIQUIDITY].iter().map(|t| format!("{t:#x}")).collect();
        let ids: Vec<String> = v4_ids.iter().map(|i| format!("{i:#x}")).collect();
        out.extend(logs_of(rpc, &json!({"address": [format!("{POOL_MANAGER:#x}")], "topics": [topics0, ids]}), from, to).await?);
        out.sort_by_key(|l| (l.block_number, l.transaction_index, l.log_index));
    }
    Ok(out)
}

/// `filter`'s logs from `from` to `to`, a range too full for one query split
/// until it fits.
async fn logs_of(rpc: &dyn RpcTransport, filter: &Value, from: u64, to: u64) -> Result<Vec<RawLog>, String> {
    let mut out = Vec::new();
    // Ranges still to query, the next one last.
    let mut todo: Vec<(u64, u64)> = Vec::new();
    let mut start = to.saturating_add(1);
    while start > from {
        let first = start.saturating_sub(LOG_CHUNK).max(from);
        todo.push((first, start - 1));
        start = first;
    }
    while let Some((start, end)) = todo.pop() {
        let mut q = filter.clone();
        q["fromBlock"] = json!(format!("{start:#x}"));
        q["toBlock"] = json!(format!("{end:#x}"));
        let answer = rpc.call("eth_getLogs", json!([q])).await.map_err(|e| e.to_string());
        match answer {
            Ok(v) => out.extend(v.as_array().ok_or("eth_getLogs: not an array")?.iter().filter_map(|l| parse_log(l, false))),
            Err(e) if end > start && too_many_logs(&e) => {
                let mid = start + (end - start) / 2;
                todo.push((mid + 1, end));
                todo.push((start, mid));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

async fn block_object(rpc: &dyn RpcTransport, n: u64, full: bool) -> Option<Value> {
    rpc.call("eth_getBlockByNumber", json!([format!("{n:#x}"), full])).await.ok().filter(|v| !v.is_null())
}

/// The rival transaction: its effective priority fee per gas, and what it
/// called, to know our own send (R37).
struct RivalTx {
    priority: u128,
    to: Option<Address>,
    input: String,
}

async fn rival_tx(rpc: &dyn RpcTransport, r: &Point) -> Option<RivalTx> {
    let t = rpc.call("eth_getTransactionByHash", json!([r.tx])).await.ok()?;
    let b = block_object(rpc, r.block, false).await?;
    let base = hex_u128(b.get("baseFeePerGas")?)?;
    let priority = match (t.get("maxPriorityFeePerGas").and_then(hex_u128), t.get("maxFeePerGas").and_then(hex_u128)) {
        (Some(p), Some(m)) => p.min(m.saturating_sub(base)),
        _ => hex_u128(t.get("gasPrice")?)?.saturating_sub(base),
    };
    let to = t.get("to").and_then(Value::as_str).and_then(|a| a.parse().ok());
    let input = t.get("input").and_then(Value::as_str).unwrap_or_default().to_string();
    Some(RivalTx { priority, to, input })
}

/// The rival is this arm's own send: a call to `executor` with the arm's
/// calldata or one of its renewals'. Only the executor's own senders can run
/// it, and a sibling arm's send carries its own calldata.
pub fn is_own_send(arm: &Arm, executor: Address, to: Option<Address>, input: &str) -> bool {
    to == Some(executor)
        && std::iter::once(&arm.calldata).chain(arm.renewals.iter().map(|r| &r.calldata)).any(|c| c.eq_ignore_ascii_case(input))
}

/// R41: whether transaction `tx_index` was its block's last, from the block
/// as read (its `transactions`, hashes or objects); `None` without them.
pub fn closes_block(tx_index: u64, block: &Value) -> Option<bool> {
    let n = block.get("transactions")?.as_array()?.len() as u64;
    Some(tx_index + 1 == n)
}

/// Whether transaction `tx_index` of `block` was its flashblock's last, from
/// the ledger; `None` when the ledger does not place it.
pub fn closes_flashblock(fbs: &[FlashblockSeen], block: u64, tx_index: u64) -> Option<bool> {
    fbs.iter().filter(|f| f.block == block).find_map(|f| {
        let first = u64::from(f.first_tx?);
        let end = first + u64::from(f.tx_count);
        (tx_index >= first && tx_index < end).then_some(tx_index + 1 == end)
    })
}

/// The flashblock that added `tx_index` to `block`, from the ledger.
fn locate(fbs: &[FlashblockSeen], block: u64, tx_index: u64) -> Option<u32> {
    fbs.iter()
        .filter(|f| f.block == block)
        .find(|f| {
            f.first_tx
                .is_some_and(|first| tx_index >= u64::from(first) && tx_index < u64::from(first) + u64::from(f.tx_count))
        })
        .map(|f| f.index)
}

/// WETH in USD from the deep Uniswap WETH/USDC pool's price at `head`.
async fn weth_usd(reads: &ChainReads, head: u64) -> Option<f64> {
    let pool: Address = "0xd0b53D9277642d899DF5C87A3966A349A798F224".parse().ok()?;
    let w = reads.storage_at(pool, U256::zero(), head).await.ok()?;
    let sqrt = (w & price_mask()).as_u128() as f64 / 2f64.powi(96);
    Some(sqrt * sqrt * 1e12)
}

/// One UTC day's figures for one bid fraction.
#[derive(Debug, Default, Serialize)]
pub struct DayF {
    pub fires: u64,
    pub wins_optimistic: u64,
    pub wins_pessimistic: u64,
    pub net_usd_optimistic: f64,
    pub net_usd_pessimistic: f64,
    /// Fires that would have landed and reverted: their fee is a cost.
    pub included_reverts: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    /// By UTC day, then bid fraction per mille.
    pub days: BTreeMap<String, BTreeMap<u32, DayF>>,
    pub arms_judged: u64,
    /// Arms that never fired: their trigger never met in the window, or met
    /// with the other pool outside its band. Rung steps against band widths.
    pub unfired_trigger_unmet: u64,
    pub unfired_band_missed: u64,
    pub simulated: u64,
    pub sim_agreed: u64,
    /// R37: by UTC day, at the arms' own bids, the ones armed-live sends.
    pub own: BTreeMap<String, DayF>,
    /// R38: by UTC day, at the other rule's bids, on the same fires.
    pub alt: BTreeMap<String, DayF>,
    /// R38: by UTC day, at a 1-wei bid: the fires' worth without a contest.
    pub base: BTreeMap<String, DayF>,
    /// R37: fires the arm's own send took: armed-live's landings.
    pub ours: u64,
    /// R40.1: by UTC day, what `LeanExecutor3` would have done at each fire.
    /// Empty but in the sized lane's summary.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sized_days: BTreeMap<String, SizedDay>,
    /// R40.1: the sized lane's verdicts, summarised on their own (gate C).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sized: Option<Box<Summary>>,
    /// P0-6: by tier group (`ordinary`, `tiers[k]`), then floor in bps of the
    /// trigger's liquidity at the threshold: what the floor would have done
    /// to the fires, at the arms' own bids. Empty but in the sized lane's.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub trigger_floor: BTreeMap<String, BTreeMap<u32, FloorTally>>,
}

/// P0-6: one floor on one tier group's fires.
#[derive(Debug, Default, Serialize)]
pub struct FloorTally {
    /// Unshadowed fires whose trigger liquidity was rebuilt.
    pub fires: u64,
    /// Fires under the floor: the arm would not have fired there.
    pub removed: u64,
    /// Removed fires whose own bid landed (optimistic), priced: ones that
    /// would have exited early, the `NoTrade`s the floor prevents, and ones
    /// that would have traded, the wins it gives up.
    pub removed_no_trades: u64,
    pub removed_trades: u64,
    /// What the removed fires netted where their own bid landed, in USD: the
    /// floor gives this up. Negative: it saves that much.
    pub removed_net_usd_optimistic: f64,
    pub removed_net_usd_pessimistic: f64,
    /// Removed fires that would have fired again later in their window, and
    /// those refires' net at the own bid were they all to land: an upper
    /// bound, their landing not judged.
    pub refires: u64,
    pub refire_net_usd_bound: f64,
}

/// R40.1: one UTC day of the sized lane's fires.
#[derive(Debug, Default, Serialize)]
pub struct SizedDay {
    pub fires: u64,
    /// By `SizedVerdict::outcome`: traded, capped, truncated, early exits.
    pub outcomes: BTreeMap<String, u64>,
    /// What a walk with no cap, and one of 64 steps, would have added, in
    /// dollars: USDC at 1:1, WETH at the verdict's price.
    pub beyond_cap_usd: f64,
    pub beyond_steps_usd: f64,
    /// Fires the book's ladder ended before the walk did.
    pub ladder_end: u64,
    pub simulated: u64,
    pub sim_agreed: u64,
}

/// The bid curve so far, from every verdict file in `dir`, and the sized
/// lane's beside it (R40.1). Reads files only.
pub fn summary(dir: &Path) -> Result<Summary, String> {
    let mut s = summary_of(dir, "armed-verdicts-")?;
    let sized = summary_of(dir, "armed-sized-verdicts-")?;
    s.sized = (sized.arms_judged > 0).then(|| Box::new(sized));
    Ok(s)
}

/// P0-6: one fire, `v`, counted into its tier group's floors.
fn floor_tally(by_floor: &mut BTreeMap<u32, FloorTally>, v: &Verdict, tf: &TriggerFloorVerdict, usd_of: &dyn Fn(&Option<String>) -> f64) {
    let outcome = v.sized.as_ref().map(|z| z.outcome.starts_with("early_exit"));
    for bps in TRIGGER_FLOORS_BPS {
        let t = by_floor.entry(bps).or_default();
        t.fires += 1;
        let Some(r) = tf.removed.iter().find(|r| r.floor_bps == bps) else { continue };
        t.removed += 1;
        if let Some(own) = &v.own {
            if own.landing.optimistic {
                t.removed_no_trades += u64::from(outcome == Some(true));
                t.removed_trades += u64::from(outcome == Some(false));
                t.removed_net_usd_optimistic += usd_of(&own.net_wei);
            }
            if own.landing.pessimistic {
                t.removed_net_usd_pessimistic += usd_of(&own.net_wei);
            }
        }
        if r.refire.is_some() {
            t.refires += 1;
            t.refire_net_usd_bound += usd_of(&r.refire_net_wei);
        }
    }
}

/// One lane's verdict files in `dir`, by their name's prefix.
fn summary_of(dir: &Path, prefix: &str) -> Result<Summary, String> {
    let mut s = Summary::default();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(prefix) && n.ends_with(".jsonl"))
        })
        .collect();
    files.sort();
    for f in files {
        let day = f.file_stem().and_then(|n| n.to_str()).map(|n| n.trim_start_matches(prefix).to_string()).unwrap_or_default();
        for line in std::fs::read_to_string(&f).map_err(|e| e.to_string())?.lines() {
            let Ok(v) = serde_json::from_str::<Verdict>(line) else { continue };
            s.arms_judged += 1;
            match (v.fired, v.trigger_met) {
                (false, Some(false)) => s.unfired_trigger_unmet += 1,
                (false, Some(true)) => s.unfired_band_missed += 1,
                _ => {}
            }
            if let Some(sim) = &v.sim {
                s.simulated += 1;
                s.sim_agreed += u64::from(sim.agrees);
            }
            if !v.fired || v.shadowed {
                continue;
            }
            let reverts = v.quote_error.as_deref().is_some_and(|e| e.contains("revert"));
            let usd_of = |net: &Option<String>| net.as_deref().and_then(|n| n.parse::<f64>().ok()).map_or(0.0, |n| n / 1e18 * v.weth_usd);
            s.ours += u64::from(v.ours);
            if let Some(z) = &v.sized {
                // In the start token's units.
                // P1-3: another start token's at its arm's rate.
                let rate = v.start_per_eth.as_ref().and_then(|[n, d]| Some((U256::from_dec_str(n).ok()?, U256::from_dec_str(d).ok()?)));
                let usd = |units: &str| {
                    if other_start(v.start) {
                        let wei = U256::from_dec_str(units).ok().zip(rate).map(|(u, r)| super::threshold::to_wei(u, r));
                        return wei.map_or(0.0, |w| w.low_u128() as f64 / 1e18 * v.weth_usd);
                    }
                    let units = units.parse::<f64>().unwrap_or(0.0);
                    if v.start == Some(apex_exec::lean2::USDC) { units / 1e6 } else { units / 1e18 * v.weth_usd }
                };
                let d = s.sized_days.entry(day.clone()).or_default();
                d.fires += 1;
                *d.outcomes.entry(z.outcome.clone()).or_default() += 1;
                d.beyond_cap_usd += usd(&z.beyond_cap);
                d.beyond_steps_usd += usd(&z.beyond_steps);
                d.ladder_end += u64::from(z.ladder_end);
                if let Some(sim) = &v.sim {
                    d.simulated += 1;
                    d.sim_agreed += u64::from(sim.agrees);
                }
            }
            if let Some(tf) = &v.trigger_floor {
                floor_tally(s.trigger_floor.entry(super::calibration::TierGroup::of(v.rung).key()).or_default(), &v, tf, &usd_of);
            }
            for (judged, by_day) in [(&v.own, &mut s.own), (&v.alt, &mut s.alt), (&v.base, &mut s.base)] {
                let Some(o) = judged else { continue };
                let d = by_day.entry(day.clone()).or_default();
                d.fires += 1;
                if o.landing.optimistic {
                    d.wins_optimistic += 1;
                    d.net_usd_optimistic += usd_of(&o.net_wei);
                    d.included_reverts += u64::from(reverts);
                }
                if o.landing.pessimistic {
                    d.wins_pessimistic += 1;
                    d.net_usd_pessimistic += usd_of(&o.net_wei);
                }
            }
            for p in &v.per_f {
                let d = s.days.entry(day.clone()).or_default().entry(p.f_permille).or_default();
                d.fires += 1;
                let usd = usd_of(&p.net_wei);
                if p.landing.optimistic {
                    d.wins_optimistic += 1;
                    d.net_usd_optimistic += usd;
                    d.included_reverts += u64::from(reverts);
                }
                if p.landing.pessimistic {
                    d.wins_pessimistic += 1;
                    d.net_usd_pessimistic += usd;
                }
            }
        }
    }
    Ok(s)
}
