//! P1-2: the size `LeanExecutor4` trades on three or four hops
//! (`contracts/lean/LeanSizerN.sol`, P0-1b), mirrored integer for integer.
//!
//! # A search, not a walk
//!
//! Two hops keep [`super::walk`]'s closed form. On more, the contract searches
//! the exact quote chain, at most [`MAX_EVALS`] evaluations. Each evaluation
//! walks every leg step for step as its pool would swap it, so its output is
//! what the swaps return, and its end state gives the chain's local curve,
//! `out(x + d) = out(x) + alpha·d / (1 + gamma·d)`, until a leg meets a
//! boundary. The search steps to that curve's best input, keeping a bracket
//! and halving it when a step would leave it, until a step moves the input by
//! under 1/4096 of it.
//!
//! Here the rounding picks the size, so the mirror is the contract's to the
//! unit, flags and all: `tests/sizer_n_cases.rs` writes the cases that
//! `test/lean/LeanSizerN.t.sol` holds the contract to.
//!
//! # The step limit
//!
//! The whole trade may reach `max_steps` boundaries over all its hops and
//! crosses at most `max_steps − 1` of them, the legs drawing on one budget in
//! hop order. An evaluation that would cross more is refused, and the search
//! halves back towards what it knows ([`Searched::truncated`]).
//!
//! # Where the mirror stops
//!
//! A leg that walks past what its ladder is known over cannot be mirrored: the
//! contract reads the chain's bitmap there. That evaluation is refused as one
//! past the step limit is, and the answer is flagged
//! [`Searched::ladder_end`]: the contract may size further.

use super::{hop_quote, to_start, Run, WalkLeg, WalkPrice, PPM};
use crate::cl_math::{compute_swap_step, mul_div_checked, q96};
use ethers_core::types::{I256, U256};

/// The most evaluations the search makes: the contract's `MAX_EVALS`.
pub const MAX_EVALS: u32 = 24;

/// The chain of legs at one input `x`, the contract's `ChainAt`: its exact
/// output, and its local curve there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChainAt {
    /// False: the legs would cross more boundaries than the step limit allows,
    /// a leg would run out of liquidity, or (`ladder_end`) the mirror can't
    /// say. The fields after it are then as far as the legs got.
    pub ok: bool,
    pub x: U256,
    /// Hop 0's output.
    pub mid: U256,
    /// The last hop's output.
    pub out: U256,
    /// Crossing gas of the initialized ticks crossed.
    pub cross_gas: u64,
    /// Boundaries crossed over every leg, word edges included.
    pub steps: u32,
    /// The marginal rate, Q96.
    pub alpha: U256,
    /// The curve's bend per unit of input, Q192.
    pub gamma: U256,
    /// A leg walked past its ladder. Not the contract's: it reads on.
    pub ladder_end: bool,
}

/// What the search sized: the contract's `Sized`, and whether the mirror met
/// a ladder's end on the way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Searched {
    /// Zero: no gap, or none that nets anything after its crossings.
    pub size: U256,
    /// Hop 0's output at the size.
    pub mid: U256,
    /// The route's output at the size, as the swaps pay it.
    pub out: U256,
    pub cross_gas: u64,
    pub steps: u32,
    /// `FLAG_CAPPED`: the size is the cap.
    pub capped: bool,
    /// `FLAG_TRUNCATED`: an evaluation was refused, at the step limit or at a
    /// leg's last liquidity (with `ladder_end`, perhaps at a ladder's end).
    pub truncated: bool,
    /// An evaluation walked past a ladder: the contract may size differently.
    pub ladder_end: bool,
}

/// What a search did, which its gas follows ([`search_work`]): the
/// evaluations it made (the spot's among them), the legs they walked, and the
/// swap steps those walks computed; then the chain reads the contract makes
/// once and keeps across evaluations (`LeanPools3.nextBound`, `netOf`): each
/// leg's boundaries found, and the liquidity nets of the initialized ones it
/// crossed, the most any one evaluation reached on that leg.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
    pub evals: u32,
    pub legs: u32,
    pub swap_steps: u32,
    pub bounds: u32,
    pub nets: u32,
}

/// One leg's walk, counted: the swap steps it computed, the boundaries it
/// found, and the initialized ones it crossed.
#[derive(Clone, Copy, Default)]
struct LegCount {
    swap_steps: u32,
    bounds: u32,
    nets: u32,
}

