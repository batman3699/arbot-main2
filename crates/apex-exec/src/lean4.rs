//! The fourth lean executor's plan (P0-1): `run(bytes plan)` against
//! `contracts/lean/LeanExecutor4.sol`. Like plan 3 it names no size and no hop
//! minimums: the executor sizes the trade at execution. Unlike plan 3 it names
//! no lender (hop 0's pool pays out before it is paid) and any start token, it
//! carries two to four hops, and it carries the fee of an Aerodrome v2 hop and
//! the fallback fee of a hooked Slipstream hop, which the executor no longer
//! reads from the chain.
//!
//! # The bytes
//!
//! Big-endian, packed, `87 + 49 · n` bytes for `n` hops, 2 to 4.
//! `contracts/lean/LeanPlan4Codec.sol` reads them, and
//! `tests/fixtures/lean4_plans.json` holds the two to each other.
//!
//! | Offset | Size | Field |
//! |--------|------|-------|
//! | 0      | 1    | n: hops, 2 to 4 |
//! | 1      | 20   | start token: hop 0 sells it, the last hop buys it back |
//! | 21     | 16   | cap, in the start token |
//! | 37     | 5    | deadline: unix seconds |
//! | 42     | 16   | rate: start units per 1e18 wei, rounded up; 0 for WETH |
//! | 58     | 4    | gasOverhead: intrinsic gas, calldata and the event after the floor |
//! | 62     | 4    | swapGas: every hop's swap and settlement, each hooked hop as its block's first swap |
//! | 66     | 4    | hookSaving: gas a hooked hop saves when its pool has already swapped this block (P0-7) |
//! | 70     | 8    | l1Bound, wei |
//! | 78     | 8    | minNet, in the start token |
//! | 86     | 1    | maxSteps: 1 to 16, the boundaries the whole trade may reach over all its hops (it crosses at most maxSteps − 1), as plan 3's two |
//! | 87 + 49i | 1  | hop kind: [`Hop4Kind`] |
//! | +1     | 20   | hop pool; for kinds 3 and 5 the pool key's hooks |
//! | +21    | 20   | hop token out (in: the start for hop 0, else the previous hop's out) |
//! | +41    | 3    | fee, ppm: the pool's for 0 and 1, the key's for 3 and 5, unused for 4; for 2 the factory's, rounded up; for 6 the fee assumed when ours would be the block's first swap, 0 to read `fee()` |
//! | +44    | 3    | tick spacing, two's complement; unused for kind 2 |
//! | +47    | 2    | crossGas: one tick crossed on this hop |

use crate::lean::RUN_SELECTOR;
use alloy_primitives::{keccak256, Address, B256};

/// Committed to off-chain, beside the plan's bytes. Plan 3's is 5.
pub const LEAN4_PLAN_VERSION: u32 = 6;
pub const LEAN4_HEADER_LEN: usize = 87;
pub const LEAN4_HOP_LEN: usize = 49;
pub const MIN_HOPS: usize = 2;
pub const MAX_HOPS: usize = 4;
/// The most boundaries a plan may let the executor's walk reach, over all its
/// hops together: the gas limit pays for that many.
pub const MAX_STEPS_LIMIT: u8 = 16;

/// How the executor reads and swaps on a pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hop4Kind {
    /// `uniswapV3SwapCallback`, an immutable fee.
    UniswapV3 = 0,
    /// `pancakeV3SwapCallback`, an immutable fee.
    PancakeV3 = 1,
    /// A volatile pool, paid before it swaps (or, as hop 0, from its `hook`).
    /// Its fee is the plan's: a fee raised after the plan fails the pool's k
    /// check, so round it up.
    AerodromeV2 = 2,
    /// `PoolManager.swap` inside the trade's unlock.
    UniswapV4 = 3,
    /// Slipstream's first two factories: `uniswapV3SwapCallback`, its fee
    /// read with `fee()` at execution.
    Slipstream = 4,
    /// A v4 pool whose currency0 is native ETH. The plan names ETH as WETH,
    /// which the executor unwraps to pay the pool and wraps when paid.
    UniswapV4Native = 5,
    /// A Slipstream pool under the reviewed `DynamicSwapFeeHook`: its fee is
    /// the hook's block cache when the pool has swapped this block, else the
    /// plan's fee, else `fee()`.
    SlipstreamHooked = 6,
}

