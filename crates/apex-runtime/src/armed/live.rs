//! The armed lane's live worker (Task 8.5 R36): each arm the engine writes
//! becomes a validity transaction from its slot's own sender.
//!
//! **Before a send.** The worker checks five things:
//! - the lane is ready, and heads keep the configured cadence: before Denim,
//!   the median of their arrival intervals; under Denim (R41), the chain's
//!   own cadence from `timestampMs` and a newest head no older than
//!   `max_head_lag_ms`;
//! - the owner's stops, read on the last head: the executor's circuit is
//!   closed and still lets the sender trade;
//! - no kill file exists;
//! - the ledger holds no halt;
//! - the arm's worst case fits both the sender's balance and the day's
//!   budget, with everything still pending counted at its own worst case
//!   (R43: a spike tier's arm may hold a `NoTrade`'s cost of the budget
//!   instead, `armed.sized.reserve`; its sender still holds the whole worst
//!   case);
//! - P0-5: a sized arm's sender is one of the first its tier group's
//!   realised evidence allows ([`super::calibration`]): one until the group
//!   has earned more, none once it is stopped, one while the evidence is
//!   missing or stale.
//!
//! **Write-ahead.** The submission is synced to the ledger before a byte is
//! sent. An answer is the endpoint's word on that one hash: an acceptance or
//! a silence leaves it pending, and a refusal ends it alone.
//!
//! **Together.** A batch's sends go out as each is written down, none waiting
//! on another's answer, and one head read bounds them all (R53).
//!
//! **The rate (P1-4).** Every send is held to `armed.live.send_rate_per_s`
//! in any second, one limit for both lanes ([`super::rate`]). A send the rate
//! holds is kept, not dropped: its slot waits, a spike tier's ahead of the
//! rest and otherwise in the order held, and goes on a later head or batch,
//! checked again as its arm then stands. An arm whose window runs out while
//! it waits, or that another replaces on its slot, never went, and is
//! skipped as `rate`. A 429 holds every send for a second and puts the
//! refused one back in line.
//!
//! **Replacement.** A refused replacement is re-signed at an eighth more, at
//! most twice and never over the cap, and the transaction it would have
//! replaced stays tracked. A refusal for a used nonce is a landing to look
//! for, not a reason to send again.
//!
//! **The block bound.** It is taken from the freshest head at submission, and
//! never runs past the arm's own window: the calldata's deadline covers that
//! window and no more, and past it the executor reverts.
//!
//! **After a send.** Once a head passes a pending transaction's bound, the
//! sender's nonce says what came of it:
//! - unmoved, it can no longer land, and expires;
//! - one past, one of ours landed, and its receipt is the account;
//! - anything else trips the lane until an operator resets it.
//!
//! A landing that spends the day's budget halts the lane for the day. The
//! boot sends nothing until the reopened ledger's pending transactions are
//! settled this way.

use super::calibration::{Calibration, TierGroup};
use super::lines::{Arm, ArmedLine};
use super::live_ledger::{nonce_views, Halt, LiveLedger, LiveRecord, LiveState, PendingTx};
use super::predicate::{self, Op, Predicate};
use super::rate::SendLimiter;
use crate::canary::chain::read_receipt;
use crate::denim::{HeadWindow, ReadClock};
use crate::live::frontier::WETH;
use crate::sign::{Eip1559Tx, LaneKey};
use alloy_primitives::{Address, B256};
use apex_chain::base::send::SendAnswer;
use apex_chain::base::validity::ValiditySubmitter;
use ethers_core::types::U256;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tracing::{error, info, warn};

/// How long a sender's balance is trusted without a landing in between.
const BALANCE_TTL_MS: u64 = 60_000;
/// Re-signings after a refused replacement, each at an eighth more.
const MAX_BUMPS: usize = 2;
/// Head intervals the cadence guard takes the median of.
const CADENCE_SAMPLES: usize = 20;
/// P0-5: how often the calibration file is read again.
const CALIBRATION_READ_MS: u64 = 60_000;
const DAY_MS: u64 = 86_400_000;

#[async_trait::async_trait]
pub trait ValiditySend: Send + Sync {
    async fn send(&self, raw: &[u8], validity: &Value) -> SendAnswer;
}

#[async_trait::async_trait]
impl ValiditySend for ValiditySubmitter {
    async fn send(&self, raw: &[u8], validity: &Value) -> SendAnswer {
        Self::send(self, raw, validity).await
    }
}

/// What the worker reads from the chain.
#[async_trait::async_trait]
pub trait LiveChain: Send + Sync {
    async fn head(&self) -> Result<u64, String>;
    async fn nonce(&self, a: Address) -> Result<u64, String>;
    /// The nonce as of `block`'s end. A node without that block errs, which
    /// is what settlement wants from one behind the head.
    async fn nonce_at(&self, a: Address, block: u64) -> Result<u64, String>;
    async fn balance(&self, a: Address) -> Result<u128, String>;
    async fn receipt(&self, tx: B256) -> Result<Option<Value>, String>;
    /// The owner's stops on `executor` as of `block`, one answer per sender.
    async fn stops(&self, executor: Address, senders: &[Address], block: u64) -> Result<Stops, String>;
}

/// The owner's two stops on the executor: its circuit, and which senders it
/// lets trade (in the order asked).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stops {
    pub circuit_open: bool,
    pub allowed: Vec<bool>,
}

/// The caps the worker holds every submission to, all in wei.
#[derive(Clone, Debug)]
pub struct LivePolicy {
    /// The day's loss budget: realised losses and pending worst cases share it.
    pub budget_wei: u128,
    pub max_priority_wei_per_gas: u128,
    pub max_size_wei: U256,
    /// R37: the largest USDC arm sent, in USDC's units.
    pub max_size_usdc: U256,
    /// A bound on one transaction's L1 data fee.
    pub l1_fee_bound_wei: u128,
    /// Left in every sender after its worst case.
    pub sender_reserve_wei: u128,
    pub window_blocks: u64,
    /// The block time windows are counted in. Sends stop while heads arrive
    /// more than half of it faster or slower.
    pub block_time_ms: u64,
    /// While this file exists, nothing new is sent.
    pub kill_file: PathBuf,
    /// R41: the Denim regime: the guard is the chain's cadence from
    /// `timestampMs` and the newest head's lag, not arrival intervals.
    pub denim: bool,
    /// R41: under Denim, the oldest the newest head's stamp may be at a send.
    pub max_head_lag_ms: u64,
    /// R41: the owner's stops are read at most this often; 0 is every head.
    pub head_reads_every_ms: u64,
    /// R43: the sized lane's senders by tier. With tiers, a sized arm is sent
    /// only from its own tier's senders, at most at its tier's cap and size.
    pub senders: super::sized::Senders,
    /// R43: what a pending spike arm holds of the budget.
    pub reserve: super::sized::Reserve,
    /// P0-5: the sized lane's gate. None: R39's lane, which has none.
    pub calibration: Option<CalibrationGate>,
    /// P0-3: the validity pool's floor (`armed.validity_floor_wei_per_gas`):
    /// an arm whose priority is under it is skipped as `floor`. The pool
    /// evicts it without a word (R54), so it would hold its sender for
    /// nothing. 0: none.
    pub validity_floor_wei_per_gas: u128,
    /// P1-4: the send rate (`armed.live.send_rate_per_s`): one limiter,
    /// shared by every worker that sends to the sequencer.
    pub send_rate: Arc<SendLimiter>,
}

