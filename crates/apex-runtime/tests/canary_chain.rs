//! Task 8.5 R28: settlement and reconciliation (`apex_runtime::canary::chain`),
//! over receipts built to Base's format and the executor's events.

use alloy_primitives::{address, Address, B256, U256};
use apex_chain::adapter::AdapterError;
use apex_chain::rpc::{RpcError, RpcTransport};
use apex_runtime::canary::chain::{read_receipt, CanaryChain, ChainSettings};
use apex_runtime::canary::ledger::Sent;
use apex_runtime::canary::limits::{Canary, Limits};
use apex_runtime::canary::send::InFlight;
use apex_runtime::live::adapter::Attribution;
use apex_runtime::plane::SettlementFeed;
use apex_types::ids::{ChainId, StrategyId, VenueId};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod support;

const WETH: Address = address!("4200000000000000000000000000000000000006");
const EXECUTOR: Address = address!("8940B565D050974b2b589B70De43bCb753b1F93B");
const OWNER: Address = address!("69D54e5fC0b9325D7250f0D0A11690327A3dd8A3");
const TRADER: Address = address!("CB436Ba3acb945b3fc8EE6345857262584356595");
const TRANSFER: &str = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
/// The lean executor's `Profit(uint256)` (R29).
const PROFIT: &str = "0x357d905f1831209797df4d55d79c5c5bf1d9f7311c976afd05e13d881eab9bc8";
/// The Phase 5 executor's `ProfitRealised(address,uint256,uint256)`.
const REALISED: &str = "0x230bad4a4399a7f96d7dc55ada0f3e590e98017ef0fb0ef2ae55914350e5d832";

fn word(v: u128) -> String {
    format!("{:064x}", v)
}
fn topic_addr(a: Address) -> String {
    format!("0x{:0>64}", alloy_primitives::hex::encode(a))
}

/// A Base receipt for `tx`: the executor pays `fee` and `rest` WETH to the owner
/// and says, in the lean executor's `Profit`, it realised `realised`.
fn receipt(tx: B256, ok: bool, fee: u128, rest: u128, realised: u128) -> Value {
    let transfer = |amount: u128| json!({
        "address": format!("{WETH:#x}"),
        "topics": [TRANSFER, topic_addr(EXECUTOR), topic_addr(OWNER)],
        "data": format!("0x{}", word(amount)),
    });
    let logs = if ok {
        vec![
            transfer(fee),
            transfer(rest),
            json!({ "address": format!("{EXECUTOR:#x}"), "topics": [PROFIT], "data": format!("0x{}", word(realised)) }),
        ]
    } else {
        vec![]
    };
    json!({
        "transactionHash": format!("{tx:#x}"),
        "blockNumber": "0x3200000",
        "status": if ok { "0x1" } else { "0x0" },
        "gasUsed": "0x61a80",            // 400,000
        "effectiveGasPrice": "0x5f5e100", // 0.1 gwei
        "l1Fee": "0x3b9aca00",            // 1 gwei of wei
        "logs": logs,
    })
}

#[test]
fn a_landed_trade_reads_its_gross_from_the_transfers() {
    let tx = B256::repeat_byte(1);
    let r = read_receipt(&receipt(tx, true, 30, 970, 1_000), WETH, EXECUTOR, &[OWNER]).unwrap();
    assert!(r.receipt.success);
    assert_eq!((r.paid_wei, r.realised_wei), (1_000, Some(1_000)));
    assert_eq!(r.receipt.gas_used, 400_000);
    assert_eq!(r.receipt.l1_fee_wei, 1_000_000_000);
}

/// R29: the lean executor's event is what settlement reads, and its topic is
/// `Profit(uint256)`'s.
#[test]
fn the_lean_executors_profit_event_is_what_settlement_reads() {
    assert_eq!(PROFIT, format!("{:#x}", alloy_primitives::keccak256(b"Profit(uint256)")));
    let r = read_receipt(&receipt(B256::repeat_byte(1), true, 0, 1_000, 1_000), WETH, EXECUTOR, &[OWNER]).unwrap();
    assert_eq!((r.paid_wei, r.realised_wei), (1_000, Some(1_000)));
}

