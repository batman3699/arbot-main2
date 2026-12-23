// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Hop3} from "./LeanPlan3Codec.sol";
import {LeanPlan4Codec} from "./LeanPlan4Codec.sol";
import {Leg, LeanPools3} from "./LeanPools3.sol";

interface IAeroReserves4 {
    function getReserves() external view returns (uint256 reserve0, uint256 reserve1, uint256 blockTimestampLast);
}

interface IClFee4 {
    function fee() external view returns (uint24);
}

/// The reviewed `DynamicSwapFeeHook`'s fee cache: the raw fee the block's first
/// swap on `pool` stored, or 0 while the pool has not swapped in that block.
interface IBlockFee4 {
    function blockFee(address pool, uint256 blockNumber) external view returns (uint256);
}

/// Reading a plan 4 hop at execution (P0-1). Kinds 0, 1, 3, 4 and 5 load as
/// `LeanPools3` loads them. Two change:
///
/// - Kind 2, Aerodrome v2 (P0-1c): the fee is the plan's, not the factory's,
///   and the out is computed from the reserves read here. Two calls fewer
///   (`factory()`, `getFee`), and `getAmountOut` is not called at all. A fee
///   raised past the plan's after it was made fails the pool's k check and
///   reverts. The plan carries the fee as read, and nothing here guards it:
///   the runtime's arm holds the factory's fee words to it with storage
///   predicates (`armed::predicate::aerodrome_fee`), so a raised fee keeps
///   the transaction out of the block instead.
/// - Kind 6, Slipstream under `DynamicSwapFeeHook` (P0-1d, P0-7): when the
///   pool has swapped in this block, the hook's cache is the fee every later
///   swap pays, read in one call. Otherwise ours would be the block's first
///   swap, whose fee the hook computes from the TWAP as it swaps: the plan's
///   estimate stands in, or, with none, `fee()` runs the hook's full path.
///
/// The leg is the `Leg` `LeanSizer3` walks, so the sizers serve both executors.
library LeanPools4 {
    /// The hook every kind 6 pool is under; the runtime admits a pool only
    /// once its factory names this hook (`getPoolSwapHook`).
    address internal constant SWAP_HOOK = 0xC0ed888AfE87ed1AcF01D9f19bB850159e3ce434;
    uint256 internal constant PPM = 1_000_000;

    /// `leg` loaded from hop `i`, trading `tokenIn`. `ok` false: a pool the
    /// sizer must not trade (`NoTrade(UNSUPPORTED)`). `cached`: a kind 6 hop
    /// whose fee the hook has already fixed for this block, so its swap is not
    /// the block's first.
    function load(bytes calldata p, uint256 i, address tokenIn, Leg memory leg)
        internal
        view
        returns (bool ok, bool cached)
    {
        uint8 kind = LeanPlan4Codec.kind(p, i);
        address pool = LeanPlan4Codec.pool(p, i);
        address tokenOut = LeanPlan4Codec.tokenOut(p, i);
        uint24 fee = LeanPlan4Codec.fee(p, i);
        if (kind == 2) {
            leg.kind = 2;
            leg.pool = pool;
            leg.zeroForOne = tokenIn < tokenOut;
            leg.crossGas = LeanPlan4Codec.crossGas(p, i);
            leg.feePpm = fee;
            (uint256 r0, uint256 r1,) = IAeroReserves4(pool).getReserves();
            (leg.reserveIn, leg.reserveOut) = leg.zeroForOne ? (r0, r1) : (r1, r0);
            // The executor keeps both reserves in one transient word.
            return (r0 != 0 && r1 != 0 && r0 >> 128 == 0 && r1 >> 128 == 0 && fee < PPM, false);
        }
        if (kind == 6) {
            uint256 stored = IBlockFee4(SWAP_HOOK).blockFee(pool, block.number);
            cached = stored != 0;
            if (cached) {
                if (stored >= PPM) return (false, false);
                fee = uint24(stored);
            } else if (fee == 0) {
                fee = IClFee4(pool).fee();
            }
            // Read as a v3 pool at that fee, then marked as the hooked kind.
            ok = LeanPools3.load(
                Hop3(0, pool, tokenOut, fee, LeanPlan4Codec.tickSpacing(p, i), LeanPlan4Codec.crossGas(p, i)), tokenIn, leg
            );
            leg.kind = 6;
            return (ok && fee < PPM, cached);
        }
        ok = LeanPools3.load(
            Hop3(kind, pool, tokenOut, fee, LeanPlan4Codec.tickSpacing(p, i), LeanPlan4Codec.crossGas(p, i)), tokenIn, leg
        );
        return (ok && leg.feePpm < PPM, false);
    }
}