impl Hop4Kind {
    /// Swapped inside PoolManager's unlock: kinds 3 and 5.
    pub const fn is_v4(self) -> bool {
        matches!(self, Self::UniswapV4 | Self::UniswapV4Native)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lean4Hop {
    pub kind: Hop4Kind,
    /// For kinds 3 and 5, the pool key's hooks.
    pub pool: Address,
    pub token_out: Address,
    /// 24 bits.
    pub fee: u32,
    /// 24 bits signed.
    pub tick_spacing: i32,
    pub cross_gas: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lean4Plan {
    /// Hop 0 sells it; the last hop must buy it back.
    pub start: Address,
    pub cap: u128,
    pub deadline: u64,
    pub rate: u128,
    pub gas_overhead: u32,
    pub swap_gas: u32,
    pub hook_saving: u32,
    pub l1_bound: u64,
    pub min_net: u64,
    pub max_steps: u8,
    /// Two to four.
    pub hops: Vec<Lean4Hop>,
}

/// A plan the contract would refuse, refused here first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lean4Error {
    /// Between [`MIN_HOPS`] and [`MAX_HOPS`].
    HopCount(usize),
    /// Five bytes hold 2^40 - 1 at most.
    DeadlineTooLarge(u64),
    /// A cycle must end in its start token.
    LastHopNotStart,
    /// A hop must change token, and buy a real one.
    NoChange { hop: usize },
    /// A pool, other than a v4 pool's hooks, that is zero or appears twice.
    BadPool { hop: usize },
    /// A fee past 24 bits, or a tick spacing past `int24`.
    HopOutOfRange { hop: usize },
    /// Between 1 and [`MAX_STEPS_LIMIT`].
    MaxSteps(u8),
    CommitmentMismatch { declared: B256, recomputed: B256 },
}

impl std::fmt::Display for Lean4Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HopCount(n) => write!(f, "{n} hops: a plan has {MIN_HOPS} to {MAX_HOPS}"),
            Self::DeadlineTooLarge(d) => write!(f, "deadline {d} does not fit five bytes"),
            Self::LastHopNotStart => f.write_str("the last hop does not end in the start token"),
            Self::NoChange { hop } => write!(f, "hop {hop} buys the token it sells, or the zero address"),
            Self::BadPool { hop } => write!(f, "hop {hop}'s pool is zero or already in the route"),
            Self::HopOutOfRange { hop } => write!(f, "hop {hop}'s fee or tick spacing does not fit its bytes"),
            Self::MaxSteps(n) => write!(f, "maxSteps {n} is not between 1 and {MAX_STEPS_LIMIT}"),
            Self::CommitmentMismatch { declared, recomputed } => {
                write!(f, "plan declares {declared} but recomputes to {recomputed}")
            }
        }
    }
}

impl std::error::Error for Lean4Error {}

/// The plan's bytes, after the checks `LeanPlan4Codec.check` makes.
pub fn encode_plan4(plan: &Lean4Plan) -> Result<Vec<u8>, Lean4Error> {
    let n = plan.hops.len();
    if !(MIN_HOPS..=MAX_HOPS).contains(&n) {
        return Err(Lean4Error::HopCount(n));
    }
    if plan.deadline >= 1 << 40 {
        return Err(Lean4Error::DeadlineTooLarge(plan.deadline));
    }
    if plan.max_steps == 0 || plan.max_steps > MAX_STEPS_LIMIT {
        return Err(Lean4Error::MaxSteps(plan.max_steps));
    }
    let mut token_in = plan.start;
    for (i, h) in plan.hops.iter().enumerate() {
        if h.token_out == token_in || h.token_out == Address::ZERO {
            return Err(Lean4Error::NoChange { hop: i });
        }
        if !h.kind.is_v4()
            && (h.pool == Address::ZERO || plan.hops[..i].iter().any(|e| !e.kind.is_v4() && e.pool == h.pool))
        {
            return Err(Lean4Error::BadPool { hop: i });
        }
        if h.fee >= 1 << 24 || !(-(1 << 23)..1 << 23).contains(&h.tick_spacing) {
            return Err(Lean4Error::HopOutOfRange { hop: i });
        }
        token_in = h.token_out;
    }
    if token_in != plan.start {
        return Err(Lean4Error::LastHopNotStart);
    }
    let mut out = Vec::with_capacity(LEAN4_HEADER_LEN + LEAN4_HOP_LEN * n);
    out.push(n as u8);
    out.extend_from_slice(plan.start.as_slice());
    out.extend_from_slice(&plan.cap.to_be_bytes());
    out.extend_from_slice(&plan.deadline.to_be_bytes()[3..]);
    out.extend_from_slice(&plan.rate.to_be_bytes());
    out.extend_from_slice(&plan.gas_overhead.to_be_bytes());
    out.extend_from_slice(&plan.swap_gas.to_be_bytes());
    out.extend_from_slice(&plan.hook_saving.to_be_bytes());
    out.extend_from_slice(&plan.l1_bound.to_be_bytes());
    out.extend_from_slice(&plan.min_net.to_be_bytes());
    out.push(plan.max_steps);
    for h in &plan.hops {
        out.push(h.kind as u8);
        out.extend_from_slice(h.pool.as_slice());
        out.extend_from_slice(h.token_out.as_slice());
        out.extend_from_slice(&h.fee.to_be_bytes()[1..]);
        out.extend_from_slice(&h.tick_spacing.to_be_bytes()[1..]);
        out.extend_from_slice(&h.cross_gas.to_be_bytes());
    }
    Ok(out)
}

