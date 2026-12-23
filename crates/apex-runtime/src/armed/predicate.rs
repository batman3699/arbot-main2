//! The predicates an armed transaction carries (R26), as Base's
//! `base_sendRawTransactionValidity` takes them: raw storage words, masked
//! and compared, and a block bound. Layouts verified on chain, 2026-10-12.

use crate::armed::lines::Word;
use crate::live::book::PoolSnapshot;
use crate::live::inventory::Venue;
use alloy_primitives::Address;
use ethers_core::types::U256;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Whose storage the words are: the pool's, or PoolManager's for a v4
    /// pool (R37).
    pub address: Address,
    /// The word whose low 160 bits are sqrtPriceX96.
    pub price_slot: Option<U256>,
    /// The word whose low 128 bits are the in-range liquidity.
    pub liquidity_slot: Option<U256>,
    /// reserve0's and reserve1's words.
    pub reserve_slots: Option<(U256, U256)>,
}

/// The words of the pool at `address` on venue `v`. A v4 pool's words are
/// PoolManager's, found by its pool ID: none here, see [`layout_of`].
pub fn layout(v: Venue, address: Address) -> Layout {
    let cl = |price: u64, liquidity: u64| Layout {
        address,
        price_slot: Some(U256::from(price)),
        liquidity_slot: Some(U256::from(liquidity)),
        reserve_slots: None,
    };
    match v {
        Venue::UniswapV3 => cl(0, 4),
        Venue::PancakeV3 => cl(0, 5),
        Venue::Slipstream | Venue::SlipstreamV3 => cl(6, 16),
        // R44: the hook factory's CLPool keeps slot0 where Slipstream's does,
        // and its liquidity three words lower: both checked against the
        // pools' views on three pools at one block, 2026-11-16.
        Venue::SlipstreamHook => cl(6, 13),
        Venue::AerodromeV2 => {
            Layout { address, price_slot: None, liquidity_slot: None, reserve_slots: Some((U256::from(20), U256::from(21))) }
        }
        Venue::UniswapV4 => Layout { address, price_slot: None, liquidity_slot: None, reserve_slots: None },
    }
}

/// The words `p`'s predicates watch (R37): a v4 pool's slot0 and liquidity
/// in PoolManager's storage, at its state slot and three past it; without
/// its key, none, and it is left unarmed.
pub fn layout_of(p: &PoolSnapshot) -> Layout {
    match (p.spec.venue, p.spec.v4) {
        (Venue::UniswapV4, Some(k)) => {
            let word = |b: alloy_primitives::B256| U256::from_big_endian(b.as_slice());
            Layout {
                address: crate::live::v4::POOL_MANAGER,
                price_slot: Some(word(crate::live::v4::state_slot(k.pool_id))),
                liquidity_slot: Some(word(crate::live::v4::liquidity_slot(k.pool_id))),
                reserve_slots: None,
            }
        }
        (v, _) => layout(v, p.spec.pool),
    }
}

pub fn price_mask() -> U256 {
    (U256::one() << 160) - U256::one()
}

pub fn liquidity_mask() -> U256 {
    (U256::one() << 128) - U256::one()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    #[serde(rename = ">=")]
    AtLeast,
    #[serde(rename = "<=")]
    AtMost,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "params", rename_all = "snake_case")]
pub enum Predicate {
    Storage {
        address: String,
        slot: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mask: Option<String>,
        op: Op,
        value: String,
    },
    BlockNumber {
        op: Op,
        value: String,
    },
}

fn hex(v: U256) -> String {
    format!("{v:#x}")
}

fn storage(address: Address, slot: U256, mask: Option<U256>, op: Op, value: U256) -> Predicate {
    Predicate::Storage { address: format!("{address:#x}"), slot: hex(slot), mask: mask.map(hex), op, value: hex(value) }
}

/// Aerodrome v2's pool factory (R24): `volatileFee`'s word, and the mapping
/// `customFee` is at. Checked against the factory's getters on chain,
/// 2026-12-06: `stableFee` slot 1, `volatileFee` slot 2 and `customFee(pool)`
/// at `keccak256(pool . 8)`, on pools with and without a fee of their own.
pub const AERODROME_VOLATILE_FEE_SLOT: u64 = 2;
const AERODROME_CUSTOM_FEE_MAPPING: u8 = 8;
/// The `customFee` that has a pool pay no fee (`ZERO_FEE_INDICATOR`).
pub const AERODROME_NO_FEE: u64 = 420;

