//! Uniswap v4 (Task 8.5 R37): one PoolManager holds every pool, keyed by a
//! 32-byte pool ID, its state at hashed slots. This module is the layout and
//! the admission rules, pure.
//!
//! # The layout (v4-core's `StateLibrary`, verified on chain 2026-10-28)
//!
//! A pool's state begins at `keccak256(abi.encode(poolId, 6))`:
//! - slot0 there: sqrtPriceX96 (bits 0–159), tick (160–183, signed),
//!   protocolFee (184–207), lpFee (208–231);
//! - liquidity at state + 3;
//! - ticks, `mapping(int24 => TickInfo)`, at state + 4; a tick's first word
//!   is liquidityGross (low 128 bits) and liquidityNet (high 128);
//! - the tick bitmap, `mapping(int16 => uint256)`, at state + 5.
//!
//! The book keys a v4 pool by [`key_address`], the first 20 bytes of its ID,
//! so every address-keyed map holds it as it holds any other pool.

use alloy_primitives::{address, keccak256, Address, B256, U256};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Uniswap v4's PoolManager on Base.
pub const POOL_MANAGER: Address = address!("498581fF718922c3f8e6A244956aF099B2652b2b");

/// `StateLibrary.POOLS_SLOT`: the `pools` mapping's slot.
pub const POOLS_SLOT: u64 = 6;

/// A pool key's fee with this bit set is dynamic: its hook sets it.
pub const DYNAMIC_FEE_FLAG: u32 = 0x80_0000;

/// The four hook permissions that return a delta: with any of them, the hook,
/// not the pool, decides what a swap or a position moves.
pub const RETURNS_DELTA_FLAGS: u16 = 0b1111;

/// What a v4 pool key holds beyond its two currencies (the pool's tokens).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V4Key {
    pub pool_id: B256,
    /// 24 bits, as the key's `uint24`.
    pub fee: u32,
    pub tick_spacing: i32,
    pub hooks: Address,
    /// R60: the key's currency0 is native ETH, `address(0)`. The book names it
    /// WETH (the pool's `token0`), so its cycles meet WETH's, and
    /// `LeanExecutor3` unwraps and wraps around it (hop kind 5); the key and
    /// its ID hash with `address(0)`.
    pub native: bool,
}

impl V4Key {
    /// The key's currency0 as PoolManager hashes it: `address(0)` for a
    /// native pool, else the book's `token0`.
    pub fn currency0(&self, token0: Address) -> Address {
        if self.native {
            Address::ZERO
        } else {
            token0
        }
    }
}

/// A pool's slot0 word, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot0 {
    pub sqrt_price_x96: U256,
    pub tick: i32,
    /// Two 12-bit fees, zero-for-one low: the protocol's share of the LP fee.
    pub protocol_fee: u32,
    pub lp_fee: u32,
}

/// The book's 20-byte key for a v4 pool: its ID's first 20 bytes.
pub fn key_address(pool_id: B256) -> Address {
    Address::from_slice(&pool_id[..20])
}

fn slot_of(key: [u8; 32], slot: U256) -> B256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(&key);
    buf[32..].copy_from_slice(&slot.to_be_bytes::<32>());
    keccak256(buf)
}

fn plus(slot: B256, n: u64) -> U256 {
    U256::from_be_bytes(slot.0) + U256::from(n)
}

/// A signed key, sign-extended to 32 bytes as `abi.encode` writes it.
fn signed_word(v: i64) -> [u8; 32] {
    let mut w = if v < 0 { [0xff; 32] } else { [0; 32] };
    w[24..].copy_from_slice(&v.to_be_bytes());
    w
}

/// The pool's state slot: `keccak256(abi.encode(poolId, 6))`, its slot0.
pub fn state_slot(pool_id: B256) -> B256 {
    slot_of(pool_id.0, U256::from(POOLS_SLOT))
}

pub fn liquidity_slot(pool_id: B256) -> B256 {
    B256::from(plus(state_slot(pool_id), 3).to_be_bytes::<32>())
}

