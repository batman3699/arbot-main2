// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Test} from "forge-std/Test.sol";
import {FullMath} from "../../contracts/libraries/FullMath.sol";
import {TickMath} from "../../contracts/libraries/TickMath.sol";
import {LeanSwapMath3} from "../../contracts/lean/LeanSwapMath3.sol";
import {LeanSwapMath4} from "../../contracts/lean/LeanSwapMath4.sol";

/// Each function of a library behind an external call, so a revert is an
/// outcome the test can compare.
contract SwapMath3Calls {
    function mulDiv(uint256 a, uint256 b, uint256 d) external pure returns (uint256) {
        return FullMath.mulDiv(a, b, d);
    }

    function mulDivUp(uint256 a, uint256 b, uint256 d) external pure returns (uint256) {
        return LeanSwapMath3.mulDivUp(a, b, d);
    }

    function divUp(uint256 a, uint256 b) external pure returns (uint256) {
        return LeanSwapMath3.divUp(a, b);
    }

    function amount0Delta(uint160 a, uint160 b, uint128 l, bool up) external pure returns (uint256) {
        return LeanSwapMath3.amount0Delta(a, b, l, up);
    }

    function amount1Delta(uint160 a, uint160 b, uint128 l, bool up) external pure returns (uint256) {
        return LeanSwapMath3.amount1Delta(a, b, l, up);
    }

    function nextSqrtFromInput(uint160 p, uint128 l, uint256 x, bool z) external pure returns (uint160) {
        return LeanSwapMath3.nextSqrtFromInput(p, l, x, z);
    }

    function computeSwapStep(uint160 c, uint160 t, uint128 l, uint256 rem, uint24 fee)
        external
        pure
        returns (uint160, uint256, uint256, uint256)
    {
        return LeanSwapMath3.computeSwapStep(c, t, l, rem, fee);
    }

    function sqrt(uint256 x) external pure returns (uint256) {
        return LeanSwapMath3.sqrt(x);
    }
}

contract SwapMath4Calls {
    function mulDiv(uint256 a, uint256 b, uint256 d) external pure returns (uint256) {
        return LeanSwapMath4.mulDiv(a, b, d);
    }

    function mulDivUp(uint256 a, uint256 b, uint256 d) external pure returns (uint256) {
        return LeanSwapMath4.mulDivUp(a, b, d);
    }

    function divUp(uint256 a, uint256 b) external pure returns (uint256) {
        return LeanSwapMath4.divUp(a, b);
    }

    function amount0Delta(uint160 a, uint160 b, uint128 l, bool up) external pure returns (uint256) {
        return LeanSwapMath4.amount0Delta(a, b, l, up);
    }

    function amount1Delta(uint160 a, uint160 b, uint128 l, bool up) external pure returns (uint256) {
        return LeanSwapMath4.amount1Delta(a, b, l, up);
    }

    function nextSqrtFromInput(uint160 p, uint128 l, uint256 x, bool z) external pure returns (uint160) {
        return LeanSwapMath4.nextSqrtFromInput(p, l, x, z);
    }

    function computeSwapStep(uint160 c, uint160 t, uint128 l, uint256 rem, uint24 fee)
        external
        pure
        returns (uint160, uint256, uint256, uint256)
    {
        return LeanSwapMath4.computeSwapStep(c, t, l, rem, fee);
    }

    function sqrt(uint256 x) external pure returns (uint256) {
        return LeanSwapMath4.sqrt(x);
    }

    /// `stepNext` and `stepOut` in `computeSwapStep`'s shape, the parts they
    /// skip zeroed: compared with `computeSwapStep`'s, so masked.
    function stepParts(uint160 c, uint160 t, uint128 l, uint256 rem, uint24 fee)
        external
        pure
        returns (uint160, uint256, uint256, uint256)
    {
        return (LeanSwapMath4.stepNext(c, t, l, rem, fee), 0, LeanSwapMath4.stepOut(c, t, l, rem, fee), 0);
    }
}

