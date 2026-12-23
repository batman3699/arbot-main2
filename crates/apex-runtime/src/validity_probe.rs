//! `apex validity-probe` (Task 8.5 R36): what Base's sequencer does with
//! validity transactions, asked with one armed sender's zero-value
//! self-transfers before armed-live sends an arm.
//!
//! Every case ends where the chain says it did: included (a receipt), or
//! expired (its bound passed with the sender's nonce unmoved). An acceptance
//! alone is never a pass. The nine cases, three 21,000-gas inclusions (2, 5
//! and 9):
//! 1. `never`: a predicate that cannot hold is not included by its bound, and
//!    the nonce and balance do not move;
//! 2. `now`: one already true is included within two blocks (2 s ones:
//!    four seconds);
//! 3. `held`: a never-true transaction bounded 25 blocks out, then another at
//!    its nonce and fees: the second's answer, the first's status, and the
//!    first expires;
//! 4. `after`: once that bound has passed, another at the nonce and fees;
//! 5. `eight`: an arm's eight predicates, all true, included;
//! 6. `bumps`: five replacements of a never-true transaction, back to back,
//!    an eighth more each;
//! 7. `evicted` (P0-3): a never-true transaction bounded 25 blocks out at
//!    [`EVICTED_TIP_WEI_PER_GAS`], far under any floor the full validity pool
//!    holds, its `base_transactionStatus` asked every half second until its
//!    bound: every answer it gave, and when it changed;
//! 8. `kept`: the same at twice `armed.validity_floor_wei_per_gas` (at least
//!    [`KEPT_TIP_MIN_WEI_PER_GAS`]), its status asked the same way: what a
//!    held transaction answers for its whole life, beside 7's;
//! 9. `guard` (P0-1c): a plan 4 arm through an Aerodrome pool at its most,
//!    seven predicates over three addresses, four of them whole words with
//!    no mask, the fee guard exactly as `aerodrome_fee` builds it, all true,
//!    included. 5's eight are masked words of one address; no case before 9
//!    sent a whole word or a second address. 9 runs straight after 5: 7 and
//!    8 leave a tip far over the default at the nonce.
//!
//! 7 and 8 never land and cost nothing. They answer what the audit of
//! 2026-12-01 (P0-3) found nothing in the repo to say: what an evicted
//! transaction's status reads, and whether "unknown" can also mean "not yet
//! seen". Freeing an evicted arm's sender waits on that answer.
//!
//! Base takes a bound at most 60 s out, so `held` is 25 blocks, not 30.
//! Those counts are 2 s blocks'. Under Denim's 200 ms blocks each count is
//! [`blocks_per_2s`] times as many blocks, the same wall time: `held` is
//! 250 blocks, 50 s.
//!
//! **`--fresh`** (2026-12-23): after three runs in which 2, 5 and 9 were
//! accepted and never landed, at 0.001, 0.4 and 1.5 gwei and with every hash
//! distinct, each of them had followed an expired send at the same nonce
//! and tip. The isolation run separates that from Base not including our
//! validity transactions at all:
//! 10. `plain`: an ordinary self-transfer (`eth_sendRawTransaction`), which
//!     must land and moves the nonce past every send made at it before;
//! 11. `fresh`: 2's always-true set at that new nonce, the first transaction
//!     ever signed at it, which must land;
//! 12. `fresh_guard`: 9's set at the next nonce, also fresh, only once 11 has
//!     landed.
//!
//! Each case's send carries its own data byte ([`tag`]): with none, cases
//! 1, 2, 3, 5 and 9 signed one transaction, and the repeats went unseen.
//!
//! Every case tips [`inclusion_tip`]: twice the validity pool's floor
//! (`armed.validity_floor_wei_per_gas`). Since the pool filled on 2026-11-13
//! it evicts a bid under the floor without a word, so at R36's 0.001 gwei
//! the cases that must land (2, 5 and 9) expired unseen, and those that must
//! not passed only because nothing could (the run of 2026-12-23).
//! The sender's nonce moves: run it with the armed lane in shadow, on a
//! sender armed-live's ledger has no record of (`apex validity-probe`
//! refuses one it has).

