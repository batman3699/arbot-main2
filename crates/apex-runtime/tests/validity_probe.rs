//! Task 8.5 R36 — `apex validity-probe`'s predicate sets, exactly as sent:
//! one that can never hold, one that holds at once, one held past a
//! replacement, the eight an arm carries, all true, and (P0-1c) a plan 4 arm
//! through Aerodrome at its most, all true.

use alloy_primitives::Address;
use apex_runtime::validity_probe::probe_predicates;
use serde_json::{json, Value};
use std::collections::BTreeSet;

const SENDER: &str = "0xa1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const WETH: &str = "0x4200000000000000000000000000000000000006";
const PRICE: &str = "0xffffffffffffffffffffffffffffffffffffffff";
const LIQUIDITY: &str = "0xffffffffffffffffffffffffffffffff";
const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
/// Aerodrome v2's pool factory on Base.
const FACTORY: &str = "0x420dd381b31aef6683db6b902084cb0ffece40da";
/// `customFee(WETH)`'s word in the factory: `keccak256(WETH . 8)`, as
/// `cast index address <WETH> 8` gives it. WETH has no custom fee, so the word
/// is 0 (read on Base, 2026-12-06).
const CUSTOM_FEE_OF_WETH: &str = "0x4a721eeeb09164a9db73b57beec94d1c6422b2553e4a38cc6473efd1e2e35a41";

fn storage(slot: &str, mask: &str, op: &str, value: &str) -> Value {
    json!({"type": "storage", "params": {"address": WETH, "slot": slot, "mask": mask, "op": op, "value": value}})
}

/// A whole word, no mask.
fn whole(address: &str, slot: &str, op: &str, value: &str) -> Value {
    json!({"type": "storage", "params": {"address": address, "slot": slot, "op": op, "value": value}})
}

fn block(op: &str, value: &str) -> Value {
    json!({"type": "block_number", "params": {"op": op, "value": value}})
}

/// 2^128: more than any balance.
fn never() -> Value {
    json!({"type": "balance", "params": {"address": SENDER, "op": ">=", "value": "0x100000000000000000000000000000000"}})
}

#[test]
fn the_probe_s_predicates_are_the_cases() {
    let cases = probe_predicates(100, Address::repeat_byte(0xa1));
    let names: Vec<&str> = cases.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["never", "now", "held", "eight", "guard"]);

    assert_eq!(cases[0].1, json!([never(), block("<=", "0x6a")]), "head 100 + 6");
    assert_eq!(cases[1].1, json!([block(">=", "0x64"), block("<=", "0x6a")]));
    assert_eq!(cases[2].1, json!([never(), block("<=", "0x7d")]), "head 100 + 25: inside the 60 s lifetime");

    let eight = json!([
        storage("0x0", PRICE, ">=", "0x0"),
        storage("0x0", PRICE, "<=", PRICE),
        storage("0x1", PRICE, ">=", "0x0"),
        storage("0x1", PRICE, "<=", PRICE),
        storage("0x2", PRICE, ">=", "0x0"),
        storage("0x2", PRICE, "<=", PRICE),
        storage("0x4", LIQUIDITY, ">=", "0x0"),
        block("<=", "0x6a"),
    ]);
    assert_eq!(cases[3].1, eight);
    let all = cases[3].1.as_array().unwrap();
    assert_eq!(all.len(), 8);
    assert_eq!(all.iter().filter(|p| p["type"] == "block_number").count(), 1);
}

/// P0-1c: case 9 sends what a plan 4 arm through an Aerodrome pool carries at
/// its most: a concentrated trigger and its liquidity floor, the Aerodrome
/// pool's reserves, the factory's fee guard, the bound. 5's eight are masked
/// words of one address; 9 is the first to send whole words, and three
/// addresses. Every predicate holds on any state: no word is under 0, and the
/// plan's fee is Aerodrome's `MAX_FEE` (300 bps, 0x12c), which no fee the
/// factory sets can pass.
#[test]
fn case_nine_is_the_aerodrome_guard_s_shape_and_holds() {
    use apex_runtime::armed::predicate::aerodrome_fee;
    use apex_runtime::validity_probe::GUARD_PLAN_FEE_PPM;
    let cases = probe_predicates(100, Address::repeat_byte(0xa1));
    let guard = json!([
        storage("0x0", PRICE, ">=", "0x0"),
        storage("0x4", LIQUIDITY, ">=", "0x0"),
        whole(USDC, "0x8", ">=", "0x0"),
        whole(USDC, "0x9", ">=", "0x0"),
        whole(FACTORY, CUSTOM_FEE_OF_WETH, "<=", "0x0"),
        whole(FACTORY, "0x2", "<=", "0x12c"),
        block("<=", "0x6a"),
    ]);
    assert_eq!(cases[4].0, "guard");
    assert_eq!(cases[4].1, guard);

    let all = cases[4].1.as_array().unwrap();
    assert_eq!(all.len(), 7, "at most: trigger, its floor, the band's two reserves, the guard's two, the bound");
    let addresses: BTreeSet<&str> = all.iter().filter_map(|p| p["params"]["address"].as_str()).collect();
    assert_eq!(addresses.len(), 3);
    assert_eq!(all.iter().filter(|p| p["type"] == "storage" && p["params"].get("mask").is_none()).count(), 4);

    // The guard is the runtime's own, not a copy of it.
    let weth: Address = WETH.parse().unwrap();
    let (built, _) = aerodrome_fee(weth, 0, GUARD_PLAN_FEE_PPM);
    assert_eq!(json!(built), json!(all[4..6]));
}

/// The probe moves its sender's nonce. A sender armed-live's ledger already
/// knows would then sit where the ledger did not leave it, and the next boot
/// would trip on it.
#[test]
fn the_probe_refuses_a_sender_the_live_ledger_knows() {
    use apex_runtime::armed::live_ledger::{LiveLedger, LiveRecord};
    use apex_runtime::validity_probe::ledger_knows;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("armed-live.jsonl");
    assert!(!ledger_knows(&path, Address::repeat_byte(0xa1)).unwrap(), "no ledger yet");
    let (ledger, _) = LiveLedger::open(&path).unwrap();
    let skipped = LiveRecord::Skipped { arm_id: 1, sender: Address::repeat_byte(0xa1), reason: "budget".into(), at_ms: 1 };
    ledger.append(&skipped).unwrap();
    assert!(ledger_knows(&path, Address::repeat_byte(0xa1)).unwrap());
    assert!(!ledger_knows(&path, Address::repeat_byte(0xa2)).unwrap());
}