/// A search's count as it goes: its [`Work`], and each leg's reach so far.
struct Tally {
    work: Work,
    reach: Vec<(u32, u32)>,
}

impl Tally {
    fn new(legs: usize) -> Self {
        Self { work: Work::default(), reach: vec![(0, 0); legs] }
    }

    fn walked(&mut self, leg: usize, c: LegCount) {
        self.work.legs = self.work.legs.saturating_add(1);
        self.work.swap_steps = self.work.swap_steps.saturating_add(c.swap_steps);
        if let Some(r) = self.reach.get_mut(leg) {
            *r = (r.0.max(c.bounds), r.1.max(c.nets));
        }
    }

    fn done(self) -> Work {
        let (bounds, nets) = self.reach.iter().fold((0u32, 0u32), |(b, n), r| (b.saturating_add(r.0), n.saturating_add(r.1)));
        Work { bounds, nets, ..self.work }
    }
}

/// Where one leg's walk ended: what it paid, the constant product it then
/// sits on (what goes in, what comes out), and the boundaries it crossed.
struct LegEnd {
    out: U256,
    v_in: U256,
    v_out: U256,
    cross_gas: u64,
    steps: u32,
    fee_ppm: u32,
}

enum LegWalk {
    Ended(LegEnd),
    /// The contract's `ok` false: past the step limit, or out of liquidity.
    Refused,
    LadderEnd,
}

/// One leg's exact-input walk from where it was loaded, step for step as the
/// pool would pay it, crossing at most `allowed` boundaries. `None` where the
/// contract reverts, or for an empty leg, which it never sizes.
fn walk_leg(leg: &WalkLeg, amount_in: U256, allowed: u32, count: &mut LegCount) -> Option<LegWalk> {
    let mut run = Run::new(leg)?;
    let fee_ppm = run.fee_ppm;
    if run.ladder.is_none() {
        let out = run.forward(amount_in)?;
        let (v_in, v_out) = run.virtuals()?;
        return Some(LegWalk::Ended(LegEnd { out, v_in, v_out, cross_gas: 0, steps: 0, fee_ppm }));
    }
    let mut remaining = amount_in;
    let (mut out, mut steps, mut cross_gas) = (U256::zero(), 0u32, 0u64);
    while !remaining.is_zero() {
        if run.bound.is_none() {
            if !run.load()? {
                return Some(LegWalk::LadderEnd);
            }
            count.bounds += 1;
        }
        let b = run.bound?;
        count.swap_steps += 1;
        let step = compute_swap_step(run.sqrt, b.sqrt, run.liquidity, remaining, fee_ppm)?;
        remaining = remaining.checked_sub(step.amount_in.checked_add(step.fee_amount)?)?;
        out = out.checked_add(step.amount_out)?;
        run.sqrt = step.sqrt_price_next;
        // Landing exactly on a boundary pays the same crossed or not.
        if run.sqrt != b.sqrt || remaining.is_zero() {
            break;
        }
        if steps + 1 > allowed {
            return Some(LegWalk::Refused);
        }
        count.nets += u32::from(b.initialized);
        cross_gas = cross_gas.saturating_add(run.cross()?);
        if run.liquidity == 0 {
            return Some(LegWalk::Refused);
        }
        steps += 1;
    }
    let (v_in, v_out) = run.virtuals()?;
    if v_in.is_zero() {
        return Some(LegWalk::Refused);
    }
    Some(LegWalk::Ended(LegEnd { out, v_in, v_out, cross_gas, steps, fee_ppm }))
}

/// The chain at input `x`: every leg walked in turn on the previous leg's
/// output, the legs sharing `max_steps − 1` crossings. `None` where the
/// contract reverts: its arithmetic overflows, `max_steps` is 0 (the codec
/// refuses it), or a leg is empty.
pub fn evaluate(legs: &[WalkLeg], x: U256, max_steps: u32) -> Option<ChainAt> {
    evaluate_in(legs, x, max_steps, &mut Tally::new(legs.len()))
}