/// The word holding `pool`'s entry in Aerodrome v2's `customFee` mapping.
pub fn aerodrome_custom_fee_slot(pool: Address) -> U256 {
    let mut key = [0u8; 64];
    key[12..32].copy_from_slice(pool.as_slice());
    key[63] = AERODROME_CUSTOM_FEE_MAPPING;
    U256::from_big_endian(alloy_primitives::keccak256(key).as_slice())
}

/// P0-1c: plan 4 carries an Aerodrome v2 pool's fee, `plan_fee_ppm`, where
/// plan 3 read it at execution, and the pool charges the factory's
/// (`getFee`: its `customFee` word, none at 420, `volatileFee` at 0). A fee
/// raised past the plan's fails the pool's k check: the transaction lands,
/// reverts, and pays its gas at its bid. These predicates hold while the
/// factory charges the pool at most the plan's fee, by the word it held when
/// the arm was made, `custom_fee`:
///
/// - 420: the word stays 420.
/// - 0: the word stays 0, and `volatileFee` at most the plan's fee.
/// - its own fee: the word stays between 1 and the plan's fee.
///
/// A fee lowered under the plan's holds: the pool pays what the plan asks and
/// keeps the rest. Any other change turns the arm false until it is made again
/// at the new fee. With them, the words they read as they stood when the arm
/// was made, so the evaluator starts from them: `volatileFee` is what `getFee`
/// answered, as it does while the word is 0.
pub fn aerodrome_fee(pool: Address, custom_fee: u64, plan_fee_ppm: u32) -> (Vec<Predicate>, Vec<Word>) {
    let factory = Venue::AerodromeV2.factory();
    let slot = aerodrome_custom_fee_slot(pool);
    let plan_bps = U256::from(plan_fee_ppm / 100);
    let word = |slot: U256, value: U256| Word { address: format!("{factory:#x}"), slot: hex(slot), value: hex(value) };
    let custom = U256::from(custom_fee);
    match custom_fee {
        AERODROME_NO_FEE => (
            vec![storage(factory, slot, None, Op::AtLeast, custom), storage(factory, slot, None, Op::AtMost, custom)],
            vec![word(slot, custom)],
        ),
        0 => {
            let volatile = U256::from(AERODROME_VOLATILE_FEE_SLOT);
            (
                vec![storage(factory, slot, None, Op::AtMost, U256::zero()), storage(factory, volatile, None, Op::AtMost, plan_bps)],
                vec![word(slot, custom), word(volatile, plan_bps)],
            )
        }
        _ => (
            vec![storage(factory, slot, None, Op::AtLeast, U256::one()), storage(factory, slot, None, Op::AtMost, plan_bps)],
            vec![word(slot, custom)],
        ),
    }
}

/// The trigger past its threshold: `at` is the trigger pool at the threshold.
/// A constant-product pool needs both reserves bounded, so a mint (both rise)
/// cannot fire it.
pub fn trigger(p: &PoolSnapshot, at: &PoolSnapshot, up: bool) -> Option<Vec<Predicate>> {
    let l = layout_of(p);
    let pool = l.address;
    match (&at.reserves, l.reserve_slots, l.price_slot) {
        // token0's price in token1 up: reserve0 falls, reserve1 rises.
        (Some(r), Some((s0, s1)), _) if up => Some(vec![
            storage(pool, s0, None, Op::AtMost, r.reserve0),
            storage(pool, s1, None, Op::AtLeast, r.reserve1),
        ]),
        (Some(r), Some((s0, s1)), _) => Some(vec![
            storage(pool, s0, None, Op::AtLeast, r.reserve0),
            storage(pool, s1, None, Op::AtMost, r.reserve1),
        ]),
        (None, _, Some(slot)) => Some(vec![storage(
            pool,
            slot,
            Some(price_mask()),
            if up { Op::AtLeast } else { Op::AtMost },
            at.state.sqrt_price_x96,
        )]),
        _ => None,
    }
}

