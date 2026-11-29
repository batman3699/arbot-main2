//! Task 8.5 R37: Uniswap v4's storage, as PoolManager lays it out, and the
//! rules a v4 pool is admitted by. The slots and the slot0 word are the
//! chain's (read 2026-10-28, StateView agreeing to the wei).

use alloy_primitives::{address, b256, keccak256, Address, B256, U256};
use apex_runtime::live::v4::{
    bitmap_slot, decode_slot0, hook_flags, key_address, liquidity_slot, refusal, state_slot, tick_slot, V4Key,
    POOL_MANAGER,
};
use std::collections::BTreeSet;

/// AXIS/USDC's leading v4 pool: fee 100, spacing 1, hooked by V4AlphaHook.
const AXIS_POOL: B256 = b256!("c19d91d99afc0332e5013a569c9721cd9ecb51a14c851f7a189a140950a627fa");
const ALPHA_HOOK: Address = address!("b0b24b89db0dafbe43c5b40226b63a179f592880");
const AXIS: Address = address!("5be75e3b0aff5d1a042a5363ae36acb1d6d755ea");
const USDC: Address = address!("833589fcd6edb6e08f4c7c32d4f71b54bda02913");

fn word(v: U256) -> [u8; 32] {
    v.to_be_bytes::<32>()
}

#[test]
fn pool_manager_is_base_s() {
    assert_eq!(POOL_MANAGER, address!("498581ff718922c3f8e6a244956af099b2652b2b"));
}

#[test]
fn the_axis_pool_s_slots_are_the_chain_s() {
    // `cast index bytes32 <id> 6`.
    let state = state_slot(AXIS_POOL);
    assert_eq!(state, b256!("a446a125276052ec378b11eacacc4812f36f5e00ab66ee87cd802ad56ce21aa5"));
    assert_eq!(U256::from_be_bytes(liquidity_slot(AXIS_POOL).0), U256::from_be_bytes(state.0) + U256::from(3));
}

#[test]
fn a_pool_s_key_address_is_its_id_s_first_twenty_bytes() {
    assert_eq!(key_address(AXIS_POOL), address!("c19d91d99afc0332e5013a569c9721cd9ecb51a1"));
}

#[test]
fn slot0_decodes_as_state_view_reads_it() {
    let w = U256::from_be_bytes(b256!("000000000064000000fb936200000000000000000000087d3eff65fbcecdc0a1").0);
    let s = decode_slot0(w);
    assert_eq!(s.sqrt_price_x96, U256::from(40_089_314_331_252_449_198_241u128));
    assert_eq!(s.tick, -289_950);
    assert_eq!(s.protocol_fee, 0);
    assert_eq!(s.lp_fee, 100);
}

/// `abi.encode(int16)` and `abi.encode(int24)` sign-extend to 32 bytes: a slot
/// computed from the unsigned value would read an empty word.
#[test]
fn v4_slots_sign_extend_negative_keys() {
    let state = U256::from_be_bytes(state_slot(AXIS_POOL).0);
    let mut buf = [0xffu8; 32].to_vec();
    buf.extend_from_slice(&word(state + U256::from(5)));
    assert_eq!(bitmap_slot(AXIS_POOL, -1), keccak256(&buf), "word -1");

    let mut buf = Vec::new();
    buf.extend_from_slice(&word(U256::MAX - U256::from(289_950 - 1)));
    buf.extend_from_slice(&word(state + U256::from(4)));
    assert_eq!(tick_slot(AXIS_POOL, -289_950), keccak256(&buf), "tick -289,950");

    let mut buf = Vec::new();
    buf.extend_from_slice(&word(U256::from(7)));
    buf.extend_from_slice(&word(state + U256::from(5)));
    assert_eq!(bitmap_slot(AXIS_POOL, 7), keccak256(&buf), "a positive word");
}

#[test]
fn the_alpha_hook_s_flags_are_before_initialize_add_liquidity_and_swap() {
    assert_eq!(hook_flags(ALPHA_HOOK), 0x2880);
}