/// The Phase 5 executor's `ProfitRealised` is not the lean executor's word:
/// a receipt carrying it has said nothing, and settles as unexplained.
#[test]
fn an_old_profit_realised_event_is_not_read() {
    let mut v = receipt(B256::repeat_byte(1), true, 0, 1_000, 1_000);
    let logs = v["logs"].as_array_mut().unwrap();
    logs.pop();
    logs.push(json!({ "address": format!("{EXECUTOR:#x}"), "topics": [REALISED, topic_addr(WETH)], "data": format!("0x{}{}", word(1_000), word(0)) }));
    let r = read_receipt(&v, WETH, EXECUTOR, &[OWNER]).unwrap();
    assert_eq!((r.paid_wei, r.realised_wei), (1_000, None));
}

/// Review focus 2: no `l1Fee`, no reconciliation. A zero would understate the
/// cost of every trade.
#[test]
fn a_receipt_without_an_l1_fee_is_not_reconciled() {
    let mut v = receipt(B256::repeat_byte(1), true, 30, 970, 1_000);
    v.as_object_mut().unwrap().remove("l1Fee");
    assert!(read_receipt(&v, WETH, EXECUTOR, &[OWNER]).is_err());
}

/// Transfers to someone else are not our gross.
#[test]
fn only_transfers_to_the_recipients_count() {
    let r = read_receipt(&receipt(B256::repeat_byte(1), true, 30, 970, 1_000), WETH, EXECUTOR, &[TRADER]).unwrap();
    assert_eq!(r.paid_wei, 0);
}

/// Only the executor's transfers are our gross: WETH reaching the owner from
/// anyone else in the same transaction is not the trade's profit.
#[test]
fn only_the_executors_transfers_count() {
    let mut v = receipt(B256::repeat_byte(1), true, 30, 970, 1_000);
    v["logs"].as_array_mut().unwrap().push(json!({
        "address": format!("{WETH:#x}"),
        "topics": [TRANSFER, topic_addr(TRADER), topic_addr(OWNER)],
        "data": format!("0x{}", word(5_000)),
    }));
    let r = read_receipt(&v, WETH, EXECUTOR, &[OWNER]).unwrap();
    assert_eq!(r.paid_wei, 1_000, "the trader's 5,000 is not the executor's");
}

/// An `Error(string)` revert's data, as a node's trace returns it.
fn error_string(msg: &str) -> String {
    let mut data = msg.as_bytes().to_vec();
    data.resize(data.len().div_ceil(32) * 32, 0);
    format!("0x08c379a0{:064x}{:064x}{}", 32, msg.len(), alloy_primitives::hex::encode(data))
}

/// Answers receipts, traces and nonces from a script; counts receipt polls.
struct Node {
    receipt: Mutex<Option<Value>>,
    latest_nonce: u64,
    polls: Mutex<u32>,
}

#[async_trait::async_trait]
impl RpcTransport for Node {
    async fn call(&self, method: &str, _params: Value) -> Result<Value, RpcError> {
        match method {
            "eth_getTransactionReceipt" => {
                *self.polls.lock().unwrap() += 1;
                Ok(self.receipt.lock().unwrap().clone().unwrap_or(Value::Null))
            }
            "eth_getTransactionCount" => Ok(json!(format!("{:#x}", self.latest_nonce))),
            // The executor's MinOutNotMet: Uniswap's "Too little received".
            "debug_traceTransaction" => Ok(json!({ "error": "execution reverted", "output": error_string("Too little received") })),
            other => panic!("unexpected {other}"),
        }
    }
}

fn sent(tx: B256, nonce: u64) -> Sent {
    Sent {
        ticket: 9, nonce, tx, at_ms: 1, chain: ChainId::BASE, strategy: StrategyId(1),
        route_hash: B256::repeat_byte(0x44), venues: vec![VenueId(1)], gas_limit: 500_000,
        max_fee_per_gas: 200_000_000, max_priority_fee_per_gas: 0,
        expected_gross_wei: U256::from(1_000u64), expected_net_wei: 1,
        waived: vec![],
    }
}

