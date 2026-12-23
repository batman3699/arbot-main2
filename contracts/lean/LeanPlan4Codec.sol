// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {BadPlan} from "./LeanPlanCodec.sol";

/// The fourth lean executor's plan (P0-1): big-endian, packed, two to four
/// hops, `87 + 49 · n` bytes. Like plan 3 it names no size and no hop
/// minimums: the executor sizes the trade at execution. Unlike plan 3 it names
/// no lender (hop 0 lends: its output arrives before it is paid) and any start
/// token, and it carries the fee of an Aerodrome v2 hop and the fallback fee
/// of a hooked Slipstream hop.
///
/// | Offset | Size | Field |
/// |--------|------|-------|
/// | 0      | 1    | n: hops, 2 to 4 |
/// | 1      | 20   | start token: hop 0 sells it, the last hop buys it back |
/// | 21     | 16   | cap, in the start token |
/// | 37     | 5    | deadline: unix seconds |
/// | 42     | 16   | rate: start units per 1e18 wei, rounded up; 0 for WETH |
/// | 58     | 4    | gasOverhead: intrinsic gas, calldata and the tail after the floor |
/// | 62     | 4    | swapGas: every hop's swap and settlement, as the gas model expects |
/// | 66     | 4    | hookSaving: gas a kind 6 hop saves when its pool has swapped this block (P0-7) |
/// | 70     | 8    | l1Bound, wei |
/// | 78     | 8    | minNet, in the start token |
/// | 86     | 1    | maxSteps: 1 to 16, the boundaries the whole trade may reach over all its hops; it crosses at most maxSteps − 1 |
/// | 87 + 49i | 1  | hop kind, below |
/// | +1     | 20   | hop pool; for kinds 3 and 5 the pool key's hooks |
/// | +21    | 20   | hop tokenOut; tokenIn is the start for hop 0, else the previous hop's tokenOut |
/// | +41    | 3    | fee, ppm: kinds 0, 1, 3, 5 the pool's or key's; kind 2 the plan's (the factory's, rounded up); kind 6 the fallback when the hook has stored no fee this block, 0 to read `fee()` |
/// | +44    | 3    | tickSpacing, two's complement |
/// | +47    | 2    | crossGas: one tick crossed on this hop |
///
/// Kinds: 0 Uniswap v3, 1 PancakeSwap v3, 2 Aerodrome v2 (volatile), 3 Uniswap
/// v4, 4 Slipstream (fee read with `fee()`), 5 Uniswap v4 with native ETH as
/// currency0 (named WETH), 6 Slipstream under the reviewed `DynamicSwapFeeHook`.
///
/// Read in place from calldata: `run` and the callbacks that receive the plan
/// back read only the fields they use (P0-1f). `apex_exec::lean4` encodes the
/// plan, and `crates/apex-exec/tests/fixtures/lean4_plans.json` holds the two to
/// each other.
library LeanPlan4Codec {
    uint256 internal constant HEADER = 87;
    uint256 internal constant HOP = 49;
    uint256 internal constant MIN_HOPS = 2;
    uint256 internal constant MAX_HOPS = 4;
    uint256 internal constant MAX_STEPS_LIMIT = 16;
    uint8 internal constant MAX_KIND = 6;

    /// The plan's shape, checked: its length for its hop count, a step limit
    /// in range, known kinds, a route back to its start, and no non-v4 pool
    /// twice. Returns the hop count.
    function check(bytes calldata p) internal pure returns (uint256 n) {
        if (p.length < HEADER) revert BadPlan();
        n = uint8(p[0]);
        if (n < MIN_HOPS || n > MAX_HOPS || p.length != HEADER + HOP * n) revert BadPlan();
        uint256 steps = maxSteps(p);
        if (steps == 0 || steps > MAX_STEPS_LIMIT) revert BadPlan();
        address start_ = start(p);
        address sold = start_;
        for (uint256 i; i < n; ++i) {
            uint8 k = kind(p, i);
            address out = tokenOut(p, i);
            if (k > MAX_KIND || out == sold || out == address(0)) revert BadPlan();
            if (!isV4(k)) {
                address pi = pool(p, i);
                if (pi == address(0)) revert BadPlan();
                for (uint256 j; j < i; ++j) {
                    if (!isV4(kind(p, j)) && pool(p, j) == pi) revert BadPlan();
                }
            }
            sold = out;
        }
        if (sold != start_) revert BadPlan();
    }

    function hops(bytes calldata p) internal pure returns (uint256) {
        return uint8(p[0]);
    }

    function start(bytes calldata p) internal pure returns (address) {
        return address(bytes20(p[1:21]));
    }

    function cap(bytes calldata p) internal pure returns (uint256) {
        return uint128(bytes16(p[21:37]));
    }

    function deadline(bytes calldata p) internal pure returns (uint256) {
        return uint40(bytes5(p[37:42]));
    }

    function rate(bytes calldata p) internal pure returns (uint256) {
        return uint128(bytes16(p[42:58]));
    }

    function gasOverhead(bytes calldata p) internal pure returns (uint256) {
        return uint32(bytes4(p[58:62]));
    }

    function swapGas(bytes calldata p) internal pure returns (uint256) {
        return uint32(bytes4(p[62:66]));
    }

    function hookSaving(bytes calldata p) internal pure returns (uint256) {
        return uint32(bytes4(p[66:70]));
    }

    function l1Bound(bytes calldata p) internal pure returns (uint256) {
        return uint64(bytes8(p[70:78]));
    }

    function minNet(bytes calldata p) internal pure returns (uint256) {
        return uint64(bytes8(p[78:86]));
    }

    function maxSteps(bytes calldata p) internal pure returns (uint256) {
        return uint8(p[86]);
    }

    function kind(bytes calldata p, uint256 i) internal pure returns (uint8) {
        return uint8(p[HEADER + HOP * i]);
    }

    function pool(bytes calldata p, uint256 i) internal pure returns (address) {
        uint256 o = HEADER + HOP * i + 1;
        return address(bytes20(p[o:o + 20]));
    }

    function tokenOut(bytes calldata p, uint256 i) internal pure returns (address) {
        uint256 o = HEADER + HOP * i + 21;
        return address(bytes20(p[o:o + 20]));
    }

    /// What hop `i` sells: the start for hop 0, else the previous hop's buy.
    function tokenIn(bytes calldata p, uint256 i) internal pure returns (address) {
        return i == 0 ? start(p) : tokenOut(p, i - 1);
    }

    function fee(bytes calldata p, uint256 i) internal pure returns (uint24) {
        uint256 o = HEADER + HOP * i + 41;
        return uint24(bytes3(p[o:o + 3]));
    }

    function tickSpacing(bytes calldata p, uint256 i) internal pure returns (int24) {
        uint256 o = HEADER + HOP * i + 44;
        return int24(uint24(bytes3(p[o:o + 3])));
    }

    function crossGas(bytes calldata p, uint256 i) internal pure returns (uint16) {
        uint256 o = HEADER + HOP * i + 47;
        return uint16(bytes2(p[o:o + 2]));
    }

    /// Swapped inside PoolManager's unlock: kinds 3 and 5.
    function isV4(uint8 k) internal pure returns (bool) {
        return k == 3 || k == 5;
    }
}
