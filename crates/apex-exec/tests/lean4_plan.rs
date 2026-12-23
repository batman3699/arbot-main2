//! P0-1: the fourth lean executor's plan (`apex_exec::lean4`), held to
//! `fixtures/lean4_plans.json`, which `test/lean/Lean4PlanFixture.t.sol` holds
//! the contract's codec to as well. Neither side writes it.

use alloy_primitives::{address, keccak256, Address, B256};
use apex_exec::call::{CallPlan, ExecutorCall};
use apex_exec::lean::RUN_SELECTOR;
use apex_exec::lean4::{
    encode_plan4, lean4_commitment, run4_calldata, Hop4Kind, Lean4Error, Lean4Hop, Lean4Plan, SignedLean4Plan,
    LEAN4_HEADER_LEN, LEAN4_HOP_LEN, LEAN4_PLAN_VERSION,
};
use serde_json::Value;

const EXECUTOR: Address = address!("5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f");
const WETH: Address = address!("4200000000000000000000000000000000000006");
const USDC: Address = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
const CBBTC: Address = address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
const UNI_V3: Address = address!("d0b53D9277642d899DF5C87A3966A349A798F224");
const HOOKED: Address = address!("4A7af46bC8aBc00048c6c7920a1488DAF568366c");
const PANCAKE: Address = address!("72AB388E2E2F6FaceF59E3C3FA2C4E29011c2D38");

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/lean4_plans.json")).expect("the fixture parses")
}

fn number(v: &Value) -> u128 {
    v.as_str().expect("numbers are decimal strings").parse().expect("a u128")
}

fn small<T: TryFrom<u64>>(v: &Value) -> T {
    T::try_from(v.as_u64().expect("a number")).ok().expect("in range")
}

fn plan_of(c: &Value) -> Lean4Plan {
    let hop = |h: &Value| Lean4Hop {
        kind: match h["kind"].as_u64() {
            Some(0) => Hop4Kind::UniswapV3,
            Some(1) => Hop4Kind::PancakeV3,
            Some(2) => Hop4Kind::AerodromeV2,
            Some(3) => Hop4Kind::UniswapV4,
            Some(4) => Hop4Kind::Slipstream,
            Some(5) => Hop4Kind::UniswapV4Native,
            Some(6) => Hop4Kind::SlipstreamHooked,
            other => panic!("kind {other:?}"),
        },
        pool: h["pool"].as_str().unwrap().parse().unwrap(),
        token_out: h["token_out"].as_str().unwrap().parse().unwrap(),
        fee: small(&h["fee"]),
        tick_spacing: i32::try_from(h["tick_spacing"].as_i64().unwrap()).unwrap(),
        cross_gas: small(&h["cross_gas"]),
    };
    Lean4Plan {
        start: c["start"].as_str().unwrap().parse().unwrap(),
        cap: number(&c["cap"]),
        deadline: u64::try_from(number(&c["deadline"])).unwrap(),
        rate: number(&c["rate"]),
        gas_overhead: small(&c["gas_overhead"]),
        swap_gas: small(&c["swap_gas"]),
        hook_saving: small(&c["hook_saving"]),
        l1_bound: u64::try_from(number(&c["l1_bound"])).unwrap(),
        min_net: u64::try_from(number(&c["min_net"])).unwrap(),
        max_steps: small(&c["max_steps"]),
        hops: c["hops"].as_array().unwrap().iter().map(hop).collect(),
    }
}

fn hex(bytes: &[u8]) -> String {
    format!("0x{}", alloy_primitives::hex::encode(bytes))
}

/// WETH flash-swapped out of Uniswap v3's USDC pool, its USDC sold back for
/// WETH on the hooked Slipstream pool, whose fee the hook sets.
fn weth_v3_then_hooked() -> Lean4Plan {
    Lean4Plan {
        start: WETH,
        cap: 5_000_000_000_000_000_000,
        deadline: 1_796_000_000,
        rate: 0,
        gas_overhead: 40_000,
        swap_gas: 420_000,
        hook_saving: 137_693,
        l1_bound: 3_000_000_000,
        min_net: 1,
        max_steps: 16,
        hops: vec![
            Lean4Hop { kind: Hop4Kind::UniswapV3, pool: UNI_V3, token_out: USDC, fee: 500, tick_spacing: 10, cross_gas: 30_000 },
            Lean4Hop { kind: Hop4Kind::SlipstreamHooked, pool: HOOKED, token_out: WETH, fee: 0, tick_spacing: 50, cross_gas: 45_000 },
        ],
    }
}