/// P0-5: the calibration file the worker gates the sized lane's senders on,
/// the oldest it is trusted at, and the worker's own ledger: a file whose
/// evidence was read from another is taken as none.
#[derive(Clone, Debug)]
pub struct CalibrationGate {
    pub file: PathBuf,
    pub max_age_ms: u64,
    pub ledger: PathBuf,
    /// `armed.sized.calibration.bootstrap_fires`: 0, no bootstrap.
    pub bootstrap_fires: u64,
}

/// P0-5: the calibration as last read, and what it allowed each group.
#[derive(Default)]
struct GateCache {
    read_ms: Option<u64>,
    calibration: Option<Calibration>,
    allowed: BTreeMap<TierGroup, Option<usize>>,
}

pub struct ArmedLive {
    keys: Vec<LaneKey>,
    chain: Arc<dyn LiveChain>,
    submit: Arc<dyn ValiditySend>,
    ledger: LiveLedger,
    policy: LivePolicy,
    executor: Address,
    recipient: Address,
    chain_id: u64,
    ready: AtomicBool,
    /// One submission or settlement at a time: each is judged against every
    /// record made before it.
    turn: tokio::sync::Mutex<()>,
    inner: Mutex<Inner>,
    gate: Mutex<GateCache>,
}

struct Inner {
    /// The reopened ledger's records, until `begin` replays them.
    boot: Vec<LiveRecord>,
    /// `begin` has replayed the ledger and read every nonce.
    begun: bool,
    state: LiveState,
    /// Each sender's next nonce, as the chain last said.
    nonces: BTreeMap<Address, u64>,
    /// Each sender's balance as last read.
    balances: BTreeMap<Address, Balance>,
    /// Each slot's arm, as last armed or renewed.
    arms: BTreeMap<u16, Arm>,
    /// The owner's stops, and when they were read.
    stops: Option<(Stops, u64)>,
    /// The last head and when it was seen, and the per-block intervals before it.
    last_head: Option<(u64, u64)>,
    intervals: VecDeque<u64>,
    /// R41: the last twenty heads' stamps, for the Denim guard.
    window: HeadWindow,
    /// R41: when the stops are next read, and how often they have been.
    stops_clock: ReadClock,
    stops_reads: u64,
    /// What this process has recorded since boot.
    counts: Counts,
    /// Each landing's cost, by sender, over the last day.
    spends: VecDeque<(u64, Address, u128)>,
    /// P1-4: the slots whose arm the send rate holds, in the order they go.
    held: Vec<Held>,
    held_seq: u64,
    /// P1-4: the newest base fee, for a held send a head lets go.
    base_fee_wei: u128,
}

/// P1-4: a slot whose arm waits for the send rate.
#[derive(Clone, Copy, Debug)]
struct Held {
    slot: u16,
    arm_id: u64,
    /// A spike tier's arm (R43) goes ahead of the rest: it stands for the
    /// moves that carry the value.
    spike: bool,
    seq: u64,
}

struct Balance {
    wei: u128,
    read_ms: u64,
    /// A landing has spent from it since.
    stale: bool,
}

#[derive(Default)]
struct Counts {
    submitted: u64,
    accepted: u64,
    refused: u64,
    silent: u64,
    skipped: BTreeMap<String, u64>,
    landed: u64,
    won: u64,
    gross_wei: u128,
    cost_wei: u128,
    /// P1-4: sends the rate held for later, and the endpoint's 429s.
    held: u64,
    rate_refused: u64,
    /// P1-3: what landings paid in each start token but WETH, in its units.
    paid_start: BTreeMap<Address, U256>,
}

impl Inner {
    fn count(&mut self, record: &LiveRecord) {
        let c = &mut self.counts;
        match record {
            LiveRecord::Submitting { .. } => c.submitted += 1,
            LiveRecord::Answered { accepted: Some(true), .. } => c.accepted += 1,
            LiveRecord::Answered { accepted: Some(false), .. } => c.refused += 1,
            LiveRecord::Answered { accepted: None, .. } => c.silent += 1,
            LiveRecord::Skipped { reason, .. } => *c.skipped.entry(reason.clone()).or_default() += 1,
            LiveRecord::Landed { sender, gross_wei, paid_wei, cost_wei, at_ms, paid_start, start, .. } => {
                c.landed += 1;
                c.won += u64::from(*paid_wei > 0 || paid_start.as_deref().is_some_and(|p| p != "0"));
                if let (Some(token), Some(paid)) = (start, paid_start.as_deref().and_then(|p| U256::from_dec_str(p).ok())) {
                    let held = c.paid_start.entry(*token).or_default();
                    *held = held.saturating_add(paid);
                }
                c.gross_wei = c.gross_wei.saturating_add(*gross_wei);
                c.cost_wei = c.cost_wei.saturating_add(*cost_wei);
                self.spends.push_back((*at_ms, *sender, *cost_wei));
            }
            _ => {}
        }
    }
}

/// Armed-live in the run's report (R36).
#[derive(Clone, Debug, Serialize)]
pub struct LiveReport {
    pub submitted: u64,
    pub accepted: u64,
    pub refused: u64,
    pub silent: u64,
    pub skipped: BTreeMap<String, u64>,
    pub landed: u64,
    /// Landings that paid the recipient.
    pub won: u64,
    pub gross_wei: String,
    pub cost_wei: String,
    pub net_today_wei: String,
    /// Decision 4: the day's losses, which the budget counts.
    pub loss_today_wei: String,
    pub reserved_wei: String,
    pub budget_wei: String,
    pub halted: Option<String>,
    pub cadence_ms_measured: Option<u64>,
    pub cadence_ms_configured: u64,
    /// R41: the chain's cadence over the last twenty stamped heads.
    pub chain_cadence_ms: Option<u64>,
    /// R41: the newest head's age by its stamp, as of the report.
    pub head_lag_ms: Option<u64>,
    /// R41: head numbers never seen, and heads without `timestampMs`.
    pub head_skips: u64,
    pub heads_without_ms: u64,
    /// R41: how often the owner's stops have been read since boot.
    pub stops_reads: u64,
    /// The furthest pending bound past the last head.
    pub expiry_horizon_blocks: Option<u64>,
    pub senders: Vec<SenderReport>,
    /// P0-5: the senders each tier group's evidence allowed at its last
    /// send; `null`, all it is given. Empty for R39's lane.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub calibration: BTreeMap<String, Option<usize>>,
    /// P1-4: the sends a second both lanes are held to; 0 is no limit.
    pub send_rate_per_s: u32,
    /// P1-4: sends the rate held for a later head or batch (`skipped.rate`
    /// counts those that never went), and the slots held now.
    pub held: u64,
    pub held_now: usize,
    /// P1-4: this worker's sends the endpoint refused as too many (429).
    pub rate_refused: u64,
    /// P1-3: what landings since boot paid in each start token but WETH, in
    /// its own units: the profit the recipient holds in it until it is
    /// converted off chain.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub paid_by_start: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SenderReport {
    pub address: Address,
    /// As last read; none before the first.
    pub balance_wei: Option<String>,
    pub nonce: Option<u64>,
    /// The largest worst case pending at the sender.
    pub worst_case_wei: String,
    /// The balance over the last day's landing costs; none with no spend.
    pub days_left: Option<f64>,
}