use crate::armed::live::LiveChain;
use crate::armed::predicate::{aerodrome_fee, expiry, liquidity_mask, price_mask, Op, Predicate};
use crate::live::frontier::WETH;
use apex_exec::lean2::USDC;
use crate::sign::{Eip1559Tx, LaneKey};
use alloy_primitives::{Address, B256};
use apex_chain::base::send::SendAnswer;
use apex_chain::base::validity::ValiditySubmitter;
use apex_chain::rpc::RpcTransport;
use ethers_core::types::U256;
use serde::Serialize;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// Room for a byte of data over 21,000.
const GAS_LIMIT: u64 = 25_000;
/// R36's tip, 0.001 gwei, as `apex send-probe` tips: now the least
/// [`inclusion_tip`] gives, for a floor of 0.
pub const TIP_WEI_PER_GAS: u128 = 1_000_000;
/// P0-3: case 7's tip, 1 wei a gas: under any floor a full pool holds.
pub const EVICTED_TIP_WEI_PER_GAS: u128 = 1;
/// P0-3: case 8's least tip, 1 gwei, for a floor of 0 or below half of it.
pub const KEPT_TIP_MIN_WEI_PER_GAS: u128 = 1_000_000_000;
/// P0-1c: case 9's plan fee, 300 bps: Aerodrome's `MAX_FEE`, which no fee the
/// factory sets can pass, so the guard holds on any state the factory allows.
pub const GUARD_PLAN_FEE_PPM: u32 = 30_000;
/// How often 7 and 8 ask the status.
const STATUS_EVERY: Duration = Duration::from_millis(500);

/// P0-3: every case's tip but 7's and 8's: twice the floor the full validity
/// pool holds bids to, so an inclusion is the chain's answer and not the
/// pool's eviction; at least R36's [`TIP_WEI_PER_GAS`].
pub fn inclusion_tip(floor_wei_per_gas: u128) -> u128 {
    floor_wei_per_gas.saturating_mul(2).max(TIP_WEI_PER_GAS)
}

/// R41: how many blocks of `block_time_ms` make one of the 2 s blocks the
/// cases were written in: 10 under Denim, 1 before it.
pub fn blocks_per_2s(block_time_ms: u64) -> u64 {
    (2_000 / block_time_ms.max(1)).max(1)
}

/// The probe's predicate sets at `head`, named, exactly as sent, each bound
/// `per_2s` blocks for every 2 s block it was written in ([`blocks_per_2s`]).
pub fn probe_predicates(head: u64, sender: Address, per_2s: u64) -> Vec<(String, Value)> {
    let never = json!({"type": "balance", "params": {"address": format!("{sender:#x}"), "op": ">=", "value": format!("{:#x}", U256::one() << 128)}});
    let bound = |blocks: u64| json!(expiry(head + blocks * per_2s));
    // Masked words of WETH's storage, bounded by nothing a word can exceed:
    // an arm's shapes, true on any state.
    let word = |slot: u64, mask: U256, op: Op, value: U256| {
        json!(Predicate::Storage {
            address: format!("{WETH:#x}"),
            slot: format!("{slot:#x}"),
            mask: Some(format!("{mask:#x}")),
            op,
            value: format!("{value:#x}"),
        })
    };
    let (price, liquidity) = (price_mask(), liquidity_mask());
    let eight = vec![
        // The trigger's two.
        word(0, price, Op::AtLeast, U256::zero()),
        word(0, price, Op::AtMost, price),
        // The band's four.
        word(1, price, Op::AtLeast, U256::zero()),
        word(1, price, Op::AtMost, price),
        word(2, price, Op::AtLeast, U256::zero()),
        word(2, price, Op::AtMost, price),
        // The liquidity floor.
        word(4, liquidity, Op::AtLeast, U256::zero()),
        bound(6),
    ];
    // P0-1c: a plan 4 arm through an Aerodrome pool, at its most. A
    // concentrated trigger and its liquidity floor (masked words, WETH
    // standing in for the pool), the Aerodrome pool's two reserves (whole
    // words, USDC standing in), the factory's fee guard as `aerodrome_fee`
    // builds it, and the bound. WETH has no custom fee, so the guard holds.
    let whole = |address: Address, slot: u64| {
        json!(Predicate::Storage {
            address: format!("{address:#x}"),
            slot: format!("{slot:#x}"),
            mask: None,
            op: Op::AtLeast,
            value: format!("{:#x}", U256::zero()),
        })
    };
    let mut guard = vec![
        word(0, price, Op::AtLeast, U256::zero()),
        word(4, liquidity, Op::AtLeast, U256::zero()),
        whole(USDC, 8),
        whole(USDC, 9),
    ];
    guard.extend(aerodrome_fee(WETH, 0, GUARD_PLAN_FEE_PPM).0.iter().map(|p| json!(p)));
    guard.push(bound(6));
    vec![
        ("never".into(), json!([never, bound(6)])),
        ("now".into(), json!([Predicate::BlockNumber { op: Op::AtLeast, value: format!("{head:#x}") }, bound(6)])),
        ("held".into(), json!([never, bound(25)])),
        ("eight".into(), Value::Array(eight)),
        ("guard".into(), Value::Array(guard)),
    ]
}