fn evaluate_in(legs: &[WalkLeg], x: U256, max_steps: u32, tally: &mut Tally) -> Option<ChainAt> {
    tally.work.evals = tally.work.evals.saturating_add(1);
    let mut at = ChainAt { x, alpha: q96(), ..ChainAt::default() };
    let mut amount = x;
    let mut budget = max_steps.checked_sub(1)?;
    let (ppm, q192) = (U256::from(PPM), U256::one() << 192);
    for (i, leg) in legs.iter().enumerate() {
        let mut count = LegCount::default();
        let walked = walk_leg(leg, amount, budget, &mut count);
        tally.walked(i, count);
        let w = match walked? {
            LegWalk::Ended(w) => w,
            LegWalk::Refused => return Some(at),
            LegWalk::LadderEnd => return Some(ChainAt { ladder_end: true, ..at }),
        };
        budget = budget.checked_sub(w.steps)?;
        let keep = U256::from(PPM.checked_sub(u64::from(w.fee_ppm))?);
        // Composed curves: gamma += alpha · gamma_i, alpha *= alpha_i.
        let bend = mul_div_checked(q192, keep, ppm)?.checked_div(w.v_in)?;
        at.gamma = at.gamma.checked_add(mul_div_checked(at.alpha, bend, q96())?)?;
        let rate = mul_div_checked(w.v_out, q96(), w.v_in)?;
        at.alpha = mul_div_checked(mul_div_checked(at.alpha, rate, q96())?, keep, ppm)?;
        at.cross_gas = at.cross_gas.saturating_add(w.cross_gas);
        at.steps = at.steps.saturating_add(w.steps);
        if i == 0 {
            at.mid = w.out;
        }
        amount = w.out;
    }
    at.out = amount;
    at.ok = true;
    Some(at)
}

/// `sqrt(alpha)`, Q96: above one, a little more input still pays.
fn margin(alpha: U256) -> U256 {
    if alpha < U256::one() << 160 {
        (alpha << 96).integer_sqrt()
    } else {
        alpha.integer_sqrt() << 48
    }
}

/// The local curve's best input from `x`, forward: `(m − 1) / gamma`, kept
/// below an evaluated `hi` (halving towards it when the step would reach it)
/// and at most the cap.
fn forward(x: U256, m: U256, gamma: U256, hi: U256, past: bool) -> Option<U256> {
    let mut d = if gamma.is_zero() { U256::MAX } else { mul_div_checked(m.checked_sub(q96())?, q96(), gamma)? };
    if d.is_zero() {
        d = U256::one();
    }
    let room = hi.checked_sub(x)?;
    if d < room {
        return x.checked_add(d);
    }
    Some(if past { x + room / 2 } else { hi })
}

/// The local curve's best input from `x`, backward, kept above `lo`.
fn backward(x: U256, m: U256, gamma: U256, lo: U256) -> Option<U256> {
    let mut d = if gamma.is_zero() { U256::MAX } else { mul_div_checked(q96().checked_sub(m)?, q96(), gamma)? };
    if d.is_zero() {
        d = U256::one();
    }
    let room = x.checked_sub(lo)?;
    Some(if d < room { x - d } else { lo + room / 2 })
}

/// A step of under 1/4096 of the input.
fn near(a: U256, b: U256) -> bool {
    (if a > b { a - b } else { b - a }) <= b >> 12
}

/// The size `LeanSizerN.size` trades on `legs`, at most `cap`, crossing gas
/// charged at `price`. `None` where the contract reverts, or for an empty leg
/// (the executor's `NoTrade(UNSUPPORTED)`).
pub fn search(legs: &[WalkLeg], cap: U256, price: WalkPrice, max_steps: u32) -> Option<Searched> {
    search_work(legs, cap, price, max_steps).map(|(s, _)| s)
}

/// [`search`], and the [`Work`] it took, which the runtime prices its gas by.
pub fn search_work(legs: &[WalkLeg], cap: U256, price: WalkPrice, max_steps: u32) -> Option<(Searched, Work)> {
    let mut tally = Tally::new(legs.len());
    let searched = searched(legs, cap, price, max_steps, &mut tally)?;
    Some((searched, tally.done()))
}