fn rig(dir: &std::path::Path, node: Node) -> (Arc<Canary>, Arc<InFlight>, CanaryChain) {
    let canary = Arc::new(Canary::open(&dir.join("l"), &dir.join("s"), Limits { loss_cap_wei: u128::MAX, max_consecutive_reverts: 5, max_consecutive_refusals: 2, max_landed: 100 }).unwrap());
    let in_flight = Arc::new(InFlight::default());
    let chain = CanaryChain::new(
        Arc::new(node),
        Arc::clone(&canary),
        Arc::clone(&in_flight),
        ChainSettings { weth: WETH, executor: EXECUTOR, trader: TRADER, recipients: vec![OWNER], poll: Duration::from_millis(5), timeout: Duration::from_millis(50) },
    );
    (canary, in_flight, chain)
}

#[tokio::test]
async fn a_landed_trade_settles_reconciles_and_is_recorded() {
    let d = tempfile::tempdir().unwrap();
    let tx = B256::repeat_byte(1);
    let (canary, in_flight, chain) = rig(d.path(), Node { receipt: Mutex::new(Some(receipt(tx, true, 30_000_000_000, 970_000_000_000, 1_000_000_000_000))), latest_nonce: 1, polls: Mutex::new(0) });
    canary.sent(sent(tx, 0)).unwrap();
    in_flight.insert(sent(tx, 0));
    let seen = chain.observe(tx).await.unwrap();
    assert!(seen.iter().any(|o| o.stage == apex_types::ack::LifecycleStage::Included));
    let pnl = chain.attribute(tx).await.expect("reconciles");
    // Cost: 400,000 gas at 0.1 gwei, plus the 1 gwei L1 fee.
    let cost = 400_000u128 * 100_000_000 + 1_000_000_000;
    assert_eq!(pnl.gross_profit, 1_000_000_000_000);
    assert_eq!(pnl.net_profit_token, 1_000_000_000_000 - i128::try_from(cost).unwrap());
    assert_eq!(canary.report().totals.landed, 1);
    assert_eq!(canary.open_sends().len(), 0);
}

#[tokio::test]
async fn a_revert_is_classified_recorded_and_returned_as_a_revert() {
    let d = tempfile::tempdir().unwrap();
    let tx = B256::repeat_byte(2);
    let (canary, in_flight, chain) = rig(d.path(), Node { receipt: Mutex::new(Some(receipt(tx, false, 0, 0, 0))), latest_nonce: 1, polls: Mutex::new(0) });
    canary.sent(sent(tx, 0)).unwrap();
    in_flight.insert(sent(tx, 0));
    chain.observe(tx).await.unwrap();
    let err = chain.attribute(tx).await.expect_err("reverted");
    let AdapterError::Reverted { class, gas_used, .. } = err else { panic!("{err:?}") };
    assert_eq!(class, apex_types::sim::RevertClass::MinOutNotMet);
    assert_eq!(gas_used, 400_000);
    let t = canary.report().totals;
    assert_eq!((t.reverted_late, t.reverted_early), (1, 0), "400,000 gas is a late revert");
}

#[tokio::test]
async fn transfers_disagreeing_with_the_event_halt_as_unexplained() {
    let d = tempfile::tempdir().unwrap();
    let tx = B256::repeat_byte(3);
    let (canary, in_flight, chain) = rig(d.path(), Node { receipt: Mutex::new(Some(receipt(tx, true, 30, 970, 999))), latest_nonce: 1, polls: Mutex::new(0) });
    canary.sent(sent(tx, 0)).unwrap();
    in_flight.insert(sent(tx, 0));
    chain.observe(tx).await.unwrap();
    assert!(chain.attribute(tx).await.is_err());
    assert!(matches!(canary.halted(), Some(apex_runtime::canary::Halt::Unexplained { .. })));
}

/// Final review: a transaction that landed and whose receipt cannot be read is
/// money the canary cannot account for. It halts as unexplained at settlement,
/// rather than closing the ticket with nothing recorded and trading on.
#[tokio::test]
async fn a_landed_receipt_that_cannot_be_read_halts_as_unexplained() {
    let d = tempfile::tempdir().unwrap();
    let tx = B256::repeat_byte(5);
    let mut unreadable = receipt(tx, true, 30, 970, 1_000);
    unreadable.as_object_mut().unwrap().remove("l1Fee");
    let (canary, in_flight, chain) = rig(d.path(), Node { receipt: Mutex::new(Some(unreadable)), latest_nonce: 1, polls: Mutex::new(0) });
    canary.sent(sent(tx, 0)).unwrap();
    in_flight.insert(sent(tx, 0));
    assert!(chain.observe(tx).await.is_err(), "no observation built from an unreadable receipt");
    assert!(matches!(canary.halted(), Some(apex_runtime::canary::Halt::Unexplained { .. })), "{:?}", canary.halted());
}