/// `LeanSwapMath4` is `LeanSwapMath3` (and `FullMath.mulDiv`) for every input:
/// the same result, or a revert where the other reverts. Then the Rust
/// fixtures `LeanSwapMath3` is held to, `swap_steps3.json`, held to this one.
contract LeanSwapMath4Test is Test {
    uint256 constant PPM_LESS_ONE = 999_999;
    SwapMath3Calls three;
    SwapMath4Calls four;
    string json;

    function setUp() public {
        three = new SwapMath3Calls();
        four = new SwapMath4Calls();
        json = vm.readFile("./crates/apex-exec/tests/fixtures/swap_steps3.json");
    }

    /// Both calls revert, or both return the same bytes.
    function same(bytes memory call, string memory what) internal view {
        (bool ok3, bytes memory r3) = address(three).staticcall(call);
        (bool ok4, bytes memory r4) = address(four).staticcall(call);
        assertEq(ok4, ok3, string.concat(what, ": reverts where LeanSwapMath3 does"));
        if (ok3) assertEq(r4, r3, string.concat(what, ": the same result"));
    }

    /// A Q96 price in v3's range, by tick or raw.
    function price(uint256 seed) internal pure returns (uint160) {
        if (seed % 3 == 0) {
            int24 tick = int24(int256((seed >> 8) % 1_774_543) - 887_271);
            return TickMath.getSqrtRatioAtTick(tick);
        }
        return uint160(bound(seed >> 8, TickMath.MIN_SQRT_RATIO, TickMath.MAX_SQRT_RATIO - 1));
    }

    function testFuzz_MulDiv(uint256 a, uint256 b, uint256 d) public view {
        same(abi.encodeCall(SwapMath3Calls.mulDiv, (a, b, d)), "mulDiv");
        same(abi.encodeCall(SwapMath3Calls.mulDivUp, (a, b, d)), "mulDivUp");
        same(abi.encodeCall(SwapMath3Calls.divUp, (a, d)), "divUp");
    }

    /// Products that need the 512-bit path, and quotients near a word.
    function testFuzz_MulDivWide(uint256 a, uint256 b, uint256 d) public view {
        a = bound(a, 1 << 128, type(uint256).max);
        b = bound(b, 1 << 128, type(uint256).max);
        d = bound(d, 1, type(uint256).max);
        same(abi.encodeCall(SwapMath3Calls.mulDiv, (a, b, d)), "mulDiv, wide");
        same(abi.encodeCall(SwapMath3Calls.mulDivUp, (a, b, d)), "mulDivUp, wide");
    }

    function testMulDivEdges() public view {
        uint256 max = type(uint256).max;
        uint256[8] memory v = [uint256(0), 1, 2, 3, 1 << 96, 1 << 128, max - 1, max];
        for (uint256 i; i < 8; i++) {
            for (uint256 j; j < 8; j++) {
                for (uint256 k; k < 8; k++) {
                    same(abi.encodeCall(SwapMath3Calls.mulDiv, (v[i], v[j], v[k])), "mulDiv edge");
                    same(abi.encodeCall(SwapMath3Calls.mulDivUp, (v[i], v[j], v[k])), "mulDivUp edge");
                }
                same(abi.encodeCall(SwapMath3Calls.divUp, (v[i], v[j])), "divUp edge");
            }
        }
    }

    function testFuzz_Deltas(uint256 sa, uint256 sb, uint128 l, bool up) public view {
        uint160 a = price(sa);
        uint160 b = price(sb);
        same(abi.encodeCall(SwapMath3Calls.amount0Delta, (a, b, l, up)), "amount0Delta");
        same(abi.encodeCall(SwapMath3Calls.amount1Delta, (a, b, l, up)), "amount1Delta");
    }

    /// Raw words, zero and the type's ends included.
    function testFuzz_DeltasRaw(uint160 a, uint160 b, uint128 l, bool up) public view {
        same(abi.encodeCall(SwapMath3Calls.amount0Delta, (a, b, l, up)), "amount0Delta, raw");
        same(abi.encodeCall(SwapMath3Calls.amount1Delta, (a, b, l, up)), "amount1Delta, raw");
    }

    function testFuzz_NextSqrt(uint256 sp, uint128 l, uint256 x, bool z) public view {
        uint160 p = price(sp);
        // Amounts from dust to past any reserve, and a few raw words.
        if (x % 4 != 0) x = bound(x, 0, 1 << (x % 200 + 8));
        same(abi.encodeCall(SwapMath3Calls.nextSqrtFromInput, (p, l, x, z)), "nextSqrtFromInput");
    }

    function testFuzz_NextSqrtRaw(uint160 p, uint128 l, uint256 x, bool z) public view {
        same(abi.encodeCall(SwapMath3Calls.nextSqrtFromInput, (p, l, x, z)), "nextSqrtFromInput, raw");
    }

    function testFuzz_SwapStep(uint256 sc, uint256 st, uint128 l, uint256 rem, uint24 fee) public view {
        uint160 c = price(sc);
        uint160 t = price(st);
        if (rem % 4 != 0) rem = bound(rem, 0, 1 << (rem % 200 + 8));
        if (fee % 8 != 0) fee = uint24(bound(fee, 0, 1_000_000));
        same(abi.encodeCall(SwapMath3Calls.computeSwapStep, (c, t, l, rem, fee)), "computeSwapStep");
    }

    /// A target near the price, as the walk steps: one tick, or one word.
    function testFuzz_SwapStepNear(int24 tick, uint8 ticks, bool down, uint128 l, uint256 rem, uint24 fee) public view {
        tick = int24(bound(tick, -880_000, 880_000));
        int24 to = down ? tick - int24(uint24(ticks)) : tick + int24(uint24(ticks));
        uint160 c = TickMath.getSqrtRatioAtTick(tick);
        uint160 t = TickMath.getSqrtRatioAtTick(to);
        l = uint128(bound(l, 1, type(uint128).max));
        rem = bound(rem, 0, 1 << (rem % 160 + 8));
        fee = uint24(bound(fee, 0, 100_000));
        same(abi.encodeCall(SwapMath3Calls.computeSwapStep, (c, t, l, rem, fee)), "computeSwapStep, near");
    }

    /// `stepNext` and `stepOut` are `computeSwapStep`'s price and output, and
    /// revert where it reverts, below the fee's ceiling.
    function stepSame(uint160 c, uint160 t, uint128 l, uint256 rem, uint24 fee) internal view {
        (bool ok3, bytes memory r3) =
            address(three).staticcall(abi.encodeCall(SwapMath3Calls.computeSwapStep, (c, t, l, rem, fee)));
        (bool ok4, bytes memory r4) =
            address(four).staticcall(abi.encodeCall(SwapMath4Calls.stepParts, (c, t, l, rem, fee)));
        assertEq(ok4, ok3, "the step's parts revert where the step does");
        if (!ok3) return;
        (uint160 next3,, uint256 out3,) = abi.decode(r3, (uint160, uint256, uint256, uint256));
        (uint160 next4,, uint256 out4,) = abi.decode(r4, (uint160, uint256, uint256, uint256));
        assertEq(next4, next3, "stepNext");
        assertEq(out4, out3, "stepOut");
    }

    function testFuzz_StepParts(uint256 sc, uint256 st, uint128 l, uint256 rem, uint24 fee) public view {
        uint160 c = price(sc);
        uint160 t = price(st);
        if (rem % 4 != 0) rem = bound(rem, 0, 1 << (rem % 200 + 8));
        fee = uint24(bound(fee, 0, PPM_LESS_ONE));
        stepSame(c, t, l, rem, fee);
    }

    function testFuzz_StepPartsNear(int24 tick, uint8 ticks, bool down, uint128 l, uint256 rem, uint24 fee) public view {
        tick = int24(bound(tick, -880_000, 880_000));
        int24 to = down ? tick - int24(uint24(ticks)) : tick + int24(uint24(ticks));
        l = uint128(bound(l, 1, type(uint128).max));
        rem = bound(rem, 0, 1 << (rem % 160 + 8));
        fee = uint24(bound(fee, 0, 100_000));
        stepSame(TickMath.getSqrtRatioAtTick(tick), TickMath.getSqrtRatioAtTick(to), l, rem, fee);
    }

    function testFuzz_StepPartsRaw(uint160 c, uint160 t, uint128 l, uint256 rem, uint24 fee) public view {
        fee = uint24(bound(fee, 0, PPM_LESS_ONE));
        stepSame(c, t, l, rem, fee);
    }

    function testFuzz_Sqrt(uint256 x) public view {
        same(abi.encodeCall(SwapMath3Calls.sqrt, (x)), "sqrt");
        same(abi.encodeCall(SwapMath3Calls.sqrt, (x >> (x % 256))), "sqrt, shifted");
    }

    function testSqrtEdges() public view {
        for (uint256 i; i < 256; i++) {
            uint256 p = uint256(1) << i;
            same(abi.encodeCall(SwapMath3Calls.sqrt, (p)), "sqrt 2^i");
            same(abi.encodeCall(SwapMath3Calls.sqrt, (p - 1)), "sqrt 2^i - 1");
            same(abi.encodeCall(SwapMath3Calls.sqrt, (p + 1)), "sqrt 2^i + 1");
        }
        same(abi.encodeCall(SwapMath3Calls.sqrt, (type(uint256).max)), "sqrt max");
        same(abi.encodeCall(SwapMath3Calls.sqrt, (uint256(0))), "sqrt 0");
    }

    function u(string memory path) internal view returns (uint256) {
        return vm.parseJsonUint(json, path);
    }

    /// The Rust fixtures `LeanSwapMath3Test` holds `LeanSwapMath3` to.
    function testEveryStepEqualsRusts() public view {
        for (uint256 i; i < 200; i++) {
            string memory c = string.concat(".steps[", vm.toString(i), "]");
            (uint160 next, uint256 amountIn, uint256 amountOut, uint256 feeAmount) = LeanSwapMath4.computeSwapStep(
                uint160(u(string.concat(c, ".current"))),
                uint160(u(string.concat(c, ".target"))),
                uint128(u(string.concat(c, ".liquidity"))),
                u(string.concat(c, ".remaining")),
                uint24(u(string.concat(c, ".fee")))
            );
            assertEq(next, u(string.concat(c, ".next")), c);
            assertEq(amountIn, u(string.concat(c, ".amount_in")), c);
            assertEq(amountOut, u(string.concat(c, ".amount_out")), c);
            assertEq(feeAmount, u(string.concat(c, ".fee_amount")), c);
        }
    }

    function testRootsEqualRusts() public view {
        for (uint256 i; i < 30; i++) {
            string memory c = string.concat(".roots[", vm.toString(i), "]");
            assertEq(LeanSwapMath4.sqrt(u(string.concat(c, ".x"))), u(string.concat(c, ".root")), c);
        }
    }

    function testMulDivUpRoundsOnlyARemainder() public pure {
        assertEq(LeanSwapMath4.mulDivUp(6, 4, 3), 8);
        assertEq(LeanSwapMath4.mulDivUp(7, 4, 3), 10);
        assertEq(LeanSwapMath4.mulDivUp(type(uint256).max, 2, 4), type(uint256).max / 2 + 1);
    }
}