/// `tickBitmap[word]`: `keccak256(abi.encode(int16 word, state + 5))`.
pub fn bitmap_slot(pool_id: B256, word: i16) -> B256 {
    slot_of(signed_word(i64::from(word)), plus(state_slot(pool_id), 5))
}

/// `ticks[tick]`'s first word: `keccak256(abi.encode(int24 tick, state + 4))`.
pub fn tick_slot(pool_id: B256, tick: i32) -> B256 {
    slot_of(signed_word(i64::from(tick)), plus(state_slot(pool_id), 4))
}

pub fn decode_slot0(word: U256) -> Slot0 {
    let field = |shift: usize, bits: usize| (word >> shift) & ((U256::from(1) << bits) - U256::from(1));
    let raw_tick = field(160, 24).to::<u32>();
    let tick = if raw_tick >= 1 << 23 { raw_tick as i32 - (1 << 24) } else { raw_tick as i32 };
    Slot0 {
        sqrt_price_x96: field(0, 160),
        tick,
        protocol_fee: field(184, 24).to::<u32>(),
        lp_fee: field(208, 24).to::<u32>(),
    }
}

/// The fee a swap in one direction steps on, in pips (R50): v4-core's
/// `ProtocolFeeLibrary.calculateSwapFee`, `pf + lp − pf·lp/1e6`, where `pf` is
/// that direction's 12 bits of `protocol_fee` (zero-for-one low). `Pool.swap`
/// prices every step at this one fee and only then splits the protocol's share
/// off the step's fee, so a trader's amounts are exactly a pool's at this fee.
pub fn swap_fee(protocol_fee: u32, lp_fee: u32, zero_for_one: bool) -> u32 {
    let pf = u64::from(if zero_for_one { protocol_fee } else { protocol_fee >> 12 } & 0xfff);
    if pf == 0 {
        return lp_fee;
    }
    let lp = u64::from(lp_fee & 0xff_ffff);
    // pf < 2^12 and lp < 2^24: no step overflows, and the result is below 2^25.
    u32::try_from(pf + lp - pf * lp / 1_000_000).unwrap_or(u32::MAX)
}

/// A pool's ID: `keccak256(abi.encode(currency0, currency1, fee, tickSpacing,
/// hooks))`, the key PoolManager hashes. A record whose key does not hash to
/// its ID names another pool, or none.
pub fn pool_id_of(currency0: Address, currency1: Address, key: &V4Key) -> B256 {
    let mut buf = [0u8; 160];
    buf[12..32].copy_from_slice(currency0.as_slice());
    buf[44..64].copy_from_slice(currency1.as_slice());
    buf[64..96].copy_from_slice(&U256::from(key.fee).to_be_bytes::<32>());
    buf[96..128].copy_from_slice(&signed_word(i64::from(key.tick_spacing)));
    buf[140..160].copy_from_slice(key.hooks.as_slice());
    keccak256(buf)
}

/// A hook's permissions: the low 14 bits of its address.
pub fn hook_flags(hooks: Address) -> u16 {
    u16::from_be_bytes([hooks[18], hooks[19]]) & 0x3fff
}

/// Why a v4 pool is refused, or `None` when it is admissible: a static fee,
/// no hook that returns a delta, and any hook on the reviewed allowlist.
/// R60: native ETH is admitted as currency0, which sorts first, against any
/// token but WETH (whose name the book gives it).
pub fn refusal(key: &V4Key, currency0: Address, currency1: Address, allowed_hooks: &BTreeSet<Address>) -> Option<&'static str> {
    if currency1 == Address::ZERO {
        return Some("native currency1");
    }
    if currency0 == Address::ZERO && currency1 == crate::live::frontier::WETH {
        return Some("native ETH against WETH");
    }
    if key.fee & DYNAMIC_FEE_FLAG != 0 {
        return Some("dynamic fee");
    }
    if hook_flags(key.hooks) & RETURNS_DELTA_FLAGS != 0 {
        return Some("hook returns a delta");
    }
    if key.hooks != Address::ZERO && !allowed_hooks.contains(&key.hooks) {
        return Some("hook not allowlisted");
    }
    None
}