fn searched(legs: &[WalkLeg], cap: U256, price: WalkPrice, max_steps: u32, tally: &mut Tally) -> Option<Searched> {
    let none = Searched::default();
    // The contract's rate 0 is no rate: crossing gas is already in the start token.
    let rate = price.rate.filter(|r| !r.is_zero());
    // At the spot no leg walks, so no boundary is read.
    let spot = evaluate_in(legs, U256::zero(), max_steps, tally)?;
    if !spot.ok || cap.is_zero() {
        return Some(none);
    }
    let mut m = margin(spot.alpha);
    if m <= q96() {
        return Some(none);
    }
    let mut best = ChainAt::default();
    let mut best_net = I256::zero();
    let (mut truncated, mut ladder_end) = (false, false);
    // The optimum lies in (lo, hi]. `past`: hi was evaluated, and is past the
    // optimum or the step limit; else hi is the cap, not yet evaluated.
    let (mut lo, mut hi, mut past) = (U256::zero(), cap, false);
    let mut x = forward(U256::zero(), m, spot.gamma, hi, past)?;
    for _ in 0..MAX_EVALS {
        let at = evaluate_in(legs, x, max_steps, tally)?;
        let next;
        if !at.ok {
            truncated = true;
            ladder_end |= at.ladder_end;
            (hi, past) = (x, true);
            next = lo + x.checked_sub(lo)? / 2;
        } else {
            let cost = to_start(U256::from(at.cross_gas).checked_mul(price.wei_per_gas)?, rate)?;
            // The contract's int256 casts, which take the bits as they are.
            let net = I256::from_raw(at.out).checked_sub(I256::from_raw(x))?.checked_sub(I256::from_raw(cost))?;
            if net > best_net {
                (best_net, best) = (net, at);
            }
            m = margin(at.alpha);
            if m > q96() {
                lo = x;
                // Still gaining at the cap: the cap holds the size.
                if x == cap {
                    break;
                }
                next = forward(x, m, at.gamma, hi, past)?;
            } else {
                (hi, past) = (x, true);
                next = backward(x, m, at.gamma, lo)?;
            }
        }
        if next == x || next == lo || (past && next >= hi) || near(next, x) {
            break;
        }
        x = next;
    }
    if best_net <= I256::zero() {
        return Some(Searched { truncated, ladder_end, ..none });
    }
    Some(Searched {
        size: best.x,
        mid: best.mid,
        out: best.out,
        cross_gas: best.cross_gas,
        steps: best.steps,
        capped: best.x == cap,
        truncated,
        ladder_end,
    })
}