impl std::fmt::Debug for ArmedLive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArmedLive")
            .field("senders", &self.keys.iter().map(LaneKey::address).collect::<Vec<_>>())
            .field("executor", &self.executor)
            .field("recipient", &self.recipient)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

/// An arm's fields, read for sending.
/// R53: one arm's send, checked and priced: what it is signed from, and
/// re-signed from if refused as an underpriced replacement.
struct Attempt {
    arm_id: u64,
    slot: usize,
    /// The arm's own slot, as P1-4 holds it.
    sender_slot: u16,
    sender: Address,
    read: Readable,
    /// The batch's head, and the block bound taken from it.
    head: u64,
    to_block: u64,
    validity: Value,
    nonce: u64,
    gas_limit: u64,
    /// The most it may bid a gas.
    cap: u128,
    priority: u128,
    max_fee: u128,
    /// The gas it holds of the day's budget.
    reserved_gas: u64,
    /// Re-signings so far.
    bump: usize,
}

/// R53: an attempt signed, written down, and on its way.
struct InFlight {
    attempt: Attempt,
    tx: B256,
    send: tokio::task::JoinHandle<SendAnswer>,
}

struct Readable {
    pools: Vec<Address>,
    size: U256,
    /// R37: the start token when not WETH.
    start: Option<Address>,
    /// Decision 4: its rate, carried to the landing.
    start_per_eth: Option<[String; 2]>,
    bid: u128,
    data: Vec<u8>,
}

/// What the chain said of a sender: its nonce, and the receipt of whichever
/// of our transactions used the nonce before it.
struct NonceRead {
    nonce: u64,
    landed: Option<(B256, Value)>,
    /// A receipt read failed, so "none of ours" is not known.
    unsure: bool,
}