#[tokio::test]
async fn no_receipt_by_the_timeout_halts_as_unresolved() {
    let d = tempfile::tempdir().unwrap();
    let tx = B256::repeat_byte(4);
    let (canary, in_flight, chain) = rig(d.path(), Node { receipt: Mutex::new(None), latest_nonce: 0, polls: Mutex::new(0) });
    canary.sent(sent(tx, 0)).unwrap();
    in_flight.insert(sent(tx, 0));
    let seen = chain.observe(tx).await.unwrap();
    assert!(seen.is_empty(), "not included");
    assert!(matches!(canary.halted(), Some(apex_runtime::canary::Halt::Unresolved { .. })));
}

use apex_capture::recover::ChainOutcomeSource;
use apex_runtime::canary::recover::CanaryRecovery;
use apex_types::ticket::{TerminalFailure, TicketOutcome, TicketStatus};

fn open_ticket(id: u64) -> apex_types::ticket::OpportunityTicket {
    let mut t = support::ticket_at(TicketStatus::Dispatching);
    t.ticket_id = apex_types::ids::TicketId(id);
    t.status = TicketStatus::Dispatching;
    t
}

#[tokio::test]
async fn a_ticket_with_no_send_record_never_left_the_process() {
    let d = tempfile::tempdir().unwrap();
    let (canary, _f, chain) = rig(d.path(), Node { receipt: Mutex::new(None), latest_nonce: 0, polls: Mutex::new(0) });
    let rec = CanaryRecovery::build(&canary, &chain).await;
    let out = rec.resolve(&open_ticket(5)).unwrap();
    let TicketOutcome::ExplicitFailure { code: TerminalFailure::Abandoned { .. }, cause, .. } = out else { panic!() };
    assert!(cause.contains("no send record"), "{cause}");
    assert_eq!(canary.halted(), None);
}

#[tokio::test]
async fn a_sent_ticket_with_a_receipt_is_reconciled() {
    let d = tempfile::tempdir().unwrap();
    let tx = B256::repeat_byte(6);
    let (canary, _f, chain) = rig(d.path(), Node { receipt: Mutex::new(Some(receipt(tx, true, 30_000_000_000, 970_000_000_000, 1_000_000_000_000))), latest_nonce: 1, polls: Mutex::new(0) });
    canary.sent(sent(tx, 0)).unwrap(); // ticket 9
    let rec = CanaryRecovery::build(&canary, &chain).await;
    assert!(matches!(rec.resolve(&open_ticket(9)).unwrap(), TicketOutcome::Success { stage: TicketStatus::Reconciled, .. }));
    assert_eq!(canary.report().totals.landed, 1);
}

#[tokio::test]
async fn a_sent_ticket_with_no_receipt_is_abandoned_and_halts() {
    let d = tempfile::tempdir().unwrap();
    let tx = B256::repeat_byte(7);
    let (canary, _f, chain) = rig(d.path(), Node { receipt: Mutex::new(None), latest_nonce: 0, polls: Mutex::new(0) });
    canary.sent(sent(tx, 0)).unwrap();
    let rec = CanaryRecovery::build(&canary, &chain).await;
    let TicketOutcome::ExplicitFailure { cause, .. } = rec.resolve(&open_ticket(9)).unwrap() else { panic!() };
    assert!(cause.contains("unresolved at boot"), "{cause}");
    assert!(matches!(canary.halted(), Some(apex_runtime::canary::Halt::Unresolved { .. })));
}

/// R29: the lean executor's expired run, measured on a fork of Base at block
/// 52,671,989 (`test/fork/LeanExecutorFork.t.sol`), costs 24,399 gas: the
/// canary still files it as an early revert, one that stopped before the swaps.
#[test]
fn the_lean_executors_expired_run_is_an_early_revert() {
    const LEAN_EXPIRED_RUN_GAS: u64 = 24_399;
    const { assert!(LEAN_EXPIRED_RUN_GAS < apex_runtime::canary::chain::EARLY_REVERT_GAS) };
}