#[test]
fn every_fixture_plan_encodes_to_its_bytes() {
    let f = fixture();
    let names = f["names"].as_array().unwrap();
    assert_eq!(names.len(), 7);
    for n in names {
        let c = &f["cases"][n.as_str().unwrap()];
        let plan = plan_of(c);
        let bytes = encode_plan4(&plan).unwrap_or_else(|e| panic!("{n}: {e}"));
        assert_eq!(bytes.len(), LEAN4_HEADER_LEN + LEAN4_HOP_LEN * plan.hops.len(), "{n}");
        assert_eq!(hex(&bytes), c["encoded"].as_str().unwrap(), "{n}");
    }
}

#[test]
fn the_hand_built_plan_is_the_fixtures() {
    let f = fixture();
    let want = f["cases"]["weth_v3_then_hooked"]["encoded"].as_str().unwrap().to_string();
    assert_eq!(hex(&encode_plan4(&weth_v3_then_hooked()).unwrap()), want);
}

#[test]
fn a_plan_has_two_to_four_hops() {
    let mut p = weth_v3_then_hooked();
    p.hops.truncate(1);
    assert_eq!(encode_plan4(&p), Err(Lean4Error::HopCount(1)));
    p.hops.clear();
    assert_eq!(encode_plan4(&p), Err(Lean4Error::HopCount(0)));
    // Five hops, each changing token and the last back at the start.
    let f = fixture();
    let mut p = plan_of(&f["cases"]["cbbtc_four_hops"]);
    assert!(encode_plan4(&p).is_ok());
    let mut extra = p.hops[3];
    extra.pool = address!("3333333333333333333333333333333333333333");
    p.hops[3].token_out = WETH;
    extra.kind = Hop4Kind::UniswapV3;
    p.hops.push(extra);
    assert_eq!(encode_plan4(&p), Err(Lean4Error::HopCount(5)));
}

#[test]
fn a_plan_must_end_in_its_start_token() {
    let mut p = weth_v3_then_hooked();
    p.start = CBBTC;
    assert_eq!(encode_plan4(&p), Err(Lean4Error::LastHopNotStart));
}

#[test]
fn any_start_token_closes_its_own_route() {
    let mut p = weth_v3_then_hooked();
    p.start = USDC;
    p.hops[0].token_out = WETH;
    p.hops[1].token_out = USDC;
    assert!(encode_plan4(&p).is_ok());
}

#[test]
fn a_hop_must_change_token_and_buy_a_real_one() {
    let mut p = weth_v3_then_hooked();
    p.hops[0].token_out = WETH;
    assert_eq!(encode_plan4(&p), Err(Lean4Error::NoChange { hop: 0 }));
    let mut p = weth_v3_then_hooked();
    p.hops[1].token_out = Address::ZERO;
    assert_eq!(encode_plan4(&p), Err(Lean4Error::NoChange { hop: 1 }));
}

#[test]
fn a_pool_other_than_v4_hooks_is_real_and_used_once() {
    let mut p = weth_v3_then_hooked();
    p.hops[1].pool = Address::ZERO;
    assert_eq!(encode_plan4(&p), Err(Lean4Error::BadPool { hop: 1 }));
    let mut p = weth_v3_then_hooked();
    p.hops[1].pool = UNI_V3;
    assert_eq!(encode_plan4(&p), Err(Lean4Error::BadPool { hop: 1 }));
    // A v4 hop's "pool" is its key's hooks: none, or the same twice, is fine.
    let f = fixture();
    let p = plan_of(&f["cases"]["weth_native_v4_twice"]);
    assert_eq!(p.hops[0].pool, Address::ZERO);
    assert_eq!(p.hops[0].pool, p.hops[1].pool);
    assert!(encode_plan4(&p).is_ok());
    // A non-v4 pool may share an address with a v4 hop's hooks.
    let mut p = weth_v3_then_hooked();
    p.hops[0].kind = Hop4Kind::UniswapV4;
    p.hops[0].pool = HOOKED;
    assert!(encode_plan4(&p).is_ok());
}

