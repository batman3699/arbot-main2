// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

/// `LeanSwapMath3` and the `FullMath.mulDiv` under it, result for result and
/// revert for revert, at a fraction of the gas: `LeanExecutor4` sizes and
/// quotes with it. `apex_math::cl_math` mirrors `LeanSwapMath3`, so it mirrors
/// this too. `test/lean/LeanSwapMath4.t.sol` holds the two libraries to each
/// other on random inputs, and this one to `swap_steps3.json`.
///
/// Measured under the repo's `via_ir` build, `FullMath.mulDiv` costs about 240
/// gas on its one-word path and a swap step 2,000 to 3,400. The arithmetic is
/// the same here; the call and checking overhead around it is what goes.
///
/// Assembly reads only `uint256` locals: every narrower argument is widened
/// in Solidity first, so no high bit a caller left dirty is read.
library LeanSwapMath4 {
    uint256 internal constant Q96 = 0x1000000000000000000000000;
    uint256 internal constant PPM = 1_000_000;

    /// `floor(a · b / d)` over 512 bits, as `FullMath.mulDiv`: reverts when
    /// `d` is 0 or the result does not fit.
    function mulDiv(uint256 a, uint256 b, uint256 d) internal pure returns (uint256 r) {
        assembly ("memory-safe") {
            let mm := mulmod(a, b, not(0))
            let p0 := mul(a, b)
            let p1 := sub(sub(mm, p0), lt(mm, p0))
            switch p1
            case 0 {
                if iszero(d) { revert(0, 0) }
                r := div(p0, d)
            }
            default {
                if iszero(gt(d, p1)) { revert(0, 0) }
                let rem := mulmod(a, b, d)
                p1 := sub(p1, gt(rem, p0))
                p0 := sub(p0, rem)
                let twos := and(d, sub(0, d))
                d := div(d, twos)
                p0 := div(p0, twos)
                twos := add(div(sub(0, twos), twos), 1)
                p0 := or(p0, mul(p1, twos))
                let inv := xor(mul(3, d), 2)
                inv := mul(inv, sub(2, mul(d, inv)))
                inv := mul(inv, sub(2, mul(d, inv)))
                inv := mul(inv, sub(2, mul(d, inv)))
                inv := mul(inv, sub(2, mul(d, inv)))
                inv := mul(inv, sub(2, mul(d, inv)))
                inv := mul(inv, sub(2, mul(d, inv)))
                r := mul(p0, inv)
            }
        }
    }

    /// `mulDiv`, rounded up: one more when there is a remainder. Reverts
    /// where `mulDiv` does, and when the result would pass the largest word.
    function mulDivUp(uint256 a, uint256 b, uint256 d) internal pure returns (uint256 r) {
        r = mulDiv(a, b, d);
        assembly ("memory-safe") {
            if mulmod(a, b, d) {
                r := add(r, 1)
                if iszero(r) { revert(0, 0) }
            }
        }
    }

    /// `a / b`, rounded up. Reverts when `b` is 0.
    function divUp(uint256 a, uint256 b) internal pure returns (uint256 r) {
        assembly ("memory-safe") {
            if iszero(b) { revert(0, 0) }
            r := add(div(a, b), iszero(iszero(mod(a, b))))
        }
    }

    /// `L · (√b − √a) / (√a · √b)`, Q96.
    function amount0Delta(uint160 a, uint160 b, uint128 liquidity, bool roundUp) internal pure returns (uint256) {
        if (a > b) (a, b) = (b, a);
        if (a == 0) revert();
        uint256 n1 = uint256(liquidity) << 96;
        uint256 n2;
        unchecked {
            n2 = uint256(b) - uint256(a);
        }
        if (roundUp) return divUp(mulDivUp(n1, n2, b), a);
        return mulDiv(n1, n2, b) / a;
    }

    /// `L · (√b − √a)`, Q96. `L · d` has at most 288 bits, so the quotient by
    /// 2^96 always fits: the high word shifted up, the low word shifted down,
    /// and the remainder is the low word's low 96 bits.
    function amount1Delta(uint160 a, uint160 b, uint128 liquidity, bool roundUp) internal pure returns (uint256 r) {
        if (a > b) (a, b) = (b, a);
        uint256 l = liquidity;
        uint256 d;
        unchecked {
            d = uint256(b) - uint256(a);
        }
        uint256 rest;
        assembly ("memory-safe") {
            let mm := mulmod(l, d, not(0))
            let p0 := mul(l, d)
            let p1 := sub(sub(mm, p0), lt(mm, p0))
            r := or(shl(160, p1), shr(96, p0))
            rest := and(p0, 0xffffffffffffffffffffffff)
        }
        if (roundUp && rest != 0) {
            unchecked {
                r += 1;
            }
        }
    }

    /// The price after `amountIn` (net of fee) goes in: rounded up when token0
    /// goes in, down when token1 does, so the output is never overstated.
    function nextSqrtFromInput(uint160 sqrtP, uint128 liquidity, uint256 amountIn, bool zeroForOne)
        internal
        pure
        returns (uint160)
    {
        if (sqrtP == 0 || liquidity == 0) revert();
        if (amountIn == 0) return sqrtP;
        uint256 p = sqrtP;
        uint256 l = liquidity;
        if (zeroForOne) {
            uint256 n1 = l << 96;
            unchecked {
                uint256 product = amountIn * p;
                if (product / amountIn == p) {
                    uint256 denominator = n1 + product;
                    if (denominator >= n1) return uint160(mulDivUp(n1, p, denominator));
                }
            }
            uint256 sum;
            unchecked {
                sum = n1 / p + amountIn;
            }
            if (sum < amountIn) revert();
            return uint160(divUp(n1, sum));
        }
        // `amountIn · 2^96 / L`: one word unless `amountIn` passes 160 bits.
        uint256 step;
        if (amountIn >> 160 == 0) {
            unchecked {
                step = (amountIn << 96) / l;
            }
        } else {
            step = mulDiv(amountIn, Q96, l);
        }
        uint256 next;
        unchecked {
            next = p + step;
        }
        if (next < step || next > type(uint160).max) revert();
        return uint160(next);
    }

    /// One exact-input step from `current` towards `target` with `remaining` in.
    function computeSwapStep(uint160 current, uint160 target, uint128 liquidity, uint256 remaining, uint24 feePips)
        internal
        pure
        returns (uint160 next, uint256 amountIn, uint256 amountOut, uint256 feeAmount)
    {
        bool zeroForOne = current >= target;
        if (feePips > PPM) revert();
        uint256 keep;
        unchecked {
            keep = PPM - feePips;
        }
        uint256 lessFee = mulDiv(remaining, keep, PPM);
        amountIn = zeroForOne ? amount0Delta(target, current, liquidity, true) : amount1Delta(current, target, liquidity, true);
        if (lessFee >= amountIn) {
            next = target;
        } else {
            next = nextSqrtFromInput(current, liquidity, lessFee, zeroForOne);
        }
        bool reached = next == target;
        if (zeroForOne) {
            if (!reached) amountIn = amount0Delta(next, current, liquidity, true);
            amountOut = amount1Delta(next, current, liquidity, false);
        } else {
            if (!reached) amountIn = amount1Delta(current, next, liquidity, true);
            amountOut = amount0Delta(current, next, liquidity, false);
        }
        if (reached) {
            feeAmount = mulDivUp(amountIn, feePips, keep);
        } else {
            if (amountIn > remaining) revert();
            unchecked {
                feeAmount = remaining - amountIn;
            }
        }
    }

    /// `computeSwapStep`'s price alone, for a walk that moves a position and
    /// reads nothing else of the step. The parts it skips cannot revert once
    /// the fee is below one million: `test/lean/LeanSwapMath4.t.sol` holds it
    /// to `computeSwapStep` on random steps.
    function stepNext(uint160 current, uint160 target, uint128 liquidity, uint256 remaining, uint24 feePips)
        internal
        pure
        returns (uint160)
    {
        bool zeroForOne = current >= target;
        if (feePips > PPM) revert();
        uint256 lessFee = mulDiv(remaining, PPM - feePips, PPM);
        uint256 toTarget = zeroForOne
            ? amount0Delta(target, current, liquidity, true)
            : amount1Delta(current, target, liquidity, true);
        if (lessFee >= toTarget) return target;
        return nextSqrtFromInput(current, liquidity, lessFee, zeroForOne);
    }

    /// `computeSwapStep`'s output alone, for a walk that asks what a step
    /// would pay without taking it.
    function stepOut(uint160 current, uint160 target, uint128 liquidity, uint256 remaining, uint24 feePips)
        internal
        pure
        returns (uint256)
    {
        uint160 next = stepNext(current, target, liquidity, remaining, feePips);
        return current >= target
            ? amount1Delta(next, current, liquidity, false)
            : amount0Delta(current, next, liquidity, false);
    }

    /// The integer square root, rounded down: Newton's method from the power
    /// of two above the root, as `LeanSwapMath3.sqrt`.
    function sqrt(uint256 x) internal pure returns (uint256 z) {
        assembly ("memory-safe") {
            if x {
                // The index of the highest set bit.
                let l := shl(7, lt(0xffffffffffffffffffffffffffffffff, x))
                l := or(l, shl(6, lt(0xffffffffffffffff, shr(l, x))))
                l := or(l, shl(5, lt(0xffffffff, shr(l, x))))
                l := or(l, shl(4, lt(0xffff, shr(l, x))))
                l := or(l, shl(3, lt(0xff, shr(l, x))))
                l := or(l, shl(2, lt(0xf, shr(l, x))))
                l := or(l, shl(1, lt(0x3, shr(l, x))))
                l := or(l, lt(0x1, shr(l, x)))
                z := shl(add(shr(1, l), 1), 1)
                let y := shr(1, add(z, div(x, z)))
                for {} lt(y, z) {} {
                    z := y
                    y := shr(1, add(z, div(x, z)))
                }
            }
        }
    }
}