// ------------------------------------------------- R40.1: LeanExecutor3's events

/// A `LeanExecutor3` receipt: one log from the executor, `topic` with `words`.
fn sized_receipt(ok: bool, topic: &str, words: &[u128], paid: u128) -> Value {
    let data = format!("0x{}", words.iter().map(|w| word(*w)).collect::<String>());
    let mut logs = vec![json!({ "address": format!("{EXECUTOR:#x}"), "topics": [topic, topic_addr(TRADER)], "data": data })];
    if paid > 0 {
        logs.push(json!({
            "address": format!("{WETH:#x}"),
            "topics": [TRANSFER, topic_addr(EXECUTOR), topic_addr(OWNER)],
            "data": format!("0x{}", word(paid)),
        }));
    }
    json!({
        "transactionHash": format!("{:#x}", B256::repeat_byte(7)),
        "blockNumber": "0x3200000",
        "status": if ok { "0x1" } else { "0x0" },
        "gasUsed": "0x61a80",
        "effectiveGasPrice": "0x5f5e100",
        "l1Fee": "0x3b9aca00",
        "logs": if ok { logs } else { vec![] },
    })
}

#[test]
fn the_topics_are_the_events_signatures() {
    use apex_runtime::canary::chain::{NO_TRADE, TRADED};
    let k = |s: &str| format!("{:#x}", alloy_primitives::keccak256(s));
    assert_eq!(TRADED, k("Traded(address,uint8,uint256,uint256,uint256,uint256,uint8,uint8)"));
    assert_eq!(NO_TRADE, k("NoTrade(address,uint8,uint8)"));
}

#[test]
fn traded_reads_its_gross_flags_and_cost() {
    use apex_runtime::canary::chain::{SizedEvent, TRADED};
    // 2 WETH in, 2.01 out, a fee of 1,000: the gross is what the recipient got.
    let words = [0, 2_000_000_000_000_000_000, 2_010_000_000_000_000_000, 1_000, 4_000_000_000_000, 3, 1];
    let gross = 10_000_000_000_000_000 - 1_000;
    let r = read_receipt(&sized_receipt(true, TRADED, &words, gross), WETH, EXECUTOR, &[OWNER]).unwrap();
    assert_eq!(r.realised_wei, Some(gross));
    assert_eq!(r.paid_wei, gross);
    let Some(SizedEvent::Traded { gross: g, amount_in, out, cost_wei, steps, flags, cached }) = r.sized else { panic!("{:?}", r.sized) };
    assert_eq!((g, amount_in, out, cost_wei, steps, flags, cached), (gross, words[1], words[2], words[4], 3, 1, 0));
}

// ------------------------------------------------- P0-1: LeanExecutor4's events

#[test]
fn traded4_is_its_events_signature() {
    use apex_runtime::canary::chain::TRADED4;
    let k = |s: &str| format!("{:#x}", alloy_primitives::keccak256(s));
    assert_eq!(TRADED4, k("Traded(address,address,uint256,uint256,uint256,uint8,uint8,uint8)"));
}

#[test]
fn traded4_reads_a_gross_with_no_lender_fee() {
    use apex_runtime::canary::chain::{SizedEvent, TRADED4};
    // start, 2 WETH in, 2.01 out, the cost, 3 steps, capped, hop 1 cached.
    let words = [0, 2_000_000_000_000_000_000, 2_010_000_000_000_000_000, 4_000_000_000_000, 3, 1, 2];
    let gross = 10_000_000_000_000_000;
    let r = read_receipt(&sized_receipt(true, TRADED4, &words, gross), WETH, EXECUTOR, &[OWNER]).unwrap();
    assert_eq!((r.realised_wei, r.paid_wei), (Some(gross), gross), "the recipient is paid out − size");
    let Some(SizedEvent::Traded { gross: g, amount_in, out, cost_wei, steps, flags, cached }) = r.sized else { panic!("{:?}", r.sized) };
    assert_eq!((g, amount_in, out, cost_wei, steps, flags, cached), (gross, words[1], words[2], words[3], 3, 1, 2));
    let below = [0, 2_000, 1_999, 0, 0, 0, 0];
    assert!(read_receipt(&sized_receipt(true, TRADED4, &below, 0), WETH, EXECUTOR, &[OWNER]).is_err());
    let wide = [0, 2_000, 2_001, 0, 256, 0, 0];
    assert!(read_receipt(&sized_receipt(true, TRADED4, &wide, 0), WETH, EXECUTOR, &[OWNER]).is_err(), "steps past a byte");
}