/// The other pool between `edges` (`[lower, upper]` in price), and its
/// liquidity at least `floor_bps` of what it holds.
pub fn band(p: &PoolSnapshot, edges: &[PoolSnapshot; 2], floor_bps: u32) -> Option<Vec<Predicate>> {
    let l = layout_of(p);
    let pool = l.address;
    let [lo, hi] = edges;
    match (&p.reserves, l.reserve_slots, l.price_slot, l.liquidity_slot) {
        (Some(_), Some((s0, s1)), _, _) => {
            let (a, b) = (lo.reserves.as_ref()?, hi.reserves.as_ref()?);
            Some(vec![
                storage(pool, s0, None, Op::AtLeast, a.reserve0.min(b.reserve0)),
                storage(pool, s0, None, Op::AtMost, a.reserve0.max(b.reserve0)),
                storage(pool, s1, None, Op::AtLeast, a.reserve1.min(b.reserve1)),
                storage(pool, s1, None, Op::AtMost, a.reserve1.max(b.reserve1)),
            ])
        }
        (None, _, Some(price), Some(liquidity)) => {
            let floor = liquidity_floor(p.state.liquidity, floor_bps);
            Some(vec![
                storage(pool, price, Some(price_mask()), Op::AtLeast, lo.state.sqrt_price_x96),
                storage(pool, price, Some(price_mask()), Op::AtMost, hi.state.sqrt_price_x96),
                storage(pool, liquidity, Some(liquidity_mask()), Op::AtLeast, floor),
            ])
        }
        _ => None,
    }
}

/// R58: the other pool no further than its adverse edge (`edges[1]` when the
/// adverse way is up, `edges[0]` when down), and its liquidity at least
/// `floor_bps` of what it holds. A sized arm sizes at execution, so a move the
/// other way only widens its gap: on 2026-11-21 three spike arms whose trigger
/// held 36 to 65 bps past its threshold never fired, each other pool 0.8 to 3.2
/// bps past [`band`]'s favourable edge. On a reserves pool each reserve is held
/// on the adverse edge's side: together they bound its price, and a mint or a
/// burn can only make them stricter.
pub fn adverse_band(p: &PoolSnapshot, edges: &[PoolSnapshot; 2], adverse_up: bool, floor_bps: u32) -> Option<Vec<Predicate>> {
    let l = layout_of(p);
    let pool = l.address;
    let (edge, away) = if adverse_up { (&edges[1], &edges[0]) } else { (&edges[0], &edges[1]) };
    let toward = |mine: U256, theirs: U256| if mine < theirs { Op::AtLeast } else { Op::AtMost };
    match (&p.reserves, l.reserve_slots, l.price_slot, l.liquidity_slot) {
        (Some(_), Some((s0, s1)), _, _) => {
            let (e, a) = (edge.reserves.as_ref()?, away.reserves.as_ref()?);
            Some(vec![
                storage(pool, s0, None, toward(e.reserve0, a.reserve0), e.reserve0),
                storage(pool, s1, None, toward(e.reserve1, a.reserve1), e.reserve1),
            ])
        }
        (None, _, Some(price), Some(liquidity)) => {
            let floor = liquidity_floor(p.state.liquidity, floor_bps);
            let op = if adverse_up { Op::AtMost } else { Op::AtLeast };
            Some(vec![
                storage(pool, price, Some(price_mask()), op, edge.state.sqrt_price_x96),
                storage(pool, liquidity, Some(liquidity_mask()), Op::AtLeast, floor),
            ])
        }
        _ => None,
    }
}

/// `floor_bps` of `liquidity`, as a liquidity predicate compares the word to.
pub fn liquidity_floor(liquidity: u128, floor_bps: u32) -> U256 {
    U256::from(liquidity) * U256::from(floor_bps) / U256::from(10_000u32)
}

/// P0-6: a concentrated trigger pool's in-range liquidity word (whose
/// address, slot), and what the pool holds there at `at`, its threshold. None
/// for a reserves pool, whose trigger bounds both reserves already, and for a
/// v4 pool without its key.
pub fn trigger_liquidity(p: &PoolSnapshot, at: &PoolSnapshot) -> Option<(Address, U256, u128)> {
    let l = layout_of(p);
    match (&p.reserves, l.liquidity_slot) {
        (None, Some(slot)) => Some((l.address, slot, at.state.liquidity)),
        _ => None,
    }
}

/// P0-6: the trigger pool's in-range liquidity at least `floor_bps` of
/// `threshold`, what it holds at the threshold ([`trigger_liquidity`]).
/// [`trigger`] holds the trigger to its price alone, and a sized arm sizes at
/// execution: on a pool its LPs have thinned it trades less, or exits early
/// and pays its gas at the full bid.
pub fn trigger_floor(address: Address, slot: U256, threshold: u128, floor_bps: u32) -> Predicate {
    storage(address, slot, Some(liquidity_mask()), Op::AtLeast, liquidity_floor(threshold, floor_bps))
}

/// No later than `to_block`.
pub fn expiry(to_block: u64) -> Predicate {
    Predicate::BlockNumber { op: Op::AtMost, value: format!("{to_block:#x}") }
}