/// The hooks a v4 pool may carry: each reviewed by hand, and its code hash at
/// review, so a hook whose code changes is refused until reviewed again
/// (`ops/v4-hooks.base.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookAllowlist {
    pub hooks: BTreeMap<Address, B256>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookFile {
    hooks: Vec<HookEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookEntry {
    address: Address,
    code_hash: B256,
    #[allow(dead_code)]
    name: String,
    #[allow(dead_code)]
    reason: String,
    #[allow(dead_code)]
    reviewed: String,
}

impl HookAllowlist {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let file: HookFile = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self { hooks: file.hooks.into_iter().map(|h| (h.address, h.code_hash)).collect() })
    }

    pub fn addresses(&self) -> BTreeSet<Address> {
        self.hooks.keys().copied().collect()
    }
}

/// The tick ladder's reads for v4 pools: PoolManager's bitmap words and
/// ticks, by `extsload`, for the pools named by their key addresses.
pub struct V4TickSource<'a> {
    reads: &'a crate::live::reads::ChainReads,
    ids: BTreeMap<Address, B256>,
}

impl<'a> V4TickSource<'a> {
    pub fn new(reads: &'a crate::live::reads::ChainReads, specs: &[crate::live::inventory::PoolSpec]) -> Self {
        Self { reads, ids: specs.iter().filter_map(|s| Some((s.pool, s.v4?.pool_id))).collect() }
    }

    fn id(&self, pool: ethers_core::types::Address) -> anyhow::Result<B256> {
        let a = apex_types::compat::address_to_alloy(pool);
        self.ids.get(&a).copied().ok_or_else(|| anyhow::anyhow!("{a} is not a v4 pool this source reads"))
    }

    async fn words(&self, slots: &[B256], block: u64) -> anyhow::Result<Vec<U256>> {
        Ok(self.reads.extsload(slots, block).await?)
    }
}

/// A tick's first word: liquidityGross (low 128 bits), liquidityNet (high
/// 128, signed).
fn gross_net(w: U256) -> (u128, i128) {
    let gross = (w & U256::from(u128::MAX)).to::<u128>();
    let net = (w >> 128usize).to::<u128>() as i128;
    (gross, net)
}

#[async_trait::async_trait]
impl apex_venues::cl_ticks::TickDataSource for V4TickSource<'_> {
    async fn tick_words(
        &self,
        pool: ethers_core::types::Address,
        word_positions: &[i16],
        block: ethers_core::types::U64,
    ) -> anyhow::Result<Vec<Option<ethers_core::types::U256>>> {
        let id = self.id(pool)?;
        let slots: Vec<B256> = word_positions.iter().map(|w| bitmap_slot(id, *w)).collect();
        let words = self.words(&slots, block.as_u64()).await?;
        Ok(words.into_iter().map(|w| Some(apex_types::compat::u256_to_ethers(w))).collect())
    }

    async fn liquidity_net(
        &self,
        pool: ethers_core::types::Address,
        ticks: &[i32],
        block: ethers_core::types::U64,
    ) -> anyhow::Result<Vec<Option<i128>>> {
        let id = self.id(pool)?;
        let slots: Vec<B256> = ticks.iter().map(|t| tick_slot(id, *t)).collect();
        Ok(self.words(&slots, block.as_u64()).await?.into_iter().map(|w| Some(gross_net(w).1)).collect())
    }

    async fn tick_liquidity(
        &self,
        pool: ethers_core::types::Address,
        ticks: &[i32],
        block: ethers_core::types::U64,
    ) -> anyhow::Result<Option<Vec<Option<(u128, i128)>>>> {
        let id = self.id(pool)?;
        let slots: Vec<B256> = ticks.iter().map(|t| tick_slot(id, *t)).collect();
        Ok(Some(self.words(&slots, block.as_u64()).await?.into_iter().map(|w| Some(gross_net(w))).collect()))
    }
}