/// A route that starts on a v4 pool and nets there has `LeanExecutor4` take
/// the profit from PoolManager straight to the recipient: it is paid all the
/// same. A transfer from anyone else is not ours.
#[test]
fn a_profit_taken_from_pool_manager_is_paid() {
    use apex_runtime::canary::chain::TRADED4;
    use apex_runtime::live::v4::POOL_MANAGER;
    let words = [0, 2_000, 2_010, 0, 1, 0, 0];
    let mut v = sized_receipt(true, TRADED4, &words, 0);
    let logs = v["logs"].as_array_mut().unwrap();
    for from in [POOL_MANAGER, Address::repeat_byte(0x77)] {
        logs.push(json!({
            "address": format!("{WETH:#x}"),
            "topics": [TRANSFER, topic_addr(from), topic_addr(OWNER)],
            "data": format!("0x{}", word(10)),
        }));
    }
    let r = read_receipt(&v, WETH, EXECUTOR, &[OWNER]).unwrap();
    assert_eq!((r.paid_wei, r.realised_wei), (10, Some(10)));
}

#[test]
fn no_trade_is_a_landing_that_paid_nothing() {
    use apex_runtime::canary::chain::{SizedEvent, NO_TRADE};
    let r = read_receipt(&sized_receipt(true, NO_TRADE, &[1, 2], 0), WETH, EXECUTOR, &[OWNER]).unwrap();
    assert_eq!(r.sized, Some(SizedEvent::NoTrade { reason: 1, steps: 2 }));
    assert_eq!((r.paid_wei, r.realised_wei), (0, None));
    assert!(r.receipt.success);
}

#[test]
fn each_inclusion_has_one_class() {
    use apex_runtime::armed::live_ledger::LandedClass;
    use apex_runtime::canary::chain::{SizedEvent, NO_TRADE, TRADED};
    let traded = |flags| Some(SizedEvent::Traded { gross: 1, amount_in: 1, out: 2, cost_wei: 0, steps: 0, flags, cached: 0 });
    assert_eq!(LandedClass::of(true, traded(0)), Some(LandedClass::Traded));
    assert_eq!(LandedClass::of(true, traded(1)), Some(LandedClass::Capped));
    assert_eq!(LandedClass::of(true, traded(2)), Some(LandedClass::Truncated));
    assert_eq!(LandedClass::of(true, Some(SizedEvent::NoTrade { reason: 0, steps: 0 })), Some(LandedClass::EarlyExit));
    assert_eq!(LandedClass::of(false, None), Some(LandedClass::Reverted));
    assert_eq!(LandedClass::of(true, None), None, "R39's landings carry no class");
    let reverted = read_receipt(&sized_receipt(false, TRADED, &[], 0), WETH, EXECUTOR, &[OWNER]).unwrap();
    assert_eq!(LandedClass::of(reverted.receipt.success, reverted.sized), Some(LandedClass::Reverted));
    let _ = NO_TRADE;
}

#[test]
fn a_traded_out_below_its_loan_does_not_read() {
    use apex_runtime::canary::chain::TRADED;
    let words = [0, 2_000, 1_999, 0, 0, 0, 0];
    assert!(read_receipt(&sized_receipt(true, TRADED, &words, 0), WETH, EXECUTOR, &[OWNER]).is_err());
}

#[test]
fn profit_still_reads_for_lean_executor_two() {
    let r = read_receipt(&receipt(B256::repeat_byte(1), true, 30, 970, 1_000), WETH, EXECUTOR, &[OWNER]).unwrap();
    assert_eq!((r.realised_wei, r.sized), (Some(1_000), None));
}