/// Every hop's output at `size`, in order, as the pools would pay: each pool's
/// own swap, not the search's walk, so the two check each other.
pub fn quote_route(legs: &[WalkLeg], size: U256) -> Option<Vec<U256>> {
    let mut outs = Vec::with_capacity(legs.len());
    let mut amount = size;
    for leg in legs {
        amount = hop_quote(leg, amount)?;
        outs.push(amount);
    }
    Some(outs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cl_math::get_sqrt_ratio_at_tick;
    use crate::cl_state::ClPoolState;
    use crate::cl_swap::TickLadder;
    use crate::walk::{walk, MAX_STEPS, MAX_STEPS_LIMIT};

    const L: u128 = 1_000_000_000_000_000_000_000_000; // 1e24
    const FREE: WalkPrice = WalkPrice { wei_per_gas: U256::zero(), rate: None };

    fn cl(tick: i32, fee_ppm: u32, spacing: i32) -> ClPoolState {
        ClPoolState {
            sqrt_price_x96: get_sqrt_ratio_at_tick(tick).unwrap(),
            liquidity: L,
            tick,
            tick_spacing: spacing,
            fee_ppm,
            balance0: None,
            balance1: None,
        }
    }

    fn ladder(ticks: Vec<(i32, i128)>) -> TickLadder {
        TickLadder::new(ticks, crate::cl_math::MIN_TICK, crate::cl_math::MAX_TICK)
    }

    fn leg<'a>(state: &'a ClPoolState, ladder: &'a TickLadder, zero_for_one: bool) -> WalkLeg<'a> {
        WalkLeg::Cl { state, ladder, zero_for_one, cross_gas: 30_000 }
    }

    /// What `size` nets through the route, as a signed float.
    fn net(legs: &[WalkLeg], size: U256) -> f64 {
        let outs = quote_route(legs, size).expect("a quote");
        outs[outs.len() - 1].as_u128() as f64 - size.as_u128() as f64
    }

    /// Tokens 0 < 1 < 2: 0 → 1 → 2 sells token0 twice, then 2 → 0 sells
    /// token1 of the (0, 2) pool. 100 ticks of gap around the triangle.
    fn triangle() -> [ClPoolState; 3] {
        [cl(3_000, 500, 60), cl(3_000, 500, 60), cl(5_900, 500, 60)]
    }

    #[test]
    fn the_size_is_the_routes_best_and_pays_what_the_pools_pay() {
        let [a, b, c] = triangle();
        let none = ladder(vec![]);
        let legs = [leg(&a, &none, true), leg(&b, &none, true), leg(&c, &none, false)];
        let s = search(&legs, U256::MAX, FREE, MAX_STEPS).unwrap();
        assert!(!s.size.is_zero());
        assert!(!s.capped && !s.truncated && !s.ladder_end);
        assert_eq!(s.steps, 0);
        let outs = quote_route(&legs, s.size).unwrap();
        assert_eq!((s.mid, s.out), (outs[0], outs[2]), "the search's walk is the pools' swap");
        // Within one part in a million of the best net: a nudge either way
        // gains no more than that.
        let at = net(&legs, s.size);
        for nudge in [s.size / 200, s.size / 20_000] {
            assert!(net(&legs, s.size + nudge) <= at * (1.0 + 1e-6));
            assert!(net(&legs, s.size - nudge) <= at * (1.0 + 1e-6));
        }
    }

    #[test]
    fn no_gap_is_no_trade() {
        // 100 ticks of gap against 150 bps of fees.
        let (a, b, c) = (cl(3_000, 5_000, 60), cl(3_000, 5_000, 60), cl(5_900, 5_000, 60));
        let none = ladder(vec![]);
        let legs = [leg(&a, &none, true), leg(&b, &none, true), leg(&c, &none, false)];
        assert_eq!(search(&legs, U256::MAX, FREE, MAX_STEPS), Some(Searched::default()));
    }

    #[test]
    fn the_cap_holds() {
        let [a, b, c] = triangle();
        let none = ladder(vec![]);
        let legs = [leg(&a, &none, true), leg(&b, &none, true), leg(&c, &none, false)];
        let free = search(&legs, U256::MAX, FREE, MAX_STEPS).unwrap();
        let cap = free.size / 3;
        let s = search(&legs, cap, FREE, MAX_STEPS).unwrap();
        assert_eq!(s.size, cap);
        assert!(s.capped);
        assert!(net(&legs, cap) > 0.0);
    }

    #[test]
    fn crossings_are_walked_and_charged() {
        let [a, b, c] = triangle();
        let none = ladder(vec![]);
        // Going down through 2,980 adds liquidity on hop 0: a crossing in reach.
        let more = ladder(vec![(2_980, -(L as i128))]);
        let legs = [leg(&a, &more, true), leg(&b, &none, true), leg(&c, &none, false)];
        let s = search(&legs, U256::MAX, FREE, MAX_STEPS).unwrap();
        assert_eq!((s.steps, s.cross_gas), (1, 30_000), "{s:?}");
        let outs = quote_route(&legs, s.size).unwrap();
        assert_eq!(s.out, outs[2]);
        // At a gas price no crossing's gain covers, every point the search
        // evaluates crosses and nets nothing: no trade, though a size short of
        // the tick would net. The contract compares only what it evaluated.
        let dear = WalkPrice { wei_per_gas: U256::exp10(30), rate: None };
        assert_eq!(search(&legs, U256::MAX, dear, MAX_STEPS), Some(Searched::default()));
        assert!(net(&legs, U256::exp10(18)) > 0.0);
    }

    #[test]
    fn the_step_limit_is_the_whole_trades() {
        let [a, b, c] = triangle();
        let (down, up) = (ladder(vec![(2_990, 0)]), ladder(vec![(5_910, 0)]));
        let none = ladder(vec![]);
        // A boundary 10 ticks into hop 0's move and hop 2's.
        let legs = [leg(&a, &down, true), leg(&b, &none, true), leg(&c, &up, false)];
        let free = search(&legs, U256::MAX, FREE, MAX_STEPS).unwrap();
        assert_eq!(free.steps, 2);
        let s = search(&legs, U256::MAX, FREE, 2).unwrap();
        assert!(s.steps <= 1 && s.truncated, "{s:?}");
        assert!(!evaluate(&legs, free.size, 2).unwrap().ok, "both crossings are past one step");
        let s = search(&legs, U256::MAX, FREE, 1).unwrap();
        assert!(s.steps == 0 && s.truncated, "{s:?}");
        assert!(net(&legs, s.size) > 0.0);
        let most = search(&legs, U256::MAX, FREE, MAX_STEPS_LIMIT).unwrap();
        assert_eq!(most, free);
    }

    #[test]
    fn a_leg_out_of_liquidity_is_refused() {
        let [a, b, c] = triangle();
        let none = ladder(vec![]);
        // Going down through 2,990 takes all of hop 0's liquidity out.
        let end = ladder(vec![(2_990, L as i128)]);
        let legs = [leg(&a, &end, true), leg(&b, &none, true), leg(&c, &none, false)];
        let s = search(&legs, U256::MAX, FREE, MAX_STEPS).unwrap();
        assert!(s.truncated, "{s:?}");
        assert_eq!(s.steps, 0);
        assert!(net(&legs, s.size) > 0.0);
    }

    #[test]
    fn a_ladder_end_is_refused_and_flagged() {
        let [a, b, c] = triangle();
        let none = ladder(vec![]);
        // Known from 2,950: the word's edge below it is not.
        let short = TickLadder::new(vec![], 2_950, 4_000);
        let legs = [leg(&a, &short, true), leg(&b, &none, true), leg(&c, &none, false)];
        let s = search(&legs, U256::MAX, FREE, MAX_STEPS).unwrap();
        assert!(s.ladder_end && s.truncated, "{s:?}");
    }

    #[test]
    fn a_reserves_leg_in_the_middle() {
        let [a, _, c] = triangle();
        let none = ladder(vec![]);
        let root = 1.0001f64.powf(3_000.0);
        let reserves = WalkLeg::Reserves {
            reserve_in: U256::from((L as f64) as u128),
            reserve_out: U256::from((L as f64 * root) as u128),
            fee_ppm: 3_000,
        };
        let legs = [leg(&a, &none, true), reserves, leg(&c, &none, false)];
        let s = search(&legs, U256::MAX, FREE, MAX_STEPS).unwrap();
        assert!(!s.size.is_zero());
        assert_eq!(s.out, quote_route(&legs, s.size).unwrap()[2]);
    }

    #[test]
    fn four_hops_size_too() {
        let none = ladder(vec![]);
        // 0 → 1 → 2 → 3 → 0: three sales of token0, then token1 of (0, 3).
        let pools = [cl(2_000, 500, 60), cl(2_000, 100, 10), cl(2_000, 3_000, 60), cl(5_880, 500, 10)];
        let legs = [leg(&pools[0], &none, true), leg(&pools[1], &none, true), leg(&pools[2], &none, true), leg(&pools[3], &none, false)];
        let s = search(&legs, U256::MAX, FREE, MAX_STEPS).unwrap();
        assert!(!s.size.is_zero(), "{s:?}");
        assert_eq!(s.out, quote_route(&legs, s.size).unwrap()[3]);
    }

    #[test]
    fn on_two_hops_it_nets_what_the_walk_nets() {
        // Not a route the contract searches; a check on the search's aim.
        let (a, b) = (cl(6_100, 500, 60), cl(6_000, 500, 60));
        let none = ladder(vec![]);
        let legs = [leg(&a, &none, true), leg(&b, &none, false)];
        let s = search(&legs, U256::MAX, FREE, MAX_STEPS).unwrap();
        let w = walk(legs, U256::MAX, FREE, MAX_STEPS).unwrap();
        let (got, want) = (net(&legs, s.size), net(&legs, w.size));
        assert!((got - want).abs() / want < 1e-6, "{got} against {want}");
    }

    #[test]
    fn an_empty_leg_is_none_and_zero_steps_reverts() {
        let [a, b, c] = triangle();
        let none = ladder(vec![]);
        let empty = ClPoolState { liquidity: 0, ..b.clone() };
        let legs = [leg(&a, &none, true), leg(&empty, &none, true), leg(&c, &none, false)];
        assert_eq!(search(&legs, U256::MAX, FREE, MAX_STEPS), None);
        let legs = [leg(&a, &none, true), leg(&b, &none, true), leg(&c, &none, false)];
        assert_eq!(search(&legs, U256::MAX, FREE, 0), None);
    }
}
