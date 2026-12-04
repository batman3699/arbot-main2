// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Bound, Leg, LeanPools3} from "./LeanPools3.sol";
import {FLAG_CAPPED, FLAG_TRUNCATED, Pos, Sized} from "./LeanSizer3.sol";
import {LeanSwapMath4} from "./LeanSwapMath4.sol";

/// `LeanSizer3`'s walk and quote, integer for integer, for `LeanExecutor4`:
/// the same size, output, boundaries and flags from the same pools, so
/// `apex_math::walk` mirrors it as it mirrors `LeanSizer3`.
/// `test/lean/LeanSizer4.t.sol` holds the two to each other on every case in
/// `sizer3_cases.json` and on random pools.
///
/// What it does not repeat (`LeanSizer3` stays as deployed in
/// `LeanExecutor3`):
///
/// - the pair's margin and scale at a boundary, which `LeanSizer3` computes
///   once to decide whether to go on and again to size the next pair;
/// - the virtual reserves of the first pool, which its scale and the input
///   back from the second pool's boundary both take;
/// - the second pool's output at its boundary, which nothing reads;
/// - a copy of the first pool's position, to see where `dx` would take it;
/// - the input, output and fee of a step that only moves a position, and the
///   input and fee of one that only asks what it would pay;
///
/// and its arithmetic is `LeanSwapMath4`'s. Measured on Base state
/// (`test/fork/LeanExecutor4Fork.t.sol`), a boundary cost 33,500 gas in
/// `LeanSizer3`, about 9,000 of it the tick read a crossing swap then finds
/// warm. In `LeanExecutor4` this library takes 42k to 51k off that test's
/// six- and eight-boundary trades and 5k to 8k off trades inside both
/// pools' ranges; on the walk's fixture cases it sizes for 24.5% less gas.
/// What a boundary still costs is mostly the reads (the next bitmap word, the
/// tick's net) and the exact step arithmetic, which the sizes depend on.
library LeanSizer4 {
    uint256 internal constant Q96 = 0x1000000000000000000000000;
    uint256 internal constant PPM = 1_000_000;

    /// The size to trade, at most `cap`, after at most `maxSteps` boundaries,
    /// each crossing charged at `weiPerGas` in the start token at `rate` (0:
    /// one to one). Size 0: no gap.
    function size(Leg memory a, Leg memory b, uint256 cap, uint256 weiPerGas, uint256 rate, uint256 maxSteps)
        internal
        view
        returns (Sized memory r)
    {
        Pos memory pa = _start(a);
        Pos memory pb = _start(b);
        // The fees' root, scaled by 2^64: the fees do not change in a walk.
        uint256 keep = LeanSwapMath4.sqrt((_keep(a) * _keep(b)) << 128);
        uint256 m = _margin(a, pa, b, pb, keep);
        if (m <= Q96) return r;
        (uint256 aIn, uint256 aOut) = _virtuals(a, pa);
        uint256 sc = _scale(a, aIn, aOut, b, pb);
        uint256 total;
        while (true) {
            uint256 best = LeanSwapMath4.mulDiv(sc, m - Q96, Q96);
            bool clamped = total + best >= cap;
            uint256 dx = clamped ? cap - total : best;
            (uint256 inA, uint256 outA) = _toBoundary(a, pa);
            uint256 inB = _grossToBoundary(b, pb);
            bool hitA = dx >= inA;
            uint256 reach = hitA ? outA : _peek(a, pa, dx);
            bool hitB = reach >= inB;
            if (!hitA && !hitB) {
                total += dx;
                if (clamped) r.flags |= FLAG_CAPPED;
                break;
            }
            bool aFirst = hitA && (!hitB || outA <= inB);
            if (aFirst) {
                _forward(b, pb, outA);
                total += inA;
            } else {
                // The first pool's virtuals are still those at `pa`: it has
                // not moved since they were taken.
                uint256 back = _inputFor(a, aIn, aOut, inB);
                _forward(a, pa, back);
                total += back;
            }
            r.steps++;
            if (r.steps >= maxSteps) {
                r.flags |= FLAG_TRUNCATED;
                if (total > 0) total -= 1;
                break;
            }
            uint256 gas = aFirst ? _cross(a, pa) : _cross(b, pb);
            uint256 cost = _toStart(gas * weiPerGas, rate);
            // `LeanSizer3._gain`, keeping the margin, the first pool's
            // virtuals and the scale for the next pair. No liquidity left in
            // a segment has no gain either: this stops there too.
            m = _margin(a, pa, b, pb, keep);
            uint256 gain;
            if (m > Q96) {
                (aIn, aOut) = _virtuals(a, pa);
                sc = _scale(a, aIn, aOut, b, pb);
                uint256 over = m - Q96;
                gain = LeanSwapMath4.mulDiv(LeanSwapMath4.mulDiv(sc, over, Q96), over, Q96);
            }
            if (gain <= cost) {
                if (total > 0) total -= 1;
                break;
            }
            r.crossGas += gas;
            if (aFirst) _ensure(a, pa);
            else _ensure(b, pb);
        }
        r.size = total;
        if (total != 0) {
            r.mid = quote(a, total);
            r.out = quote(b, r.mid);
        }
    }

    /// What `amountIn` of the leg's input returns from where it was loaded,
    /// step for step as the pool would pay it.
    function quote(Leg memory leg, uint256 amountIn) internal view returns (uint256 out) {
        if (leg.kind == 2) {
            uint256 after_ = amountIn - LeanSwapMath4.mulDiv(amountIn, leg.feePpm, PPM);
            return LeanSwapMath4.mulDiv(after_, leg.reserveOut, leg.reserveIn + after_);
        }
        uint256 remaining = amountIn;
        uint160 sqrtP = leg.sqrtP;
        uint128 liquidity = leg.liquidity;
        uint24 fee = leg.feePpm;
        bool zeroForOne = leg.zeroForOne;
        uint256 k;
        while (remaining != 0) {
            if (k == leg.known) LeanPools3.nextBound(leg);
            Bound memory b = leg.bounds[k];
            uint160 target = b.sqrtPrice;
            (uint160 next, uint256 stepIn, uint256 stepOut, uint256 stepFee) =
                LeanSwapMath4.computeSwapStep(sqrtP, target, liquidity, remaining, fee);
            remaining -= stepIn + stepFee;
            out += stepOut;
            sqrtP = next;
            // Landing exactly on a boundary pays the same crossed or not: not
            // crossing saves reading its net.
            if (sqrtP != target || remaining == 0) break;
            if (b.initialized) {
                liquidity = _applyNet(liquidity, LeanPools3.netOf(leg, k), zeroForOne);
                if (liquidity == 0) revert();
            }
            k++;
        }
    }

    function _start(Leg memory leg) private view returns (Pos memory p) {
        p.sqrtP = leg.sqrtP;
        p.liquidity = leg.liquidity;
        p.reserveIn = leg.reserveIn;
        p.reserveOut = leg.reserveOut;
        if (leg.kind != 2 && leg.known == 0) LeanPools3.nextBound(leg);
    }

    function _ensure(Leg memory leg, Pos memory p) private view {
        if (p.k == leg.known) LeanPools3.nextBound(leg);
    }

    function _keep(Leg memory leg) private pure returns (uint256) {
        if (leg.feePpm >= PPM) revert();
        return PPM - leg.feePpm;
    }

    function _toStart(uint256 wei_, uint256 rate) private pure returns (uint256) {
        return rate == 0 ? wei_ : LeanSwapMath4.mulDivUp(wei_, rate, 1e18);
    }

    /// The constant product the leg sits on: what goes in, what comes out.
    function _virtuals(Leg memory leg, Pos memory p) private pure returns (uint256 vIn, uint256 vOut) {
        if (leg.kind == 2) return (p.reserveIn, p.reserveOut);
        uint256 zero = _zero(p);
        uint256 one = LeanSwapMath4.mulDiv(p.liquidity, p.sqrtP, Q96);
        return leg.zeroForOne ? (zero, one) : (one, zero);
    }

    /// The virtual reserve that goes in, alone.
    function _virtualIn(Leg memory leg, Pos memory p) private pure returns (uint256) {
        if (leg.kind == 2) return p.reserveIn;
        // Token1's virtual reserve is taken only to be dropped when token0
        // goes in; `_zero` is taken either way, as `LeanSizer3` takes it.
        uint256 zero = _zero(p);
        return leg.zeroForOne ? zero : LeanSwapMath4.mulDiv(p.liquidity, p.sqrtP, Q96);
    }

    /// `L · 2^96 / √P`: `L · 2^96` has at most 224 bits. Reverts on a zero
    /// price, as `FullMath.mulDiv` does.
    function _zero(Pos memory p) private pure returns (uint256) {
        uint256 sqrtP = p.sqrtP;
        if (sqrtP == 0) revert();
        unchecked {
            return (uint256(p.liquidity) << 96) / sqrtP;
        }
    }

    /// `sqrt(out / in)`, Q96.
    function _root(Leg memory leg, Pos memory p) private pure returns (uint256) {
        if (leg.kind == 2) {
            return LeanSwapMath4.sqrt(LeanSwapMath4.mulDiv(p.reserveOut, 1 << 192, p.reserveIn));
        }
        if (leg.zeroForOne) return p.sqrtP;
        uint256 sqrtP = p.sqrtP;
        if (sqrtP == 0) revert();
        unchecked {
            return (Q96 << 96) / sqrtP;
        }
    }

    /// The pair's `sqrt(a / b)`, Q96: above one in Q96, a trade pays. `keep`
    /// is the fees' root, scaled by 2^64: in whole ppm it would blur a small gap.
    function _margin(Leg memory a, Pos memory pa, Leg memory b, Pos memory pb, uint256 keep)
        private
        pure
        returns (uint256)
    {
        uint256 roots = LeanSwapMath4.mulDiv(_root(a, pa), _root(b, pb), Q96);
        return LeanSwapMath4.mulDiv(roots, keep, PPM << 64);
    }

    /// `b / c`: the best input is this times the margin less one. `aIn` and
    /// `aOut` are the first pool's virtuals at its position.
    function _scale(Leg memory a, uint256 aIn, uint256 aOut, Leg memory b, Pos memory pb)
        private
        pure
        returns (uint256)
    {
        uint256 bIn = _virtualIn(b, pb);
        return LeanSwapMath4.mulDiv(aIn, bIn * PPM * PPM, _keep(a) * (bIn * PPM + _keep(b) * aOut));
    }

    /// The gross input taking the leg to its boundary, and the output there.
    function _toBoundary(Leg memory leg, Pos memory p) private pure returns (uint256 gross, uint256 out) {
        if (leg.kind == 2) return (type(uint256).max, type(uint256).max);
        uint160 target = leg.bounds[p.k].sqrtPrice;
        uint256 netIn;
        if (leg.zeroForOne) {
            netIn = LeanSwapMath4.amount0Delta(target, p.sqrtP, p.liquidity, true);
            out = LeanSwapMath4.amount1Delta(target, p.sqrtP, p.liquidity, false);
        } else {
            netIn = LeanSwapMath4.amount1Delta(p.sqrtP, target, p.liquidity, true);
            out = LeanSwapMath4.amount0Delta(p.sqrtP, target, p.liquidity, false);
        }
        gross = LeanSwapMath4.mulDivUp(netIn, PPM, _keep(leg));
    }

    /// `_toBoundary`'s gross alone. The output it skips cannot revert: its
    /// prices are never zero (a loaded pool's, a swap's result, or a tick's).
    function _grossToBoundary(Leg memory leg, Pos memory p) private pure returns (uint256) {
        if (leg.kind == 2) return type(uint256).max;
        uint160 target = leg.bounds[p.k].sqrtPrice;
        uint256 netIn = leg.zeroForOne
            ? LeanSwapMath4.amount0Delta(target, p.sqrtP, p.liquidity, true)
            : LeanSwapMath4.amount1Delta(p.sqrtP, target, p.liquidity, true);
        return LeanSwapMath4.mulDivUp(netIn, PPM, _keep(leg));
    }

    /// What `amount` in would return inside the segment, the leg left where
    /// it is: `LeanSizer3._forward` on a copy.
    function _peek(Leg memory leg, Pos memory p, uint256 amount) private pure returns (uint256 out) {
        if (amount == 0) return 0;
        if (leg.kind == 2) {
            uint256 after_ = amount - LeanSwapMath4.mulDiv(amount, leg.feePpm, PPM);
            return LeanSwapMath4.mulDiv(after_, p.reserveOut, p.reserveIn + after_);
        }
        return LeanSwapMath4.stepOut(p.sqrtP, leg.bounds[p.k].sqrtPrice, p.liquidity, amount, leg.feePpm);
    }

    /// Move forward by `amount` in, inside the segment. Nothing reads the
    /// output, so a pool on ticks takes the step's price alone.
    function _forward(Leg memory leg, Pos memory p, uint256 amount) private pure {
        if (amount == 0) return;
        if (leg.kind == 2) {
            uint256 after_ = amount - LeanSwapMath4.mulDiv(amount, leg.feePpm, PPM);
            uint256 out = LeanSwapMath4.mulDiv(after_, p.reserveOut, p.reserveIn + after_);
            p.reserveIn += after_;
            p.reserveOut -= out;
            return;
        }
        p.sqrtP = LeanSwapMath4.stepNext(p.sqrtP, leg.bounds[p.k].sqrtPrice, p.liquidity, amount, leg.feePpm);
    }

    /// The gross input that returns `out` from the segment, rounded up, from
    /// the leg's virtuals at its position.
    function _inputFor(Leg memory leg, uint256 vIn, uint256 vOut, uint256 out) private pure returns (uint256) {
        uint256 net = LeanSwapMath4.mulDivUp(out, vIn, vOut - out);
        return LeanSwapMath4.mulDivUp(net, PPM, _keep(leg));
    }

    /// Step onto the boundary, and past it. Returns the crossing's gas, 0 at
    /// a word's edge.
    function _cross(Leg memory leg, Pos memory p) private view returns (uint256 gas) {
        Bound memory b = leg.bounds[p.k];
        p.sqrtP = b.sqrtPrice;
        p.k++;
        if (!b.initialized) return 0;
        p.liquidity = _applyNet(p.liquidity, LeanPools3.netOf(leg, p.k - 1), leg.zeroForOne);
        return leg.crossGas;
    }

    function _applyNet(uint128 liquidity, int128 net, bool zeroForOne) private pure returns (uint128) {
        int256 signed = zeroForOne ? -int256(net) : int256(net);
        return signed >= 0 ? liquidity + uint128(uint256(signed)) : liquidity - uint128(uint256(-signed));
    }
}