/// Whether armed-live's ledger at `path` has a record from `sender`. Read
/// only: the live ledger is never opened for writing here. A missing file
/// knows no one; a line that does not parse (a torn last one) is passed over.
pub fn ledger_knows(path: &std::path::Path, sender: Address) -> Result<bool, String> {
    use crate::armed::live_ledger::LiveRecord;
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    Ok(text.lines().filter_map(|l| serde_json::from_str::<LiveRecord>(l).ok()).any(|r| match r {
        LiveRecord::Submitting { sender: s, .. }
        | LiveRecord::Landed { sender: s, .. }
        | LiveRecord::Expired { sender: s, .. }
        | LiveRecord::Abandoned { sender: s, .. }
        | LiveRecord::Skipped { sender: s, .. } => s == sender,
        LiveRecord::Halted { reason: crate::armed::live_ledger::Halt::Tripwire { sender: s, .. }, .. } => s == sender,
        _ => false,
    }))
}

/// One send: its hash, nonce and tip, the endpoint's answer and how long it took.
#[derive(Debug, Serialize)]
pub struct Sent {
    pub tx: B256,
    pub nonce: u64,
    pub priority_wei_per_gas: u128,
    pub answer: String,
    pub accepted: bool,
    pub answer_ms: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Included { tx: B256, block: u64, after_blocks: u64 },
    /// Its bound passed with the nonce unmoved.
    Expired { bound: u64 },
    /// Nothing was accepted, so nothing can land.
    Refused,
    Unsettled { why: String },
}

/// One case, as printed.
#[derive(Debug, Serialize)]
pub struct Action {
    pub case: u8,
    pub name: &'static str,
    pub sends: Vec<Sent>,
    /// `base_transactionStatus` of the first send, where asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Value>,
    pub outcome: Outcome,
    pub pass: bool,
}

pub struct Probe<'a> {
    pub key: &'a LaneKey,
    pub chain_id: u64,
    pub rpc: &'a dyn RpcTransport,
    pub chain: &'a dyn LiveChain,
    pub submit: &'a ValiditySubmitter,
    /// P0-3: the floor the lanes hold their bids to
    /// (`armed.validity_floor_wei_per_gas`): the cases tip twice it
    /// ([`inclusion_tip`]), 8 at least 1 gwei.
    pub floor_wei_per_gas: u128,
    /// R41: the chain's block time (`armed.block_time_ms`): each bound is
    /// [`blocks_per_2s`] blocks for every 2 s block it was written in.
    pub block_time_ms: u64,
}

/// P0-3: one answer `base_transactionStatus` gave, from when it was first
/// seen: the head then, and the time since the send.
#[derive(Debug, Serialize)]
pub struct StatusSeen {
    pub head: u64,
    pub after_ms: u64,
    pub answer: Value,
}