#[test]
fn the_deadline_must_fit_five_bytes() {
    let mut p = weth_v3_then_hooked();
    p.deadline = 1 << 40;
    assert_eq!(encode_plan4(&p), Err(Lean4Error::DeadlineTooLarge(1 << 40)));
}

#[test]
fn a_fee_or_spacing_past_its_bytes_is_refused() {
    let mut p = weth_v3_then_hooked();
    p.hops[1].fee = 1 << 24;
    assert_eq!(encode_plan4(&p), Err(Lean4Error::HopOutOfRange { hop: 1 }));
    let mut p = weth_v3_then_hooked();
    p.hops[0].tick_spacing = 1 << 23;
    assert_eq!(encode_plan4(&p), Err(Lean4Error::HopOutOfRange { hop: 0 }));
    p.hops[0].tick_spacing = -(1 << 23) - 1;
    assert_eq!(encode_plan4(&p), Err(Lean4Error::HopOutOfRange { hop: 0 }));
}

#[test]
fn max_steps_is_between_one_and_sixteen() {
    for bad in [0, 17] {
        let mut p = weth_v3_then_hooked();
        p.max_steps = bad;
        assert_eq!(encode_plan4(&p), Err(Lean4Error::MaxSteps(bad)));
    }
}

#[test]
fn three_hops_pack_at_their_offsets() {
    let f = fixture();
    let p = plan_of(&f["cases"]["weth_aero_pancake_slipstream"]);
    let bytes = encode_plan4(&p).unwrap();
    assert_eq!(bytes.len(), 87 + 3 * 49);
    assert_eq!(bytes[0], 3);
    let second = LEAN4_HEADER_LEN + LEAN4_HOP_LEN;
    assert_eq!(bytes[second], Hop4Kind::PancakeV3 as u8);
    assert_eq!(&bytes[second + 1..second + 21], PANCAKE.as_slice());
    assert_eq!(&bytes[second + 21..second + 41], CBBTC.as_slice());
}

#[test]
fn run_calldata_is_the_lean_selector_over_the_plan() {
    let p = weth_v3_then_hooked();
    let len = LEAN4_HEADER_LEN + 2 * LEAN4_HOP_LEN;
    let data = run4_calldata(&p).unwrap();
    assert_eq!(data[..4], RUN_SELECTOR);
    assert_eq!(data[4..36], B256::left_padding_from(&[0x20]).0);
    assert_eq!(data[36..68], B256::left_padding_from(&[len as u8]).0);
    assert_eq!(data[68..68 + len], encode_plan4(&p).unwrap()[..]);
    assert_eq!(data.len(), 68 + 192, "185 bytes padded to whole words");
    assert!(data[68 + len..].iter().all(|b| *b == 0));
}

#[test]
fn the_commitment_is_version_six_over_the_bytes() {
    let p = weth_v3_then_hooked();
    let mut buf = Vec::new();
    buf.extend_from_slice(&B256::left_padding_from(&8453u64.to_be_bytes()).0);
    buf.extend_from_slice(&B256::left_padding_from(EXECUTOR.as_slice()).0);
    buf.extend_from_slice(&B256::left_padding_from(&[6]).0);
    buf.extend_from_slice(&keccak256(encode_plan4(&p).unwrap()).0);
    assert_eq!(LEAN4_PLAN_VERSION, 6);
    assert_eq!(lean4_commitment(&p, 8453, EXECUTOR).unwrap(), keccak256(&buf));
}

#[test]
fn a_sealed_plan_refuses_a_wrong_commitment_and_builds_the_call() {
    let p = weth_v3_then_hooked();
    let right = lean4_commitment(&p, 8453, EXECUTOR).unwrap();
    let wrong = SignedLean4Plan::check(p.clone(), B256::ZERO, 8453, EXECUTOR).unwrap_err();
    assert_eq!(wrong, Lean4Error::CommitmentMismatch { declared: B256::ZERO, recomputed: right });
    let call = ExecutorCall::from_lean4(SignedLean4Plan::check(p.clone(), right, 8453, EXECUTOR).unwrap());
    assert_eq!(call.to(), EXECUTOR);
    assert_eq!(call.plan(), &CallPlan::Lean4(p.clone()));
    assert_eq!(call.data(), &run4_calldata(&p).unwrap()[..]);
}