impl ArmedLive {
    /// `records` are the reopened ledger's; `keys[slot]` sends slot `slot`'s
    /// arms. Nothing is sent before `begin`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        keys: Vec<LaneKey>,
        chain: Arc<dyn LiveChain>,
        submit: Arc<dyn ValiditySend>,
        ledger: LiveLedger,
        records: Vec<LiveRecord>,
        policy: LivePolicy,
        executor: Address,
        recipient: Address,
        chain_id: u64,
    ) -> Self {
        let inner = Inner {
            boot: records,
            begun: false,
            state: LiveState::new(0),
            nonces: BTreeMap::new(),
            balances: BTreeMap::new(),
            arms: BTreeMap::new(),
            stops: None,
            last_head: None,
            intervals: VecDeque::with_capacity(CADENCE_SAMPLES),
            window: HeadWindow::new(),
            stops_clock: ReadClock::new(policy.head_reads_every_ms),
            stops_reads: 0,
            counts: Counts::default(),
            spends: VecDeque::new(),
            held: Vec::new(),
            held_seq: 0,
            base_fee_wei: 0,
        };
        Self {
            keys,
            chain,
            submit,
            ledger,
            policy,
            executor,
            recipient,
            chain_id,
            ready: AtomicBool::new(false),
            turn: tokio::sync::Mutex::new(()),
            inner: Mutex::new(inner),
            gate: Mutex::new(GateCache::default()),
        }
    }

    /// Begun, and every transaction the reopened ledger left pending is
    /// settled. A halt stops sends on its own.
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Once, at boot: replay the reopened ledger as of `now_ms` and read every
    /// sender's nonce. A sender with nothing pending must be where the ledger
    /// left it; a pending one is settled by the heads past its bound.
    pub async fn begin(&self, now_ms: u64) -> Result<(), String> {
        let _turn = self.turn.lock().await;
        let mut nonces = BTreeMap::new();
        for key in &self.keys {
            let sender = key.address();
            let nonce = self.chain.nonce(sender).await.map_err(|e| format!("the nonce of {sender:#x}: {e}"))?;
            nonces.insert(sender, nonce);
        }
        let views = {
            let mut inner = self.inner();
            let boot = std::mem::take(&mut inner.boot);
            inner.state = LiveState::from_records(&boot, now_ms, self.policy.budget_wei);
            inner.nonces = nonces;
            inner.begun = true;
            nonce_views(&boot)
        };
        for (sender, view) in views {
            let (chain, pending) = {
                let inner = self.inner();
                (inner.nonces.get(&sender).copied(), inner.state.pending.keys().any(|(s, _)| *s == sender))
            };
            if let Some(chain) = chain.filter(|c| !pending && *c != view) {
                self.trip(sender, format!("the nonce is {chain}, and the ledger left it at {view}"), now_ms);
            }
        }
        self.check_ready();
        Ok(())
    }

    /// The ledger's state as of `now_ms`.
    pub fn state(&self, now_ms: u64) -> LiveState {
        let mut inner = self.inner();
        inner.state.roll(now_ms);
        inner.state.clone()
    }

    /// The median per-block interval of the last twenty heads, once there are
    /// twenty.
    pub fn cadence_ms(&self) -> Option<u64> {
        median(&self.inner().intervals)
    }

    /// What armed-live has done since boot, and where it stands, as of `now_ms`.
    pub fn report(&self, now_ms: u64) -> LiveReport {
        let mut inner = self.inner();
        inner.state.roll(now_ms);
        while inner.spends.front().is_some_and(|(at, _, _)| now_ms.saturating_sub(*at) > DAY_MS) {
            inner.spends.pop_front();
        }
        let inner = &*inner;
        let senders = self
            .keys
            .iter()
            .map(|key| {
                let address = key.address();
                let balance = inner.balances.get(&address).map(|b| b.wei);
                let spent: u128 = inner.spends.iter().filter(|(_, s, _)| *s == address).map(|(_, _, cost)| cost).sum();
                let worst = inner
                    .state
                    .pending
                    .iter()
                    .filter(|((s, _), _)| *s == address)
                    .flat_map(|(_, txs)| txs.iter().map(|t| t.worst_case_wei))
                    .max()
                    .unwrap_or(0);
                SenderReport {
                    address,
                    balance_wei: balance.map(|b| b.to_string()),
                    nonce: inner.nonces.get(&address).copied(),
                    worst_case_wei: worst.to_string(),
                    #[allow(clippy::cast_precision_loss)]
                    days_left: balance.filter(|_| spent > 0).map(|b| b as f64 / spent as f64),
                }
            })
            .collect();
        let horizon = inner.last_head.and_then(|(head, _)| {
            inner.state.pending.values().flatten().map(|t| t.to_block).max().map(|bound| bound.saturating_sub(head))
        });
        let c = &inner.counts;
        LiveReport {
            submitted: c.submitted,
            accepted: c.accepted,
            refused: c.refused,
            silent: c.silent,
            skipped: c.skipped.clone(),
            landed: c.landed,
            won: c.won,
            gross_wei: c.gross_wei.to_string(),
            cost_wei: c.cost_wei.to_string(),
            net_today_wei: inner.state.day_net.to_string(),
            loss_today_wei: inner.state.day_loss.to_string(),
            reserved_wei: inner.state.reserved_wei.to_string(),
            budget_wei: self.policy.budget_wei.to_string(),
            halted: inner.state.halted.as_ref().map(|h| match h {
                Halt::LossCap { day } => format!("the loss cap, for {day}"),
                Halt::Tripwire { sender, detail } => format!("the tripwire, on {sender:#x}: {detail}"),
            }),
            cadence_ms_measured: median(&inner.intervals),
            cadence_ms_configured: self.policy.block_time_ms,
            chain_cadence_ms: inner.window.chain_cadence_ms(),
            head_lag_ms: inner.window.head_lag_ms(now_ms),
            head_skips: inner.window.skips(),
            heads_without_ms: inner.window.without_ms(),
            stops_reads: inner.stops_reads,
            expiry_horizon_blocks: horizon,
            senders,
            calibration: self.gate().allowed.iter().map(|(g, n)| (g.key(), *n)).collect(),
            send_rate_per_s: self.policy.send_rate.per_s(),
            held: c.held,
            held_now: inner.held.len(),
            rate_refused: c.rate_refused,
            paid_by_start: c.paid_start.iter().map(|(t, u)| (format!("{t:#x}"), u.to_string())).collect(),
        }
    }

    /// Submit each arm and renewal, in order.
    ///
    /// R53: and send them together. Each goes out once it is written down,
    /// without waiting on the answers to the ones before it; the answers are
    /// then taken in the batch's order, and a refused replacement re-signed.
    /// Sent one by one, a batch of 16 renewals went out over about 0.4 s
    /// (2026-11-21). One head read bounds the whole batch.
    ///
    /// P1-4: what the send rate already holds goes first; a line goes behind
    /// it, or is held itself when the rate has no room.
    pub async fn on_lines(&self, lines: &[ArmedLine], base_fee_wei: u128, now_ms: u64) {
        let _turn = self.turn.lock().await;
        // R41: each send is judged at its own time: the head lag and the
        // stops' freshness of a send behind a slow one are as stale as they
        // then are, not as they were when the batch began.
        let started = std::time::Instant::now();
        let at = || now_ms.saturating_add(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        self.inner().base_fee_wei = base_fee_wei;
        let mut head = None;
        let mut flying = self.drain(base_fee_wei, &mut head, &at).await;
        for line in lines {
            let now = at();
            let current = {
                let mut inner = self.inner();
                match line {
                    ArmedLine::Arm(arm) => {
                        inner.arms.insert(arm.sender_slot, (**arm).clone());
                        Ok((**arm).clone())
                    }
                    ArmedLine::Renew { arm_id, to_block, deadline, calldata, .. } => {
                        match inner.arms.values_mut().find(|a| a.arm_id == *arm_id) {
                            Some(arm) => {
                                arm.to_block = *to_block;
                                if let Some(deadline) = deadline {
                                    arm.deadline = *deadline;
                                }
                                if let Some(calldata) = calldata {
                                    arm.calldata.clone_from(calldata);
                                }
                                Ok(arm.clone())
                            }
                            None => Err(*arm_id),
                        }
                    }
                }
            };
            let arm = match current {
                Ok(arm) => arm,
                // R42: an arm whose sender went to another arm: nothing to
                // re-sign. Written down, as 11,044 such renewals on
                // 2026-11-08 were not.
                Err(arm_id) => {
                    self.record(LiveRecord::Skipped { arm_id, sender: Address::ZERO, reason: "orphaned".into(), at_ms: now }, now);
                    continue;
                }
            };
            // P1-4: behind what the rate holds, or held itself.
            if !self.inner().held.is_empty() || !self.policy.send_rate.room(now) {
                self.hold(arm.sender_slot, arm.arm_id, now);
                continue;
            }
            if let Some(attempt) = self.check(&arm, base_fee_wei, &mut head, now, false).await {
                flying.extend(self.dispatch(attempt, now).await);
            }
        }
        flying.extend(self.drain(base_fee_wei, &mut head, &at).await);
        self.answer(flying, &at).await;
    }

    /// P1-4: the newest head's base fee, for the sends the rate holds until a
    /// later head.
    pub fn note_base_fee(&self, base_fee_wei: u128) {
        self.inner().base_fee_wei = base_fee_wei;
    }

    /// R53: each send's answer, in the order sent, and the re-signing a
    /// refused replacement calls for, until nothing is in flight.
    async fn answer(&self, mut flying: Vec<InFlight>, at: &impl Fn() -> u64) {
        while !flying.is_empty() {
            let mut again = Vec::new();
            for sent in flying {
                // A send whose task ended without an answer may have been sent.
                let answer = sent.send.await.unwrap_or_else(|e| SendAnswer::Silent(format!("the send ended unanswered: {e}")));
                let now = at();
                if let Some(next) = self.conclude(sent.attempt, sent.tx, &answer, now).await {
                    again.extend(self.dispatch(next, now).await);
                }
            }
            flying = again;
        }
    }

    /// P1-4: the held slots, first first, while the rate has room, each
    /// checked again as its arm now stands. An arm its slot no longer
    /// carries never went, and is skipped as `rate`.
    async fn drain(&self, base_fee_wei: u128, head: &mut Option<u64>, at: &impl Fn() -> u64) -> Vec<InFlight> {
        let mut flying = Vec::new();
        loop {
            let now = at();
            if !self.policy.send_rate.room(now) {
                break;
            }
            let (held, arm) = {
                let mut inner = self.inner();
                if inner.held.is_empty() {
                    break;
                }
                let held = inner.held.remove(0);
                let arm = inner.arms.get(&held.slot).filter(|a| a.arm_id == held.arm_id).cloned();
                (held, arm)
            };
            let Some(arm) = arm else {
                self.record(LiveRecord::Skipped { arm_id: held.arm_id, sender: self.sender_of(held.slot), reason: "rate".into(), at_ms: now }, now);
                continue;
            };
            if let Some(attempt) = self.check(&arm, base_fee_wei, head, now, true).await {
                flying.extend(self.dispatch(attempt, now).await);
            }
        }
        flying
    }

    /// P1-4: `arm_id` on `slot` waits for the rate: at the back of its class,
    /// or where the slot already waits. An arm it replaces there never went,
    /// and is skipped as `rate`.
    fn hold(&self, slot: u16, arm_id: u64, now_ms: u64) {
        let replaced = {
            let mut guard = self.inner();
            let inner = &mut *guard;
            let spike = inner.arms.get(&slot).and_then(|a| a.sized.as_ref()).is_some_and(|s| self.policy.senders.spike(s.tier).is_some());
            let replaced = match inner.held.iter_mut().find(|h| h.slot == slot) {
                Some(h) if h.arm_id == arm_id => None,
                Some(h) => {
                    let old = h.arm_id;
                    (h.arm_id, h.spike) = (arm_id, spike);
                    inner.counts.held += 1;
                    Some(old)
                }
                None => {
                    inner.held.push(Held { slot, arm_id, spike, seq: inner.held_seq });
                    inner.held_seq += 1;
                    inner.counts.held += 1;
                    None
                }
            };
            inner.held.sort_by_key(|h| (!h.spike, h.seq));
            replaced
        };
        if let Some(old) = replaced {
            self.record(LiveRecord::Skipped { arm_id: old, sender: self.sender_of(slot), reason: "rate".into(), at_ms: now_ms }, now_ms);
        }
    }

    /// P1-4: `slot`'s arm `arm_id` went: the slot waits no more. An earlier
    /// arm held there never went, and is skipped as `rate`.
    fn sent_held(&self, slot: u16, arm_id: u64, now_ms: u64) {
        let replaced = {
            let mut inner = self.inner();
            inner.held.iter().position(|h| h.slot == slot).map(|i| inner.held.remove(i)).filter(|h| h.arm_id != arm_id)
        };
        if let Some(old) = replaced {
            self.record(LiveRecord::Skipped { arm_id: old.arm_id, sender: self.sender_of(slot), reason: "rate".into(), at_ms: now_ms }, now_ms);
        }
    }

    /// `slot`'s sender, or none for a slot with no key.
    fn sender_of(&self, slot: u16) -> Address {
        self.keys.get(usize::from(slot)).map_or(Address::ZERO, LaneKey::address)
    }

    /// A new head: the cadence it shows, then every sender with a pending
    /// transaction whose bound it has passed. The nonces are read outside the
    /// turn, so submissions do not wait on them, and judged inside it against
    /// the state as it then is. `timestamp_ms` is the head's Denim stamp
    /// (R41); the owner's stops are read when their clock is due.
    pub async fn on_head(&self, head: u64, head_seen_ms: u64, timestamp_ms: Option<u64>, now_ms: u64) {
        let (due, read_stops) = {
            let mut inner = self.inner();
            inner.window.observe(head, timestamp_ms);
            match inner.last_head {
                Some((last, seen)) if head > last => {
                    if inner.intervals.len() == CADENCE_SAMPLES {
                        inner.intervals.pop_front();
                    }
                    inner.intervals.push_back(head_seen_ms.saturating_sub(seen) / (head - last));
                    inner.last_head = Some((head, head_seen_ms));
                }
                Some(_) => {}
                None => inner.last_head = Some((head, head_seen_ms)),
            }
            inner.state.roll(now_ms);
            let read_stops = inner.stops_clock.due(now_ms);
            inner.stops_reads += u64::from(read_stops);
            (due(&inner.state, head), read_stops)
        };
        if read_stops {
            let senders: Vec<Address> = self.keys.iter().map(LaneKey::address).collect();
            match self.chain.stops(self.executor, &senders, head.saturating_sub(1)).await {
                Ok(stops) if stops.allowed.len() == senders.len() => self.inner().stops = Some((stops, now_ms)),
                Ok(_) => warn!("armed live: the stops answered for the wrong number of senders"),
                Err(e) => warn!(error = %e, "armed live: the owner's stops did not read"),
            }
        }
        let mut reads = Vec::with_capacity(due.len());
        for sender in due {
            reads.push((sender, self.read_nonce(sender, head).await));
        }
        let _turn = self.turn.lock().await;
        for (sender, read) in reads {
            self.settle(sender, read, head, now_ms);
        }
        self.check_ready();
        // P1-4: and the sends the rate held, as far as it now lets them go.
        if !self.inner().held.is_empty() {
            let started = std::time::Instant::now();
            let at = || now_ms.saturating_add(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
            let base_fee_wei = self.inner().base_fee_wei;
            let flying = self.drain(base_fee_wei, &mut Some(head), &at).await;
            self.answer(flying, &at).await;
        }
    }

    /// One arm or renewal, checked and priced; `None` when it is not to be
    /// sent, with the reason written down. `head` is the batch's, read at
    /// its first send (R53). `waited`: the rate held it (P1-4), so a window
    /// that ran out is the rate's doing.
    async fn check(&self, arm: &Arm, base_fee_wei: u128, head: &mut Option<u64>, now_ms: u64, waited: bool) -> Option<Attempt> {
        if !self.ready() || !self.cadence_ok(now_ms) || self.policy.kill_file.exists() || self.state(now_ms).halted.is_some() {
            return None;
        }
        let allowed = self.stops_allow(now_ms)?;
        let slot = usize::from(arm.sender_slot);
        let Some(key) = self.keys.get(slot) else {
            return self.skip(arm.arm_id, Address::ZERO, "slot", now_ms);
        };
        let sender = key.address();
        if !allowed.get(slot).copied().unwrap_or(false) {
            return self.skip(arm.arm_id, sender, "revoked", now_ms);
        }
        // R37: only to the executor it was built for: another's calldata
        // reverts there, and pays its gas.
        if arm.executor != Some(self.executor) {
            return self.skip(arm.arm_id, sender, "executor", now_ms);
        }
        let Some(read) = readable(arm) else {
            return self.skip(arm.arm_id, sender, "unreadable", now_ms);
        };
        // With nothing to wait for, it would land in the next block.
        if arm.predicates.iter().all(is_bound) {
            return self.skip(arm.arm_id, sender, "unconditional", now_ms);
        }
        // R43: a sender is funded for one tier's cap, so a sized arm goes out
        // only from its own tier's senders, and under that tier's limits.
        let tier = arm.sized.as_ref().map(|s| s.tier);
        let spike = tier.and_then(|t| self.policy.senders.spike(t));
        if let Some(t) = tier.filter(|_| !self.policy.senders.tiers.is_empty()) {
            if !self.policy.senders.slots(t).contains(&slot) {
                return self.skip(arm.arm_id, sender, "tier", now_ms);
            }
        }
        // P0-5: and only from the first of its group's senders that the
        // group's realised evidence allows.
        if let Some(allowed) = tier.and_then(|t| self.calibration_allows(t, now_ms)) {
            let first = tier.map_or(0, |t| self.policy.senders.slots(t).start);
            if slot.saturating_sub(first) >= allowed {
                return self.skip(arm.arm_id, sender, "calibration", now_ms);
            }
        }
        // R37: a USDC arm's size is USDC's units, held to USDC's cap. R40.1: a
        // sized arm's plan clamps to its cap on chain, so its size is a
        // prediction; R43: what is held is the cap its plan carries. P1-3: an
        // arm in another start token is held to the wei cap at its own rate,
        // as the engine capped it; one without a readable rate is not sent.
        let rate = read.start_per_eth.as_ref().and_then(|[num, den]| Some((U256::from_dec_str(num).ok()?, U256::from_dec_str(den).ok()?)));
        let (cap_wei, cap_usdc) = match spike {
            Some(t) => (t.max_size_wei, t.max_size_usdc),
            None => (self.policy.max_size_wei.low_u128(), self.policy.max_size_usdc.low_u128()),
        };
        let Some(cap) = super::threshold::cap_in(read.start.unwrap_or(WETH), cap_wei, cap_usdc, rate) else {
            return self.skip(arm.arm_id, sender, "size", now_ms);
        };
        let held = match &arm.sized {
            Some(s) => match U256::from_dec_str(&s.cap) {
                Ok(plan_cap) => plan_cap,
                Err(_) => return self.skip(arm.arm_id, sender, "unreadable", now_ms),
            },
            None => read.size,
        };
        if held > cap {
            return self.skip(arm.arm_id, sender, "size", now_ms);
        }
        let head = match *head {
            Some(head) => head,
            None => match self.chain.head().await {
                Ok(read) => *head.insert(read),
                Err(e) => {
                    warn!(error = %e, "armed live: no head");
                    return self.skip(arm.arm_id, sender, "chain", now_ms);
                }
            },
        };
        let to_block = head.saturating_add(self.policy.window_blocks).min(arm.to_block);
        if to_block <= head {
            return self.skip(arm.arm_id, sender, if waited { "rate" } else { "expired" }, now_ms);
        }
        let Ok(validity) = serde_json::to_value(bounded(&arm.predicates, to_block)) else {
            return self.skip(arm.arm_id, sender, "unreadable", now_ms);
        };
        let nonce = self.inner().nonces[&sender];
        let cap = spike.map_or(self.policy.max_priority_wei_per_gas, |t| t.cap_wei_per_gas);
        let priority = read.bid.min(cap);
        // P0-3: the engines lift their bids to the floor; this is the last
        // word, for an arm made before it rose or under a lower cap here.
        if priority < self.policy.validity_floor_wei_per_gas {
            return self.skip(arm.arm_id, sender, "floor", now_ms);
        }
        let max_fee = base_fee_wei.saturating_mul(2).saturating_add(priority);
        // R43: the gas a pending arm holds of the day's budget. A fixed-size
        // arm can spend its whole limit on a trade that does not pay. A spike
        // tier's arm trades only above its floor, and holds what `reserve`
        // says; R43.1: an ordinary sized arm holds its whole limit, as it did
        // before the tiers.
        // R44: a NoTrade's gas is the route's own ([`Arm::no_trade_gas`]).
        let reserved_gas = if spike.is_some() { self.policy.reserve.gas(arm.no_trade_gas(), arm.gas_limit).min(arm.gas_limit) } else { arm.gas_limit };
        Some(Attempt {
            arm_id: arm.arm_id,
            slot,
            sender_slot: arm.sender_slot,
            sender,
            read,
            head,
            to_block,
            validity,
            nonce,
            gas_limit: arm.gas_limit,
            cap,
            priority,
            max_fee,
            reserved_gas,
            bump: 0,
        })
    }

    /// An attempt held to its sender's balance and the day's budget, then
    /// signed, recorded and sent: the send runs on its own while the batch
    /// goes on (R53).
    async fn dispatch(&self, attempt: Attempt, now_ms: u64) -> Option<InFlight> {
        let Some(key) = self.keys.get(attempt.slot) else {
            return self.skip(attempt.arm_id, Address::ZERO, "slot", now_ms);
        };
        let sender = attempt.sender;
        // The sender's balance is held to the whole limit: the protocol's rule.
        let worst = u128::from(attempt.gas_limit).saturating_mul(attempt.max_fee).saturating_add(self.policy.l1_fee_bound_wei);
        let reserved = u128::from(attempt.reserved_gas).saturating_mul(attempt.max_fee).saturating_add(self.policy.l1_fee_bound_wei);
        match self.balance(sender, now_ms).await {
            Ok(balance) if balance >= worst.saturating_add(self.policy.sender_reserve_wei) => {}
            Ok(_) => return self.skip(attempt.arm_id, sender, "balance", now_ms),
            Err(e) => {
                warn!(error = %e, %sender, "armed live: no balance");
                return self.skip(attempt.arm_id, sender, "chain", now_ms);
            }
        }
        if !self.admits(sender, attempt.nonce, reserved, now_ms) {
            return self.skip(attempt.arm_id, sender, "budget", now_ms);
        }
        // P1-4: last, so only a send that goes counts: one the rate holds
        // waits for a later head, as its arm then stands.
        if !self.policy.send_rate.take(now_ms) {
            self.hold(attempt.sender_slot, attempt.arm_id, now_ms);
            return None;
        }
        let tx = Eip1559Tx {
            chain_id: self.chain_id,
            nonce: attempt.nonce,
            max_priority_fee_per_gas: attempt.priority,
            max_fee_per_gas: attempt.max_fee,
            gas_limit: attempt.gas_limit,
            to: self.executor,
            data: attempt.read.data.clone(),
        };
        let Ok(signed) = key.sign_eip1559(&tx) else {
            return self.skip(attempt.arm_id, sender, "unsignable", now_ms);
        };
        let submitting = LiveRecord::Submitting {
            arm_id: attempt.arm_id,
            pools: attempt.read.pools.clone(),
            sender,
            nonce: attempt.nonce,
            tx: signed.hash,
            to_block: attempt.to_block,
            gas_limit: attempt.gas_limit,
            max_fee_per_gas: attempt.max_fee,
            max_priority_fee_per_gas: attempt.priority,
            worst_case_wei: reserved,
            at_ms: now_ms,
            start: attempt.read.start,
            start_per_eth: attempt.read.start_per_eth.clone(),
        };
        if let Err(e) = self.ledger.append(&submitting) {
            error!(error = %e, arm = attempt.arm_id, "armed live: the submission could not be recorded, so it was not sent");
            return None;
        }
        self.apply(&submitting, now_ms);
        self.sent_held(attempt.sender_slot, attempt.arm_id, now_ms);
        let submit = Arc::clone(&self.submit);
        let validity = attempt.validity.clone();
        let raw = signed.raw;
        let send = tokio::spawn(async move { submit.send(&raw, &validity).await });
        Some(InFlight { attempt, tx: signed.hash, send })
    }

    /// A send's answer, recorded: the attempt to re-sign at an eighth more
    /// when it was refused as an underpriced replacement, at most twice and
    /// never over the cap.
    async fn conclude(&self, attempt: Attempt, tx: B256, answer: &SendAnswer, now_ms: u64) -> Option<Attempt> {
        // Only a refusal that says what was refused sent nothing; any other
        // error may have, and keeps its reservation.
        let (said, accepted) = match answer {
            SendAnswer::Accepted(_) => ("accepted".to_string(), Some(true)),
            SendAnswer::Refused(why) if refused_for_certain(why) => (why.clone(), Some(false)),
            SendAnswer::Refused(why) | SendAnswer::Silent(why) => (why.clone(), None),
        };
        self.record(LiveRecord::Answered { tx, answer: said.clone(), accepted, at_ms: now_ms }, now_ms);
        if accepted != Some(false) {
            if accepted.is_none() {
                warn!(arm = attempt.arm_id, tx = %tx, answer = %said, "armed live: no clear answer, so it may have been sent");
            }
            return None;
        }
        let why = said.to_ascii_lowercase();
        if why.contains("nonce too low") {
            self.landing_check(attempt.sender, attempt.head, now_ms).await;
            return None;
        }
        // P1-4: too many sends, so nothing went: every send waits a second,
        // and this one waits its turn again. With no limit set, as before.
        if self.policy.send_rate.per_s() > 0 && (why.starts_with("http 429") || why.contains("too many requests")) {
            self.policy.send_rate.refused(now_ms);
            self.inner().counts.rate_refused += 1;
            self.hold(attempt.sender_slot, attempt.arm_id, now_ms);
            return None;
        }
        if !why.contains("underpriced") {
            return None;
        }
        let (priority, max_fee) = (bumped(attempt.priority), bumped(attempt.max_fee));
        if attempt.bump == MAX_BUMPS || priority > attempt.cap {
            return self.skip(attempt.arm_id, attempt.sender, "underpriced", now_ms);
        }
        Some(Attempt { priority, max_fee, bump: attempt.bump + 1, ..attempt })
    }

    /// A refusal said `sender`'s nonce is used: find out by what, at once.
    /// Under the turn.
    async fn landing_check(&self, sender: Address, head: u64, now_ms: u64) {
        let read = self.read_nonce(sender, head).await;
        self.settle(sender, read, head, now_ms);
    }

    /// The nonce as of the block before `head`, which every read node within a
    /// block of the head's feed has.
    async fn read_nonce(&self, sender: Address, head: u64) -> Option<NonceRead> {
        let nonce = match self.chain.nonce_at(sender, head.saturating_sub(1)).await {
            Ok(nonce) => nonce,
            Err(e) => {
                warn!(error = %e, %sender, "armed live: no nonce read");
                return None;
            }
        };
        let used: Vec<B256> = self
            .inner()
            .state
            .pending
            .iter()
            .filter(|((s, n), _)| *s == sender && n.saturating_add(1) == nonce)
            .flat_map(|(_, txs)| txs.iter().map(|t| t.tx))
            .collect();
        let mut unsure = false;
        for tx in used {
            match self.chain.receipt(tx).await {
                Ok(Some(receipt)) => return Some(NonceRead { nonce, landed: Some((tx, receipt)), unsure }),
                Ok(None) => {}
                Err(e) => {
                    warn!(error = %e, %tx, "armed live: no receipt read");
                    unsure = true;
                }
            }
        }
        Some(NonceRead { nonce, landed: None, unsure })
    }

    /// Judge what was read of `sender` against its pending nonces, under the
    /// turn. With no read, the next head asks again. A read behind what this
    /// worker has already seen is a node behind the chain, and is not judged.
    fn settle(&self, sender: Address, read: Option<NonceRead>, head: u64, now_ms: u64) {
        let Some(read) = read else { return };
        let (pending, known) = {
            let inner = self.inner();
            let pending: Vec<(u64, Vec<PendingTx>)> =
                inner.state.pending.iter().filter(|((s, _), _)| *s == sender).map(|((_, n), txs)| (*n, txs.clone())).collect();
            (pending, inner.nonces.get(&sender).copied())
        };
        let lowest = pending.first().map(|(n, _)| *n).or(known);
        if lowest.is_some_and(|n| read.nonce < n) {
            return;
        }
        if pending.is_empty() {
            if let Some(known) = known.filter(|k| *k != read.nonce) {
                return self.trip(sender, format!("the nonce is {}, with nothing of ours pending at {known}", read.nonce), now_ms);
            }
        }
        for (nonce, txs) in &pending {
            let nonce = *nonce;
            if read.nonce == nonce {
                for t in txs.iter().filter(|t| t.to_block < head) {
                    self.record(LiveRecord::Expired { sender, nonce, tx: Some(t.tx), at_ms: now_ms }, now_ms);
                }
            } else if read.nonce == nonce.saturating_add(1) {
                let ours = read.landed.as_ref().and_then(|(tx, receipt)| txs.iter().find(|t| t.tx == *tx).map(|t| (t, receipt)));
                match ours {
                    Some((sent, receipt)) => {
                        if !self.land(sender, nonce, sent, receipt, now_ms) {
                            return self.abandon(sender, &pending, read.nonce, "a receipt of ours did not read", now_ms);
                        }
                    }
                    None if read.unsure => return,
                    None => {
                        let detail = format!("the nonce passed {nonce} with no receipt among our {} transactions at it", txs.len());
                        return self.abandon(sender, &pending, read.nonce, &detail, now_ms);
                    }
                }
            } else {
                let detail = format!("the nonce is {}, and ours are pending at {nonce}", read.nonce);
                return self.abandon(sender, &pending, read.nonce, &detail, now_ms);
            }
        }
        let mut inner = self.inner();
        inner.nonces.insert(sender, read.nonce);
        if known != Some(read.nonce) {
            // A landing spent from the balance.
            if let Some(b) = inner.balances.get_mut(&sender) {
                b.stale = true;
            }
        }
    }

    /// The chain passed `sender`'s pending nonces below `chain_nonce` in a
    /// way this worker cannot account for: each is abandoned at its worst
    /// case, so the state holds nothing a boot would trip on again, and the
    /// lane trips until an operator resets it.
    fn abandon(&self, sender: Address, pending: &[(u64, Vec<PendingTx>)], chain_nonce: u64, detail: &str, now_ms: u64) {
        for (nonce, txs) in pending.iter().filter(|(n, _)| *n < chain_nonce) {
            let worst_case_wei = txs.iter().map(|t| t.worst_case_wei).max().unwrap_or(0);
            self.record(LiveRecord::Abandoned { sender, nonce: *nonce, worst_case_wei, at_ms: now_ms }, now_ms);
        }
        self.trip(sender, detail.to_string(), now_ms);
    }

    /// Account a landing from its receipt, and halt the day if it spent the
    /// budget. False when the receipt does not read.
    fn land(&self, sender: Address, nonce: u64, sent: &PendingTx, receipt: &Value, now_ms: u64) -> bool {
        // R37: a USDC trade pays USDC, valued in wei at its arm's rate
        // (decision 4); with no rate on record, at nothing.
        let token = sent.start.unwrap_or(WETH);
        let read = match read_receipt(receipt, token, self.executor, &[self.recipient]) {
            Ok(read) => read,
            Err(e) => {
                error!(%sender, tx = %sent.tx, error = %e, "armed live: a receipt of ours did not read");
                return false;
            }
        };
        let r = &read.receipt;
        let cost = u128::from(r.gas_used).saturating_mul(r.effective_gas_price_wei).saturating_add(r.l1_fee_wei);
        let in_weth = token == WETH;
        let paid_wei = if in_weth { read.paid_wei } else { 0 };
        let valued = if in_weth { paid_wei } else { sent.start_per_eth.as_ref().and_then(|r| in_wei(read.paid_wei, r)).unwrap_or(0) };
        let net = i128::try_from(valued).unwrap_or(i128::MAX).saturating_sub(i128::try_from(cost).unwrap_or(i128::MAX));
        info!(%sender, nonce, tx = %sent.tx, success = r.success, net_wei = net, "armed live: landed");
        let landed = LiveRecord::Landed {
            arm_id: sent.arm_id,
            pools: sent.pools.clone(),
            sender,
            nonce,
            tx: sent.tx,
            gross_wei: if in_weth { read.realised_wei.unwrap_or(0) } else { 0 },
            paid_wei,
            cost_wei: cost,
            net_wei: net,
            at_ms: now_ms,
            start: sent.start,
            paid_start: (!in_weth).then(|| read.paid_wei.to_string()),
            class: super::live_ledger::LandedClass::of(r.success, read.sized),
            gas_used: Some(r.gas_used),
        };
        self.record(landed, now_ms);
        let (day, day_loss, reached) = {
            let inner = self.inner();
            (inner.state.day.clone(), inner.state.day_loss, inner.state.loss_reached(self.policy.budget_wei))
        };
        if reached {
            error!(%day, day_loss, budget_wei = self.policy.budget_wei, "armed live: the day's losses reached its budget; nothing more is sent today");
            self.record(LiveRecord::Halted { reason: Halt::LossCap { day }, at_ms: now_ms }, now_ms);
        }
        true
    }

    fn trip(&self, sender: Address, detail: String, now_ms: u64) {
        error!(%sender, %detail, "armed live: the tripwire fired; nothing more is sent until an operator resets it");
        self.record(LiveRecord::Halted { reason: Halt::Tripwire { sender, detail }, at_ms: now_ms }, now_ms);
    }

    fn check_ready(&self) {
        let inner = self.inner();
        if inner.begun && inner.state.pending.is_empty() {
            self.ready.store(true, Ordering::Release);
        }
    }

    /// Which senders may send, from the owner's stops: none while they were
    /// last read more than three rounds ago (a round is a block time, or the
    /// read clock's interval when longer: the head feed has gone quiet, and
    /// settlement with it) or the circuit is open.
    fn stops_allow(&self, now_ms: u64) -> Option<Vec<bool>> {
        let inner = self.inner();
        let (stops, read_ms) = inner.stops.as_ref()?;
        let round = self.policy.block_time_ms.max(self.policy.head_reads_every_ms);
        let fresh = now_ms.saturating_sub(*read_ms) <= round.saturating_mul(3);
        (fresh && !stops.circuit_open).then(|| stops.allowed.clone())
    }

    /// Heads keep the configured cadence, within half of it either way:
    /// before Denim by their arrival intervals; under Denim (R41) by their
    /// own stamps, with the newest at most `max_head_lag_ms` old at `now_ms`.
    fn cadence_ok(&self, now_ms: u64) -> bool {
        let configured = self.policy.block_time_ms;
        if self.policy.denim {
            return self.inner().window.holds(configured, self.policy.max_head_lag_ms, now_ms);
        }
        self.cadence_ms().is_some_and(|m| m.abs_diff(configured).saturating_mul(2) <= configured)
    }

    /// Whether `worst` fits the day's budget at `(sender, nonce)`. At most one
    /// transaction lands per nonce, so a replacement adds only what it costs
    /// over the largest one already pending there.
    fn admits(&self, sender: Address, nonce: u64, worst: u128, now_ms: u64) -> bool {
        let mut inner = self.inner();
        inner.state.roll(now_ms);
        let held = inner.state.pending.get(&(sender, nonce)).and_then(|txs| txs.iter().map(|t| t.worst_case_wei).max()).unwrap_or(0);
        inner.state.admits(worst.saturating_sub(held), self.policy.budget_wei)
    }

    async fn balance(&self, sender: Address, now_ms: u64) -> Result<u128, String> {
        let cached = self.inner().balances.get(&sender).filter(|b| !b.stale && now_ms.saturating_sub(b.read_ms) < BALANCE_TTL_MS).map(|b| b.wei);
        if let Some(wei) = cached {
            return Ok(wei);
        }
        let wei = self.chain.balance(sender).await?;
        self.inner().balances.insert(sender, Balance { wei, read_ms: now_ms, stale: false });
        Ok(wei)
    }

    /// Writes the skip down; `None`, for a check or a send to return.
    fn skip<T>(&self, arm_id: u64, sender: Address, reason: &str, now_ms: u64) -> Option<T> {
        self.record(LiveRecord::Skipped { arm_id, sender, reason: reason.to_string(), at_ms: now_ms }, now_ms);
        None
    }

    /// Append, then apply. The state takes the record even when the file
    /// refuses it, so this process acts on what happened; the error is logged.
    fn record(&self, record: LiveRecord, now_ms: u64) {
        if let Err(e) = self.ledger.append(&record) {
            error!(error = %e, "armed live: a ledger record was not written");
        }
        self.apply(&record, now_ms);
    }

    fn apply(&self, record: &LiveRecord, now_ms: u64) {
        let mut inner = self.inner();
        inner.state.roll(now_ms);
        inner.state.apply(record, self.policy.budget_wei);
        inner.count(record);
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn gate(&self) -> MutexGuard<'_, GateCache> {
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// P0-5: the senders `tier`'s group may send from at `now_ms`: `None`
    /// with no gate (R39's lane), or when its evidence allows every one it
    /// is given. The file is read at most once a minute; with none, or one
    /// that does not read, a group sends from one sender, as with no
    /// evidence.
    fn calibration_allows(&self, tier: u8, now_ms: u64) -> Option<usize> {
        let gate = self.policy.calibration.as_ref()?;
        let group = TierGroup::of(tier);
        let mut cache = self.gate();
        if cache.read_ms.is_none_or(|at| now_ms.saturating_sub(at) >= CALIBRATION_READ_MS) {
            cache.read_ms = Some(now_ms);
            cache.calibration = match Calibration::load(&gate.file) {
                Ok(Some(c)) if !c.about(&gate.ledger) => {
                    error!(
                        file = %gate.file.display(),
                        read = ?c.live_ledger,
                        ledger = %gate.ledger.display(),
                        "armed live: the calibration's evidence is another ledger's sends: one sender a tier group until the evaluator's armed.sized.calibration.live_ledger names this ledger (ARMED.md §5g)"
                    );
                    None
                }
                Ok(c) => c,
                Err(e) => {
                    error!(error = %e, file = %gate.file.display(), "armed live: the calibration does not read: one sender a tier group");
                    None
                }
            };
        }
        let allowed = cache.calibration.as_ref().map_or(Some(1), |c| c.allowed_with(group, now_ms, gate.max_age_ms, gate.bootstrap_fires));
        if cache.allowed.get(&group) != Some(&allowed) {
            let name = group.name();
            match allowed {
                Some(0) => warn!(group = %name, "armed live: the calibration stops this tier group: its realised wins are credibly under half the predicted"),
                Some(n) => info!(group = %name, senders = n, "armed live: the calibration holds this tier group to these senders"),
                None => info!(group = %name, "armed live: the calibration allows this tier group every sender it is given"),
            }
            cache.allowed.insert(group, allowed);
        }
        allowed
    }
}

/// `units` of a start token in wei at `[num, den]`, the start token's units a
/// wei (rounded down); None for a rate that does not read.
fn in_wei(units: u128, [num, den]: &[String; 2]) -> Option<u128> {
    let rate = (U256::from_dec_str(num).ok()?, U256::from_dec_str(den).ok()?);
    let wei = super::threshold::to_wei(U256::from(units), rate);
    Some(if wei > U256::from(u128::MAX) { u128::MAX } else { wei.as_u128() })
}

fn readable(arm: &Arm) -> Option<Readable> {
    Some(Readable {
        pools: arm.pools.iter().map(|p| p.parse().ok()).collect::<Option<Vec<Address>>>()?,
        size: U256::from_dec_str(&arm.size_wei).ok()?,
        start: arm.start,
        start_per_eth: arm.start_per_eth.clone(),
        bid: arm.bid_wei_per_gas.parse().ok()?,
        data: alloy_primitives::hex::decode(&arm.calldata).ok()?,
    })
}

/// A block bound, which submission replaces.
fn is_bound(p: &Predicate) -> bool {
    matches!(p, Predicate::BlockNumber { op: Op::AtMost, .. })
}

/// The arm's predicates, bounded at `to_block`.
fn bounded(predicates: &[Predicate], to_block: u64) -> Vec<Predicate> {
    predicates.iter().filter(|p| !is_bound(p)).cloned().chain([predicate::expiry(to_block)]).collect()
}

/// The upper median of a full window of head intervals.
fn median(intervals: &VecDeque<u64>) -> Option<u64> {
    (intervals.len() == CADENCE_SAMPLES).then(|| {
        let mut sorted: Vec<u64> = intervals.iter().copied().collect();
        sorted.sort_unstable();
        sorted[CADENCE_SAMPLES / 2]
    })
}

/// An eighth more, rounded up.
fn bumped(wei: u128) -> u128 {
    wei.saturating_mul(1125).div_ceil(1000)
}

/// Senders with a pending transaction whose bound `head` has passed.
fn due(state: &LiveState, head: u64) -> Vec<Address> {
    let mut due: Vec<Address> =
        state.pending.iter().filter(|(_, txs)| txs.iter().any(|t| t.to_block < head)).map(|((sender, _), _)| *sender).collect();
    due.dedup();
    due
}

/// A refusal that says what was refused, so nothing was sent: never
/// connected, an HTTP 4xx, or a reason the node names.
fn refused_for_certain(why: &str) -> bool {
    let why = why.to_ascii_lowercase();
    why.starts_with("connect:")
        || why.starts_with("http 4")
        || ["nonce too low", "underpriced", "insufficient funds", "invalid"].iter().any(|k| why.contains(k))
}