impl Probe<'_> {
    /// Every case in order (9 straight after 5), each handed to `emit` once
    /// settled. Whether all passed; a read that fails ends the run there.
    pub async fn run(&self, mut emit: impl FnMut(&Action)) -> bool {
        match self.cases(&mut emit).await {
            Ok(all) => all,
            Err(why) => {
                emit(&Action { case: 0, name: "read", sends: Vec::new(), status: None, outcome: Outcome::Unsettled { why }, pass: false });
                false
            }
        }
    }

    /// `--fresh`: cases 10, 11 and 12 (the module's notes), each handed to
    /// `emit` once settled. Whether all passed; 12 runs only after 11 lands.
    pub async fn run_fresh(&self, mut emit: impl FnMut(&Action)) -> bool {
        match self.fresh(&mut emit).await {
            Ok(all) => all,
            Err(why) => {
                emit(&Action { case: 0, name: "read", sends: Vec::new(), status: None, outcome: Outcome::Unsettled { why }, pass: false });
                false
            }
        }
    }

    async fn fresh(&self, emit: &mut impl FnMut(&Action)) -> Result<bool, String> {
        let me = self.key.address();
        let k = blocks_per_2s(self.block_time_ms);
        let mut nonce = self.chain.nonce(me).await?;

        // 10: a plain self-transfer, outside the validity pool.
        let head = self.chain.head().await?;
        let fees = self.fees().await?;
        let s = self.send_plain(nonce, fees, tag(10)).await?;
        let outcome = self.settle(nonce, &[&s], head, head + 6 * k).await?;
        let plain = matches!(outcome, Outcome::Included { .. });
        nonce += u64::from(plain);
        emit(&Action { case: 10, name: "plain", sends: vec![s], status: None, outcome, pass: plain });
        if !plain {
            return Ok(false);
        }

        // 11: always true, the first send at its nonce.
        let (head, sets) = self.sets().await?;
        let fees = self.fees().await?;
        let s = self.send(nonce, fees, tag(11), &sets[1].1).await?;
        let outcome = self.settle(nonce, &[&s], head, head + 6 * k).await?;
        let fresh = matches!(outcome, Outcome::Included { .. });
        nonce += u64::from(fresh);
        emit(&Action { case: 11, name: "fresh", sends: vec![s], status: None, outcome, pass: fresh });
        if !fresh {
            return Ok(false);
        }

        // 12: the Aerodrome guard's shape, the first send at its nonce.
        let (head, sets) = self.sets().await?;
        let fees = self.fees().await?;
        let s = self.send(nonce, fees, tag(12), &sets[4].1).await?;
        let outcome = self.settle(nonce, &[&s], head, head + 6 * k).await?;
        let guard = matches!(outcome, Outcome::Included { .. });
        emit(&Action { case: 12, name: "fresh_guard", sends: vec![s], status: None, outcome, pass: guard });
        Ok(guard)
    }

    async fn cases(&self, emit: &mut impl FnMut(&Action)) -> Result<bool, String> {
        let me = self.key.address();
        let k = blocks_per_2s(self.block_time_ms);
        let mut all = true;
        let mut nonce = self.chain.nonce(me).await?;
        let mut done = |a: Action| {
            all &= a.pass;
            emit(&a);
        };

        // 1: never true.
        let balance = self.chain.balance(me).await?;
        let (head, sets) = self.sets().await?;
        let fees = self.fees().await?;
        let s = self.send(nonce, fees, tag(1), &sets[0].1).await?;
        let outcome = self.settle(nonce, &[&s], head, head + 6 * k).await?;
        let pass = outcome == Outcome::Expired { bound: head + 6 * k } && self.chain.balance(me).await? == balance;
        done(Action { case: 1, name: "never", sends: vec![s], status: None, outcome, pass });

        // 2: true at once.
        let (head, sets) = self.sets().await?;
        let fees = self.fees().await?;
        let s = self.send(nonce, fees, tag(2), &sets[1].1).await?;
        let outcome = self.settle(nonce, &[&s], head, head + 6 * k).await?;
        let pass = matches!(outcome, Outcome::Included { after_blocks, .. } if after_blocks <= 2 * k);
        nonce += u64::from(matches!(outcome, Outcome::Included { .. }));
        done(Action { case: 2, name: "now", sends: vec![s], status: None, outcome, pass });

        // 3: held, then another at its nonce and fees.
        let (head, sets) = self.sets().await?;
        let held = self.fees().await?;
        let first = self.send(nonce, held, tag(3), &sets[2].1).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let status = self.rpc.call("base_transactionStatus", json!([format!("{:#x}", first.tx)])).await.ok();
        let second = self.send(nonce, held, tag(0x13), &sets[2].1).await?;
        let outcome = self.settle(nonce, &[&first, &second], head, head + 25 * k).await?;
        let pass = outcome == Outcome::Expired { bound: head + 25 * k };
        done(Action { case: 3, name: "held", sends: vec![first, second], status, outcome, pass });

        // 4: after that bound, the nonce and fees again.
        let (head, sets) = self.sets().await?;
        let s = self.send(nonce, held, tag(4), &sets[0].1).await?;
        let outcome = self.settle(nonce, &[&s], head, head + 6 * k).await?;
        let pass = matches!(outcome, Outcome::Expired { .. } | Outcome::Refused);
        done(Action { case: 4, name: "after", sends: vec![s], status: None, outcome, pass });

        // 5: an arm's eight, all true.
        let (head, sets) = self.sets().await?;
        let fees = self.fees().await?;
        let s = self.send(nonce, fees, tag(5), &sets[3].1).await?;
        let outcome = self.settle(nonce, &[&s], head, head + 6 * k).await?;
        let pass = matches!(outcome, Outcome::Included { .. });
        nonce += u64::from(pass);
        done(Action { case: 5, name: "eight", sends: vec![s], status: None, outcome, pass });

        // 9 (P0-1c): the Aerodrome guard's shape, all true. Here, not after
        // 8: 7 and 8 leave a tip far over this one's at the nonce.
        let (head, sets) = self.sets().await?;
        let fees = self.fees().await?;
        let s = self.send(nonce, fees, tag(9), &sets[4].1).await?;
        let outcome = self.settle(nonce, &[&s], head, head + 6 * k).await?;
        let pass = matches!(outcome, Outcome::Included { .. });
        nonce += u64::from(pass);
        done(Action { case: 9, name: "guard", sends: vec![s], status: None, outcome, pass });

        // 6: five replacements, back to back, an eighth more each.
        let (head, sets) = self.sets().await?;
        let (mut tip, mut max_fee) = self.fees().await?;
        let mut sends = Vec::new();
        for _ in 0..5 {
            sends.push(self.send(nonce, (tip, max_fee), tag(6), &sets[0].1).await?);
            (tip, max_fee) = (bumped(tip), bumped(max_fee));
        }
        let outcome = self.settle(nonce, &sends.iter().collect::<Vec<_>>(), head, head + 6 * k).await?;
        let pass = outcome == Outcome::Expired { bound: head + 6 * k };
        done(Action { case: 6, name: "bumps", sends, status: None, outcome, pass });

        // 7 and 8 (P0-3): under the floor and over it, each watched to its bound.
        let kept = self.floor_wei_per_gas.saturating_mul(2).max(KEPT_TIP_MIN_WEI_PER_GAS);
        for (case, name, tip) in [(7, "evicted", EVICTED_TIP_WEI_PER_GAS), (8, "kept", kept)] {
            let (head, sets) = self.sets().await?;
            let (base_tip, max_fee) = self.fees().await?;
            let max_fee = max_fee.saturating_sub(base_tip).saturating_add(tip);
            let s = self.send(nonce, (tip, max_fee), tag(case), &sets[2].1).await?;
            let seen = self.watch_status(s.tx, head + 25 * k).await?;
            let outcome = self.settle(nonce, &[&s], head, head + 25 * k).await?;
            let pass = matches!(outcome, Outcome::Expired { .. } | Outcome::Refused);
            let status = serde_json::to_value(&seen).ok();
            done(Action { case, name, sends: vec![s], status, outcome, pass });
        }
        Ok(all)
    }

    /// P0-3: `tx`'s status every [`STATUS_EVERY`] until the head passes
    /// `bound`, each answer kept once, from when it was first seen. A read
    /// that fails is kept as its error: an endpoint that stops answering is
    /// itself an answer.
    async fn watch_status(&self, tx: B256, bound: u64) -> Result<Vec<StatusSeen>, String> {
        let started = Instant::now();
        let give_up = started + Duration::from_secs(120);
        let mut seen: Vec<StatusSeen> = Vec::new();
        loop {
            let head = self.chain.head().await?;
            let answer = match self.rpc.call("base_transactionStatus", json!([format!("{tx:#x}")])).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            };
            if seen.last().is_none_or(|last| last.answer != answer) {
                let after_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                seen.push(StatusSeen { head, after_ms, answer });
            }
            if head > bound || Instant::now() > give_up {
                return Ok(seen);
            }
            tokio::time::sleep(STATUS_EVERY).await;
        }
    }

    async fn sets(&self) -> Result<(u64, Vec<(String, Value)>), String> {
        let head = self.chain.head().await?;
        Ok((head, probe_predicates(head, self.key.address(), blocks_per_2s(self.block_time_ms))))
    }

    /// The tip ([`inclusion_tip`]), and twice the base fee over it, as the
    /// canary signs.
    async fn fees(&self) -> Result<(u128, u128), String> {
        let block = self.rpc.call("eth_getBlockByNumber", json!(["latest", false])).await.map_err(|e| e.to_string())?;
        let base = block
            .get("baseFeePerGas")
            .and_then(Value::as_str)
            .and_then(|s| u128::from_str_radix(s.strip_prefix("0x")?, 16).ok())
            .ok_or("the latest block has no base fee")?;
        let tip = inclusion_tip(self.floor_wei_per_gas);
        Ok((tip, base.saturating_mul(2).saturating_add(tip)))
    }

    /// `--fresh`'s case 10: an ordinary transaction through the run's RPC,
    /// no validity array.
    async fn send_plain(&self, nonce: u64, (tip, max_fee): (u128, u128), data: Vec<u8>) -> Result<Sent, String> {
        let me = self.key.address();
        let tx = Eip1559Tx { chain_id: self.chain_id, nonce, max_priority_fee_per_gas: tip, max_fee_per_gas: max_fee, gas_limit: GAS_LIMIT, to: me, data };
        let signed = self.key.sign_eip1559(&tx).map_err(|e| e.to_string())?;
        let started = Instant::now();
        let raw = format!("0x{}", alloy_primitives::hex::encode(&signed.raw));
        let (answer, accepted) = match self.rpc.call("eth_sendRawTransaction", json!([raw])).await {
            Ok(_) => ("accepted".to_string(), true),
            Err(e) => (format!("refused: {e}"), false),
        };
        let answer_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(Sent { tx: signed.hash, nonce, priority_wei_per_gas: tip, answer, accepted, answer_ms })
    }

    async fn send(&self, nonce: u64, (tip, max_fee): (u128, u128), data: Vec<u8>, validity: &Value) -> Result<Sent, String> {
        let me = self.key.address();
        let tx = Eip1559Tx { chain_id: self.chain_id, nonce, max_priority_fee_per_gas: tip, max_fee_per_gas: max_fee, gas_limit: GAS_LIMIT, to: me, data };
        let signed = self.key.sign_eip1559(&tx).map_err(|e| e.to_string())?;
        let started = Instant::now();
        let answer = self.submit.send(&signed.raw, validity).await;
        let answer_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (answer, accepted) = match answer {
            SendAnswer::Accepted(_) => ("accepted".to_string(), true),
            SendAnswer::Refused(why) => (format!("refused: {why}"), false),
            SendAnswer::Silent(why) => (format!("silent: {why}"), false),
        };
        Ok(Sent { tx: signed.hash, nonce, priority_wei_per_gas: tip, answer, accepted, answer_ms })
    }

    /// Where `sends` ended: a receipt for one of them, or `bound` passed with
    /// the nonce still `nonce`. A silent send may have landed, so it is
    /// watched as an accepted one is.
    async fn settle(&self, nonce: u64, sends: &[&Sent], head: u64, bound: u64) -> Result<Outcome, String> {
        if sends.iter().all(|s| s.answer.starts_with("refused")) {
            return Ok(Outcome::Refused);
        }
        // A block's time, and a minute's grace.
        let wait_ms = bound.saturating_sub(head).saturating_mul(self.block_time_ms.max(1)).saturating_add(60_000);
        let give_up = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let now = self.chain.head().await?;
            for s in sends {
                if let Some(receipt) = self.chain.receipt(s.tx).await? {
                    let block = receipt
                        .get("blockNumber")
                        .and_then(Value::as_str)
                        .and_then(|b| u64::from_str_radix(b.strip_prefix("0x")?, 16).ok())
                        .ok_or("a receipt without a block number")?;
                    return Ok(Outcome::Included { tx: s.tx, block, after_blocks: block.saturating_sub(head) });
                }
            }
            if now > bound {
                let moved = self.chain.nonce(self.key.address()).await?;
                return Ok(if moved == nonce {
                    Outcome::Expired { bound }
                } else {
                    Outcome::Unsettled { why: format!("the nonce moved to {moved} with no receipt among ours") }
                });
            }
            if Instant::now() > give_up {
                return Ok(Outcome::Unsettled { why: format!("head {now} never passed {bound}") });
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// A case's send data: its own byte, so no two cases sign the same
/// transaction. Every case but 2, 5 and 9 leaves the nonce where it was, so a
/// send with no data, the same tip and the same base fee hashed the same as
/// the case before: on 2026-12-23 cases 1, 2, 3, 5 and 9 all sent one hash,
/// and the sequencer passed over the repeats unseen (base/base#6701, a hash
/// seen in the last two minutes). The bytes cost 16 gas each, inside
/// `GAS_LIMIT`.
pub fn tag(case: u8) -> Vec<u8> {
    vec![case]
}

/// An eighth more, rounded up, as armed-live bumps.
fn bumped(wei: u128) -> u128 {
    wei.saturating_mul(1125).div_ceil(1000)
}
