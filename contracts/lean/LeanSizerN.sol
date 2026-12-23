// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Bound, Leg, LeanPools3} from "./LeanPools3.sol";
import {FLAG_CAPPED, FLAG_TRUNCATED, Sized} from "./LeanSizer3.sol";
import {LeanSwapMath4} from "./LeanSwapMath4.sol";

/// Where one leg's walk ended: what it paid, the constant product it then sits
/// on (what goes in, what comes out), and the boundaries it crossed.
struct LegEnd {
    bool ok;
    uint256 out;
    uint256 vIn;
    uint256 vOut;
    uint256 crossGas;
    uint256 steps;
}

/// The chain of legs evaluated at one input `x`: its exact output, and the
/// chain's local curve there, `out(x + d) = out(x) + alpha·d / (1 + gamma·d)`
/// until a leg meets a boundary. `alpha` is the marginal rate, Q96; `gamma`
/// is per unit of input, Q192.
struct ChainAt {
    bool ok;
    uint256 x;
    uint256 mid;
    uint256 out;
    uint256 crossGas;
    uint256 steps;
    uint256 alpha;
    uint256 gamma;
}

/// The size `LeanExecutor4` trades on three or four hops (P0-1b), and its
/// exact output. Two hops keep `LeanSizer3`'s closed-form walk (`LeanSizer4`).
/// Its arithmetic is `LeanSwapMath4`'s: `LeanSwapMath3`'s and `FullMath`'s
/// results, revert for revert, at less gas.
///
/// A search over the exact quote chain, at most 24 evaluations, the walk held
/// to the plan's step limit as `LeanSizer3` holds it: the whole trade may reach
/// `maxSteps` boundaries over all its hops and crosses at most `maxSteps − 1`
/// of them (the runtime's gas limit pays for that many). Each evaluation walks every leg as its
/// pool would swap, so its output is what the swaps return. Its end state also
/// gives the chain's local curve: inside one segment per leg every leg is a
/// constant product, and so is their composition, whose best input has a
/// closed form. The search steps to that best input (exact when no leg meets a
/// boundary on the way), keeping a bracket and halving it when a step would
/// leave it, until a step moves the input by less than 1/4096 of it. The first
/// step is the closed form at the pools' spot: with no boundary in reach, one
/// evaluation sizes the trade.
///
/// Crossing gas is charged at `weiPerGas`, in the start token at `rate`, and
/// the evaluated input netting the most after it is the size. Unlike the
/// two-hop walk, the search does not stop short of a boundary whose crossing
/// costs more than the segment beyond it pays: it only compares the points it
/// evaluated. The floor is still checked on what the swaps return.
///
/// P1-2: `apex_math::walk::search` mirrors it integer for integer, held to it
/// case for case by `crates/apex-exec/tests/fixtures/sizer_n_cases.json`
/// (`test/lean/LeanSizerN.t.sol`), so the runtime predicts this size to the
/// unit.
library LeanSizerN {
    uint256 internal constant Q96 = 0x1000000000000000000000000;
    uint256 internal constant Q192 = 1 << 192;
    uint256 internal constant PPM = 1_000_000;
    uint256 internal constant MAX_EVALS = 24;

    /// The size to trade on `legs`, at most `cap`. Size 0: no gap, or none
    /// that nets anything after its crossings.
    function size(Leg[] memory legs, uint256 cap, uint256 weiPerGas, uint256 rate, uint256 maxSteps)
        internal
        view
        returns (Sized memory r)
    {
        // At the spot no leg walks, so no boundary is read.
        ChainAt memory at = evaluate(legs, 0, maxSteps);
        if (!at.ok || cap == 0) return r;
        uint256 m = margin(at.alpha);
        if (m <= Q96) return r;

        ChainAt memory best;
        int256 bestNet;
        // The optimum lies in (lo, hi]. `past`: hi was evaluated, and is past
        // the optimum or the step limit; else hi is the cap, not yet evaluated.
        uint256 lo;
        uint256 hi = cap;
        bool past;
        uint256 x = _forward(0, m, at.gamma, hi, past);
        for (uint256 n; n < MAX_EVALS; ++n) {
            at = evaluate(legs, x, maxSteps);
            uint256 next;
            if (!at.ok) {
                r.flags |= FLAG_TRUNCATED;
                (hi, past) = (x, true);
                next = lo + (x - lo) / 2;
            } else {
                int256 net = int256(at.out) - int256(x) - int256(_toStart(at.crossGas * weiPerGas, rate));
                if (net > bestNet) (bestNet, best) = (net, at);
                m = margin(at.alpha);
                if (m > Q96) {
                    lo = x;
                    // Still gaining at the cap: the cap holds the size.
                    if (x == cap) break;
                    next = _forward(x, m, at.gamma, hi, past);
                } else {
                    (hi, past) = (x, true);
                    next = _backward(x, m, at.gamma, lo);
                }
            }
            if (next == x || next == lo || (past && next >= hi) || _near(next, x)) break;
            x = next;
        }
        if (bestNet <= 0) return Sized(0, 0, 0, 0, 0, r.flags);
        r.size = best.x;
        r.mid = best.mid;
        r.out = best.out;
        r.crossGas = best.crossGas;
        r.steps = best.steps;
        if (best.x == cap) r.flags |= FLAG_CAPPED;
    }

    /// The chain at input `x`: every leg walked in turn on the previous leg's
    /// output. Not `ok` when the legs together would cross `maxSteps`
    /// boundaries or more, or a leg would run out of liquidity.
    function evaluate(Leg[] memory legs, uint256 x, uint256 maxSteps) internal view returns (ChainAt memory at) {
        at.x = x;
        at.alpha = Q96;
        uint256 amount = x;
        // The codec holds maxSteps to 1..16.
        uint256 budget = maxSteps - 1;
        for (uint256 i; i < legs.length; ++i) {
            LegEnd memory w = walk(legs[i], amount, budget);
            if (!w.ok) return at;
            budget -= w.steps;
            uint256 keep = PPM - legs[i].feePpm;
            // Composed curves: gamma += alpha · gamma_i, alpha *= alpha_i.
            at.gamma += LeanSwapMath4.mulDiv(at.alpha, LeanSwapMath4.mulDiv(Q192, keep, PPM) / w.vIn, Q96);
            at.alpha = LeanSwapMath4.mulDiv(LeanSwapMath4.mulDiv(at.alpha, LeanSwapMath4.mulDiv(w.vOut, Q96, w.vIn), Q96), keep, PPM);
            at.crossGas += w.crossGas;
            at.steps += w.steps;
            if (i == 0) at.mid = w.out;
            amount = w.out;
        }
        at.out = amount;
        at.ok = true;
    }

    /// One leg's exact-input walk from where it was loaded, step for step as
    /// the pool would pay it (`LeanSizer3.quote`), crossing at most `allowed`
    /// boundaries: not `ok` if it must cross more.
    function walk(Leg memory leg, uint256 amountIn, uint256 allowed) internal view returns (LegEnd memory w) {
        if (leg.kind == 2) {
            uint256 after_ = amountIn - LeanSwapMath4.mulDiv(amountIn, leg.feePpm, PPM);
            w.out = LeanSwapMath4.mulDiv(after_, leg.reserveOut, leg.reserveIn + after_);
            (w.vIn, w.vOut) = (leg.reserveIn + after_, leg.reserveOut - w.out);
            w.ok = true;
            return w;
        }
        uint160 sqrtP = leg.sqrtP;
        uint128 liquidity = leg.liquidity;
        uint256 remaining = amountIn;
        uint256 k;
        while (remaining != 0) {
            if (k == leg.known) LeanPools3.nextBound(leg);
            Bound memory b = leg.bounds[k];
            (uint160 next, uint256 stepIn, uint256 stepOut, uint256 stepFee) =
                LeanSwapMath4.computeSwapStep(sqrtP, b.sqrtPrice, liquidity, remaining, leg.feePpm);
            remaining -= stepIn + stepFee;
            w.out += stepOut;
            sqrtP = next;
            // Landing exactly on a boundary pays the same crossed or not.
            if (sqrtP != b.sqrtPrice || remaining == 0) break;
            if (k + 1 > allowed) return w;
            if (b.initialized) {
                liquidity = _applyNet(liquidity, LeanPools3.netOf(leg, k), leg.zeroForOne);
                if (liquidity == 0) return w;
                w.crossGas += leg.crossGas;
            }
            k++;
        }
        w.steps = k;
        uint256 zero = LeanSwapMath4.mulDiv(liquidity, Q96, sqrtP);
        uint256 one = LeanSwapMath4.mulDiv(liquidity, sqrtP, Q96);
        (w.vIn, w.vOut) = leg.zeroForOne ? (zero, one) : (one, zero);
        w.ok = w.vIn != 0;
    }

    /// `sqrt(alpha)`, Q96: above one, a little more input still pays.
    function margin(uint256 alpha) internal pure returns (uint256) {
        return alpha < 1 << 160 ? LeanSwapMath4.sqrt(alpha << 96) : LeanSwapMath4.sqrt(alpha) << 48;
    }

    /// The local curve's best input from `x`, forward: `(m − 1) / gamma`, kept
    /// below an evaluated `hi` (halving towards it when the step would reach
    /// it) and at most the cap.
    function _forward(uint256 x, uint256 m, uint256 gamma, uint256 hi, bool past) private pure returns (uint256) {
        uint256 d = gamma == 0 ? type(uint256).max : LeanSwapMath4.mulDiv(m - Q96, Q96, gamma);
        if (d == 0) d = 1;
        if (d < hi - x) return x + d;
        return past ? x + (hi - x) / 2 : hi;
    }

    /// The local curve's best input from `x`, backward, kept above `lo`.
    function _backward(uint256 x, uint256 m, uint256 gamma, uint256 lo) private pure returns (uint256) {
        uint256 d = gamma == 0 ? type(uint256).max : LeanSwapMath4.mulDiv(Q96 - m, Q96, gamma);
        if (d == 0) d = 1;
        return d < x - lo ? x - d : lo + (x - lo) / 2;
    }

    /// A step of under 1/4096 of the input: what is left to gain is under a
    /// few parts in ten million of the profit.
    function _near(uint256 a, uint256 b) private pure returns (bool) {
        return (a > b ? a - b : b - a) <= b >> 12;
    }

    function _toStart(uint256 wei_, uint256 rate) private pure returns (uint256) {
        return rate == 0 ? wei_ : LeanSwapMath4.mulDivUp(wei_, rate, 1e18);
    }

    function _applyNet(uint128 liquidity, int128 net, bool zeroForOne) private pure returns (uint128) {
        int256 signed = zeroForOne ? -int256(net) : int256(net);
        return signed >= 0 ? liquidity + uint128(uint256(signed)) : liquidity - uint128(uint256(-signed));
    }
}