fn key(fee: u32, hooks: Address) -> V4Key {
    V4Key { pool_id: AXIS_POOL, fee, tick_spacing: 1, hooks, native: false }
}

#[test]
fn refusals() {
    let allowed: BTreeSet<Address> = [ALPHA_HOOK].into_iter().collect();
    let none = BTreeSet::new();
    assert_eq!(refusal(&key(100, ALPHA_HOOK), AXIS, USDC, &allowed), None, "an allowlisted inert hook");
    assert_eq!(refusal(&key(3_000, Address::ZERO), AXIS, USDC, &none), None, "no hook");
    // R60: native ETH as currency0 is admitted (the book names it WETH),
    // unless the other side is WETH itself; currency1 is never native.
    assert_eq!(refusal(&key(3_000, Address::ZERO), Address::ZERO, USDC, &none), None, "native ETH");
    let weth = address!("4200000000000000000000000000000000000006");
    assert_eq!(refusal(&key(3_000, Address::ZERO), Address::ZERO, weth, &none), Some("native ETH against WETH"));
    assert_eq!(refusal(&key(3_000, Address::ZERO), USDC, Address::ZERO, &none), Some("native currency1"));
    assert_eq!(refusal(&key(0x80_0000, Address::ZERO), AXIS, USDC, &none), Some("dynamic fee"));
    // Low bits 0x2884: AFTER_SWAP_RETURNS_DELTA set on top of the Alpha hook's.
    let returns = address!("b0b24b89db0dafbe43c5b40226b63a179f592884");
    assert_eq!(refusal(&key(100, returns), AXIS, USDC, &[returns].into_iter().collect()), Some("hook returns a delta"));
    assert_eq!(refusal(&key(100, ALPHA_HOOK), AXIS, USDC, &none), Some("hook not allowlisted"));
}

/// R50: the fee a v4 swap steps on with a protocol fee on, v4-core's
/// `ProtocolFeeLibrary.calculateSwapFee`: `pf + lp − pf·lp/1e6`, rounded down
/// in the product, with the direction's 12 bits (zero-for-one low). The
/// protocol fees are the chain's, read by StateView 2026-11-20 from three of
/// the target pools the book refused.
#[test]
fn a_protocol_fee_composes_with_the_lp_fee_as_v4_core_does() {
    use apex_runtime::live::v4::swap_fee;
    // 0x064a…: 1,000 pips each way (0x3e83e8) on a 30,000 LP fee.
    assert_eq!(swap_fee(4_097_000, 30_000, true), 30_970);
    assert_eq!(swap_fee(4_097_000, 30_000, false), 30_970);
    // 0xf97d…: 262 each way (0x106106) on 1,500; 262·1,500/1e6 rounds to 0.
    assert_eq!(swap_fee(1_073_414, 1_500, true), 1_762);
    // 0x12d7…: 125 each way (0x07d07d) on 500.
    assert_eq!(swap_fee(512_125, 500, false), 625);
    // Each direction its own 12 bits: 1,000 zero-for-one, 125 one-for-zero.
    let split = (125 << 12) | 1_000;
    assert_eq!(swap_fee(split, 30_000, true), 30_970);
    assert_eq!(swap_fee(split, 30_000, false), 30_122, "125 + 30,000 − ⌊3.75⌋");
    assert_eq!(swap_fee(0, 30_000, true), 30_000, "no protocol fee: the LP fee alone");
}

/// A pool's ID is `keccak256(abi.encode(PoolKey))`: AXIS's leading pool's key
/// hashes to the ID its `Initialize` event named.
#[test]
fn the_axis_pool_id_is_its_key_s_hash() {
    use apex_runtime::live::v4::pool_id_of;
    let k = V4Key { pool_id: B256::ZERO, fee: 100, tick_spacing: 1, hooks: ALPHA_HOOK, native: false };
    assert_eq!(pool_id_of(AXIS, USDC, &k), AXIS_POOL);
    let wider = V4Key { tick_spacing: 10, ..k };
    assert_ne!(pool_id_of(AXIS, USDC, &wider), AXIS_POOL);
}