/// `run(plan)`'s calldata: the lean executors' selector, over plan 4's bytes.
pub fn run4_calldata(plan: &Lean4Plan) -> Result<Vec<u8>, Lean4Error> {
    let bytes = encode_plan4(plan)?;
    let padded = 68 + bytes.len().div_ceil(32) * 32;
    let mut out = Vec::with_capacity(padded);
    out.extend_from_slice(&RUN_SELECTOR);
    out.extend_from_slice(&B256::left_padding_from(&[0x20]).0);
    out.extend_from_slice(&B256::left_padding_from(&(bytes.len() as u64).to_be_bytes()).0);
    out.extend_from_slice(&bytes);
    out.resize(padded, 0);
    Ok(out)
}

/// INV-06's off-chain commitment, as plan 3's with version 6:
/// `keccak256(abi.encode(chain_id, executor, uint8(6), keccak256(plan bytes)))`.
pub fn lean4_commitment(plan: &Lean4Plan, chain_id: u64, executor: Address) -> Result<B256, Lean4Error> {
    let mut buf = Vec::with_capacity(128);
    buf.extend_from_slice(&B256::left_padding_from(&chain_id.to_be_bytes()).0);
    buf.extend_from_slice(&B256::left_padding_from(executor.as_slice()).0);
    buf.extend_from_slice(&B256::left_padding_from(&[LEAN4_PLAN_VERSION as u8]).0);
    buf.extend_from_slice(&keccak256(encode_plan4(plan)?).0);
    Ok(keccak256(&buf))
}

/// A plan-4 plan whose commitment was recomputed and matched: unforgeable
/// outside this module, as `SignedLean3Plan` is.
///
/// ```compile_fail
/// use apex_exec::lean4::SignedLean4Plan;
/// let forged = SignedLean4Plan { plan: todo!(), calldata: todo!(), commitment: todo!(), executor: todo!(), block_chain_id: todo!(), _sealed: () };
/// ```
#[derive(Debug)]
pub struct SignedLean4Plan {
    plan: Lean4Plan,
    /// `run(plan)`'s calldata, encoded as the check encoded it.
    calldata: Vec<u8>,
    commitment: B256,
    executor: Address,
    block_chain_id: u64,
    _sealed: (),
}

impl SignedLean4Plan {
    /// Recompute, compare, and refuse on a mismatch.
    pub fn check(plan: Lean4Plan, declared: B256, block_chain_id: u64, executor: Address) -> Result<Self, Lean4Error> {
        let recomputed = lean4_commitment(&plan, block_chain_id, executor)?;
        if recomputed != declared {
            return Err(Lean4Error::CommitmentMismatch { declared, recomputed });
        }
        let calldata = run4_calldata(&plan)?;
        Ok(Self { plan, calldata, commitment: declared, executor, block_chain_id, _sealed: () })
    }

    pub const fn plan(&self) -> &Lean4Plan {
        &self.plan
    }

    pub fn calldata(&self) -> &[u8] {
        &self.calldata
    }

    pub const fn commitment(&self) -> B256 {
        self.commitment
    }

    pub const fn executor(&self) -> Address {
        self.executor
    }

    pub const fn block_chain_id(&self) -> u64 {
        self.block_chain_id
    }
}
