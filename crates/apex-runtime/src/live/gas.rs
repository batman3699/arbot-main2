//! What settling a route uses in gas, and the most it can (Task 8.5 R12).
//!
//! # Gas follows the ticks a trade crosses
//!
//! Until R12 every route was priced at one figure, 534,100 gas — the R6 fork
//! cycle — and every ticket's limit was built from it. A simulation of the
//! deployed executor on Base used **1,246,209** gas for one cycle that crossed
//! 23 initialized ticks: v3-core writes each tick it crosses, and the trades
//! large enough to be worth making, after the swaps that open a gap, are the
//! ones that cross many. At the old limit every one of them runs out of gas.
//!
//! So a settlement's gas is built from its hops: each hop's own work, which
//! depends on its venue (Uniswap's pool directly, Slipstream and PancakeSwap
//! through their routers), plus each initialized tick it crosses and each
//! bitmap word it steps into ([`MultiTickQuote`]). Two figures come out:
//!
//! - **expected** — the measured mean, which the EV prices (§23.1's p50);
//! - **ceiling** — the most the settlement can use, which its gas limit is
//!   built from (p99, then §21.3's headroom).
//!
//! # The ceiling comes from the EVM's rules, not from the sample
//!
//! What one crossing costs depends on the tick's history. Crossing writes the
//! tick's "outside" accumulators, and a slot written from zero costs 22,100 gas
//! where an already non-zero one costs 5,000. A tick above the price that no
//! swap has crossed since it was initialized has every such slot at zero — a
//! trade climbing through a pool nothing has touched in the block meets exactly
//! those, and measured up to ~55k a crossing on PancakeSwap against a mean of
//! ~35k. A sample can miss the worst case; the rules cannot. So a crossing's
//! ceiling is a seasoned crossing plus 17,100 for every slot it can write from
//! zero: Uniswap's two fee accumulators; PancakeSwap's two and its farm pool's
//! reward accumulator; Slipstream's two and its gauge's reward accumulator.
//!
//! [`MultiTickQuote`]: apex_math::cl_swap::MultiTickQuote

use crate::econ::GasEstimate;
use crate::live::inventory::Venue;
use apex_types::cost::GasUsed;

/// One figure for each venue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PerVenue {
    pub uniswap_v3: u64,
    pub slipstream: u64,
    /// The second Slipstream factory: its pools cross ticks as the first's do,
    /// but read their fee module more, which the lean executor's hop shows
    /// (R29).
    pub slipstream_v3: u64,
    /// The third Slipstream factory (R44): a swap hook computes the fee.
    pub slipstream_hook: u64,
    pub pancake_v3: u64,
    pub aerodrome_v2: u64,
    /// Uniswap v4 (R37), inside PoolManager's unlock.
    pub uniswap_v4: u64,
}

impl PerVenue {
    pub const fn of(&self, venue: Venue) -> u64 {
        match venue {
            Venue::UniswapV3 => self.uniswap_v3,
            Venue::Slipstream => self.slipstream,
            Venue::SlipstreamV3 => self.slipstream_v3,
            Venue::SlipstreamHook => self.slipstream_hook,
            Venue::PancakeV3 => self.pancake_v3,
            Venue::AerodromeV2 => self.aerodrome_v2,
            Venue::UniswapV4 => self.uniswap_v4,
        }
    }
}

/// What one hop of a settlement does that costs gas: from its quote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HopSteps {
    pub venue: Venue,
    /// The direction the hop moves its pool's price: down when selling token0.
    pub zero_for_one: bool,
    /// Initialized ticks crossed, a zero net included.
    pub crossed: u32,
    /// Bitmap words stepped into past the first.
    pub word_steps: u32,
}

/// The gas model: what each part of a settlement costs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettlementGas {
    /// A hop that crosses nothing, by venue — with half the settlement's own
    /// work (the flash loan, the executor's checks) each, because every route
    /// the live frontier holds has two hops.
    pub hop: PerVenue,
    /// Each initialized tick a hop crosses while the price falls: the mean.
    pub crossing_down: PerVenue,
    /// The same while the price rises, which meets more ticks crossed for the
    /// first time, so costs more on average.
    pub crossing_up: PerVenue,
    /// Each bitmap word a hop steps into: the mean. Zero as measured — the fit
    /// could not tell a word step from noise at the one or two a hop takes.
    pub word: u64,
    /// Added to each hop for the ceiling: what the mean leaves out — the first
    /// swap on a pool in its block writes the oracle and accrues its farm, and
    /// hops differ by token.
    pub hop_margin: u64,
    /// The most one crossing can cost, either direction: a seasoned crossing
    /// plus every slot it can write from zero.
    pub crossing_ceiling: PerVenue,
    /// The most one word step can cost: a cold read of the word and a loop of
    /// the swap.
    pub word_ceiling: u64,
}

impl SettlementGas {
    /// What settling hops like these uses: expected, and at most.
    pub fn estimate(&self, hops: &[HopSteps]) -> GasEstimate {
        let (mut expected, mut ceiling) = (0u64, 0u64);
        for h in hops {
            let per_crossing =
                if h.zero_for_one { self.crossing_down.of(h.venue) } else { self.crossing_up.of(h.venue) };
            let (crossed, words) = (u64::from(h.crossed), u64::from(h.word_steps));
            expected = expected
                .saturating_add(self.hop.of(h.venue))
                .saturating_add(per_crossing.saturating_mul(crossed))
                .saturating_add(self.word.saturating_mul(words));
            ceiling = ceiling
                .saturating_add(self.hop.of(h.venue))
                .saturating_add(self.hop_margin)
                .saturating_add(self.crossing_ceiling.of(h.venue).saturating_mul(crossed))
                .saturating_add(self.word_ceiling.saturating_mul(words));
        }
        GasEstimate { expected: GasUsed(expected), ceiling: GasUsed(ceiling.max(expected)) }
    }
}

/// R40.1: what `LeanExecutor3` uses beyond the hops [`LEAN`] prices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizedGas {
    /// A `NoTrade`'s gas, half a pair to each venue: its pools' reads and the
    /// walk, and half of `run`'s own checks.
    pub read: PerVenue,
    /// Each boundary the walk reaches, beyond the pool's own crossing: its
    /// reads, the walk and the quote.
    pub step: u64,
    /// `gasOverhead`: the intrinsic gas and calldata, the lender's own work,
    /// and what follows the floor.
    pub overhead: u64,
}

impl SizedGas {
    /// R44: what a `NoTrade` on a route through these two venues uses: each
    /// venue's half. The third Slipstream factory's is 150,900, more than any
    /// other pair's whole: an arm holds its own route's, not the dearest's.
    pub const fn no_trade(&self, a: Venue, b: Venue) -> u64 {
        self.read.of(a) + self.read.of(b)
    }

    /// P1-2: what a `NoTrade` on a route through `venues` uses: on two, the
    /// pair's ([`Self::no_trade`]); on more, each venue's half, and the
    /// search's evaluation at the spot, where it finds no gap. Each venue's
    /// half carries half of `run`'s checks and of the two-hop walk, so three
    /// hops count them half again: an over-count of a few thousand gas.
    pub fn no_trade_route(&self, venues: &[Venue]) -> u64 {
        if let [a, b] = venues {
            return self.no_trade(*a, *b);
        }
        let reads: u64 = venues.iter().map(|v| self.read.of(*v)).sum();
        reads.saturating_add(SEARCH4.spot(u32::try_from(venues.len()).unwrap_or(u32::MAX)))
    }

    /// P1-2: [`Self::no_trade_route`] on `hops` venues none of which is known:
    /// the dearest venue's half on each.
    pub fn no_trade_route_ceiling(&self, hops: usize) -> u64 {
        if hops == 2 {
            return self.no_trade_ceiling();
        }
        let n = u64::try_from(hops).unwrap_or(u64::MAX);
        (self.no_trade_ceiling() / 2).saturating_mul(n).saturating_add(SEARCH4.spot(u32::try_from(hops).unwrap_or(u32::MAX)))
    }

    /// R43: the most a `NoTrade` uses on any pair of venues: twice the
    /// dearest venue's half.
    pub const fn no_trade_ceiling(&self) -> u64 {
        let r = &self.read;
        let mut most = r.uniswap_v3;
        let rest = [r.slipstream, r.slipstream_v3, r.slipstream_hook, r.pancake_v3, r.aerodrome_v2, r.uniswap_v4];
        let mut i = 0;
        while i < rest.len() {
            if rest[i] > most {
                most = rest[i];
            }
            i += 1;
        }
        most * 2
    }
}

/// R40.1, `test/fork/LeanExecutor3Fork.t.sol` at block 53,155,787, each call
/// its own transaction. `read` solves the six venue pairs' `NoTrade` gas (82k
/// to 113k) for each venue's half; the second Slipstream factory reads its fee
/// module more, as its hop does, and v4's is estimated from its trade (350k at
/// one step). `step` is the trades' gas per boundary (about 55k at seven on
/// PancakeSwap's spacing-1 pool) less the pool's own crossing. `overhead` left
/// 13.7k to spare on every priced trade under Morpho. An arm's gas limit is
/// its route's own (R57, [`crate::armed::plan::SizedTerms::gas_limit`]); the
/// fixed 1,000,000 before it covered eight steps on that pool (683k; 730k with
/// sixteen allowed) with a quarter for refunds, and not a Slipstream pair's.
pub const SIZED: SizedGas = SizedGas {
    read: PerVenue {
        uniswap_v3: 39_800,
        slipstream: 62_000,
        slipstream_v3: 70_000,
        // R44, `test/fork/LeanExecutor3HookFork.t.sol` at block 58,230,400: a
        // `NoTrade` with Uniswap's pool is 190,670 either way round, less
        // Uniswap's half. Its `fee()` runs the hook: the TWAP, the pool's
        // configuration, the discount registry and the tax module.
        slipstream_hook: 150_900,
        pancake_v3: 41_900,
        aerodrome_v2: 50_500,
        uniswap_v4: 45_000,
    },
    step: 15_000,
    overhead: 110_000,
};

/// P0-1, P0-2: **`LeanExecutor4`'s model**, from
/// `test/fork/LeanExecutor4Fork.t.sol` at block 58,230,400 with `LeanSizer4`:
/// receipt gas, each call its own transaction, the refund already off. No
/// lender, so no lender's extra gas.
///
/// `read` is each venue's half of a `NoTrade` (no gap) on its route: Uniswap
/// with PancakeSwap 85,695 and 85,777, split as [`SIZED`] splits them (2,100
/// apart); with Aerodrome v2 81,486, its fee in the plan (P0-1c); with the
/// hooked Slipstream pool 92,410, its fee in the plan (P0-1d; 196,028 when
/// `fee()` is read, which a plan from [`crate::armed::plan`] never asks for).
/// The venues not measured through this executor load as `LeanExecutor3`
/// loads them: [`SIZED`]'s, plus the 2,100 Uniswap's half grew by.
///
/// `overhead` is the plan's `gasOverhead`, what the executor's own floor
/// cannot see: the intrinsic 21,000, about 2,800 of calldata for two hops and
/// the `Traded` event after the last `gasleft()`, with room. `step` is each
/// boundary past the first, beyond the pool's own crossing: 351k over seven
/// on PancakeSwap's spacing-1 pool falling (50.1k each, 32.1k its crossing),
/// 285k over five rising (56.9k each, 36.3k its crossing). The sizer's reads
/// warm the slots the swap then crosses, so this is net of that.
///
/// [`LEAN4`]'s hops close each pair's trade, each pool's swap as the block's
/// first on it (the dearer way: the trigger pool has swapped already).
/// Uniswap's 92,000 anchors them; each other venue's is its trade with
/// Uniswap less Uniswap's hop, the two reads and the overhead: PancakeSwap's
/// 311,936 the dearer of its two orders (259,480 the other), Aerodrome's
/// 326,189 (283,719), Slipstream's 373,049, the hooked pool's 501,958 first
/// in its block. v4's is from `LeanExecutor4NativeForkTest` at block
/// 63,570,000 (300,977 with Uniswap, less [`NATIVE_WRAP`]); the second
/// Slipstream factory's is the first's plus [`LEAN`]'s difference.
///
/// Held to those trades, the model is exact on the dearer order of each pair
/// and up to 20% over on the cheaper (Uniswap selling first into PancakeSwap
/// costs 52k more than the reverse); on the six- and eight-boundary trades it
/// is 0.3% and 12% over. [`SIZED`] with [`LEAN`] priced the same in-range
/// trades 40-70% over. Its check against our own receipts is P0-5's.
pub const SIZED4: SizedGas = SizedGas {
    read: PerVenue {
        uniswap_v3: 41_900,
        slipstream: 64_100,
        slipstream_v3: 72_100,
        slipstream_hook: 50_600,
        pancake_v3: 44_000,
        aerodrome_v2: 39_600,
        uniswap_v4: 47_100,
    },
    step: 21_000,
    overhead: 32_000,
};

/// P0-1, P0-2: `LeanExecutor4`'s swaps, as [`SIZED4`] fits them. Crossings
/// are the pools' own, [`MEASURED`]'s.
pub const LEAN4: SettlementGas = SettlementGas {
    hop: PerVenue {
        uniswap_v3: 92_000,
        slipstream: 143_000,
        slipstream_v3: 166_500,
        slipstream_hook: 285_500,
        pancake_v3: 102_000,
        aerodrome_v2: 120_700,
        uniswap_v4: 83_000,
    },
    ..MEASURED
};

/// P0-7: what a hooked hop saves when its pool has already swapped this
/// block, `hookSaving` in plan 4: R44's fork, 365,911 for the hooked pool's
/// first swap of a block less 228,218 for its second. `LeanExecutor4Fork`
/// measured 132,650 on a whole trade, within the 5% it is held to. The model
/// prices a hooked trigger's hop with it
/// ([`crate::armed::lines::Plan4::cached`]).
pub const HOOK_SAVING4: u32 = 137_693;

/// P1-2: what `LeanSizerN`'s search costs, by the work
/// [`apex_math::walk::search::Work`] counts. Two hops keep [`SIZED4`]'s
/// `step`; on three or four the search's evaluations are the walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchGas {
    /// Each evaluation's own: its call, the curve's margin and the next input.
    pub eval: u64,
    /// Each leg an evaluation walks: the walk's frame, the leg's constant
    /// product and the composed curve.
    pub leg: u64,
    /// Each swap step a walk computes.
    pub swap_step: u64,
    /// Each boundary a leg finds, once a search: its bitmap word.
    pub bound: u64,
    /// Each initialized boundary a leg crosses, once a search: its liquidity
    /// net.
    pub net: u64,
}

impl SearchGas {
    /// The gas of `work`.
    pub fn of(&self, work: &apex_math::walk::search::Work) -> u64 {
        self.eval
            .saturating_mul(u64::from(work.evals))
            .saturating_add(self.leg.saturating_mul(u64::from(work.legs)))
            .saturating_add(self.swap_step.saturating_mul(u64::from(work.swap_steps)))
            .saturating_add(self.bound.saturating_mul(u64::from(work.bounds)))
            .saturating_add(self.net.saturating_mul(u64::from(work.nets)))
    }

    /// The search's first evaluation, at the spot, on `legs` hops: no leg
    /// walks, so nothing is read; all a search costs that finds no gap.
    pub fn spot(&self, legs: u32) -> u64 {
        self.of(&apex_math::walk::search::Work { evals: 1, legs, ..Default::default() })
    }

    /// The most a search on `legs` hops held to `max_steps` can do: every
    /// evaluation (the spot's and [`MAX_EVALS`](apex_math::walk::search::MAX_EVALS)
    /// more) walking every leg, each crossing the whole budget and computing
    /// one step more on each leg; and each leg finding, over the search, as
    /// many boundaries as one evaluation may cross, and the one it stops at.
    pub fn ceiling(&self, legs: u32, max_steps: u32) -> u64 {
        let evals = apex_math::walk::search::MAX_EVALS + 1;
        let crossings = max_steps.saturating_sub(1);
        self.of(&apex_math::walk::search::Work {
            evals,
            legs: evals.saturating_mul(legs),
            swap_steps: evals.saturating_mul(legs.saturating_add(crossings)),
            bounds: legs.saturating_mul(crossings.saturating_add(1)),
            nets: legs.saturating_mul(crossings),
        })
    }
}

/// P1-2: `LeanSizerN`'s search on the chain. The compute terms are
/// `test/lean/LeanSizerN.t.sol`'s, which holds the contract under them, with
/// the mocks' reads at 4,500 a boundary and 3,100 a net, on every case of
/// `sizer_n_cases.json` (71 routes of three and four hops, 8k to 377k gas
/// each). The terms are the least slack that holds every case as forge
/// 1.10-1.11 with solc 0.8.24 measures it: the first fit (leg 3,600, swap
/// step 1,800) was under 48 of the 71 cases by up to 10%. The mocks' reads are cheaper than the pools': a Uniswap or
/// PancakeSwap `ticks()` returns four slots, Slipstream's more. So a boundary
/// and its net are priced together at [`SIZED4`]'s `step`, the dearest a
/// boundary has been measured at through this executor's reads, walk and
/// quote together, of which a bitmap word is the lesser part.
pub const SEARCH4: SearchGas = SearchGas { eval: 1_000, leg: 3_900, swap_step: 2_400, bound: 6_000, net: 15_000 };

/// P1-2: the most gas limit a route of three or four hops may carry: the
/// dearest pair's under `LeanExecutor4`, two hooked Slipstream pools walking
/// the executor's 16 steps (`armed::plan::SizedTerms::gas_limit`; a test
/// holds it to every pair of venues). A sender is held to its arm's limit
/// times its fee (ARMED.md §6b), so a longer route never asks more of one
/// than a pair the lane already arms. Its limit is the search's ceiling
/// ([`SearchGas::ceiling`]), which grows by about 135k a step on three hops
/// (169k with the limit's quarter): a route walks the most steps, up to its
/// tier's own, whose limit stays within this (`armed::sized::steps_for`).
/// Of the 343 triangles of the lane's seven venues, two hooked pools with a
/// third Slipstream one get 3 steps, most 5 or 6, three Aerodrome v2 pools 8;
/// four hooked pools would get none, and are not armed.
pub const N_HOP_LIMIT: u64 = {
    let pair = 2 * (SIZED4.read.slipstream_hook + LEAN4.hop.slipstream_hook)
        + SIZED4.overhead
        + 16 * (MEASURED.crossing_up.slipstream_hook + SIZED4.step);
    (pair * 5).div_ceil(4)
};

/// A slot written from zero, 22,100 cold, over one already non-zero, 5,000.
pub const ZERO_SLOT_PREMIUM: u64 = 17_100;

/// R51: a v4 swap with a protocol fee on adds the protocol's share to
/// PoolManager's `protocolFeesAccrued[input currency]`, one cold slot. On
/// 2026-11-20 WETH's and USDC's held fees already (5,000); another token's may
/// be written from zero, and an arm cannot know which, so it counts the dearer.
pub const PROTOCOL_FEE_WRITE: u64 = 5_000 + ZERO_SLOT_PREMIUM;

/// R60: what a native-ETH v4 leg adds to `LEAN.hop.uniswap_v4`'s ERC-20
/// settle and take, from `test/fork/LeanExecutor3NativeFork.t.sol` at block
/// 63,570,000 (route #36, ETH/cbBTC). Selling ETH: WETH's `withdraw` 9,193
/// (the executor's `receive` 129) and `settle{value}` 1,273, at most an ERC-20
/// leg's sync, transfer and settle. Buying it: `take` 8,314 and `deposit`
/// 21,802, 827 over WETH's own `take` of 29,289. Rounded up for the cold
/// cases a fork run's warm slots hide.
pub const NATIVE_WRAP: u64 = 5_000;

/// **Measured on Base, 2026-10-04** (blocks 52,155,662 and 52,155,833): the
/// deployed executor's `startV2`, simulated by `eth_simulateV1` over every
/// cycle of the live universe after a whale moved one of its pools — all three
/// venues, both directions, 0 to 36 crossings a hop — 1,560 trades, every one
/// returning the book's predicted gross to the wei
/// (`tests/fixtures/settlement_gas.json`; PLAN.md R12). The means are a least
/// squares fit: actual over expected ran 0.86 to 1.32, median 1.00. No trade
/// used more than 94% of its ceiling; the fixed limit before R12, 777,650,
/// would have run 443 of them out of gas.
///
/// A seasoned crossing is the falling-price mean: the ticks below a pool's
/// price have all been crossed or written before, and the rising-price mean is
/// higher by the share it meets that have not.
pub const MEASURED: SettlementGas = SettlementGas {
    hop: PerVenue {
        uniswap_v3: 225_700,
        slipstream: 303_000,
        // The second factory's pools and router are the first's code, so they
        // cost the same through this executor (R22's router simulation).
        slipstream_v3: 303_000,
        // R44: never through the Phase 5 executor; LEAN's stands in.
        slipstream_hook: 326_700,
        pancake_v3: 236_000,
        // R24: PancakeSwap's measured hop (both through GENERIC adapters) plus
        // what Aerodrome's router swap used over PancakeSwap's SmartRouter's,
        // 205,780 − 175,239 gas: `eth_simulateV1` of 0.01 WETH → USDC from an
        // override-funded account, 2026-10-09. Verification check 4 re-measures
        // it through the executor.
        aerodrome_v2: 266_500,
        // R37: v4 runs only through LeanExecutor2, so it has no Phase 5
        // figure; LEAN's stands in.
        uniswap_v4: 175_200,
    },
    // Aerodrome v2 crosses no ticks.
    crossing_down: PerVenue {
        uniswap_v3: 21_300,
        slipstream: 43_400,
        slipstream_v3: 43_400,
        // R44: the pool's crossing is Slipstream's (net, staked net, reward
        // growth); not yet measured on its own.
        slipstream_hook: 43_400,
        pancake_v3: 32_100,
        aerodrome_v2: 0,
        // R37: v4's swap loop is v3's; its crossings are taken as v3's.
        uniswap_v4: 21_300,
    },
    crossing_up: PerVenue {
        uniswap_v3: 27_200,
        slipstream: 48_300,
        slipstream_v3: 48_300,
        slipstream_hook: 48_300,
        pancake_v3: 36_300,
        aerodrome_v2: 0,
        uniswap_v4: 27_200,
    },
    word: 0,
    // Twice the most any recorded trade needed (11,800).
    hop_margin: 30_000,
    crossing_ceiling: PerVenue {
        uniswap_v3: 21_300 + 2 * ZERO_SLOT_PREMIUM,
        slipstream: 43_400 + 3 * ZERO_SLOT_PREMIUM,
        slipstream_v3: 43_400 + 3 * ZERO_SLOT_PREMIUM,
        slipstream_hook: 43_400 + 3 * ZERO_SLOT_PREMIUM,
        pancake_v3: 32_100 + 3 * ZERO_SLOT_PREMIUM,
        // It crosses no ticks.
        aerodrome_v2: 0,
        uniswap_v4: 21_300 + 2 * ZERO_SLOT_PREMIUM,
    },
    // A cold read of the next word (2,100) and a loop of the swap.
    word_ceiling: 10_000,
};

/// **The lean executor's model (R29)**, which the runtime prices with.
///
/// Each hop measured on a fork of Base at block 52,671,989
/// (`test/fork/LeanExecutorFork.t.sol`, `testHopGasByVenue`): 0.1 WETH through
/// each venue's pool inside one call, with the middle token's balance already
/// non-zero, plus half the lean executor's fixed cost — the transaction, Morpho
/// Blue's loan, the settlement: 56,663 gas, which is ticket 664's dusted trade
/// (348,462) less its two hops measured the same way. Rounded up to the next
/// 100. A tick crossed is the pool's own work, so every crossing figure is
/// [`MEASURED`]'s.
///
/// Its check against real trades is still to come: [`MEASURED`] is held to
/// 1,560 recorded settlements of the Phase 5 executor, and nothing has settled
/// through this one yet.
pub const LEAN: SettlementGas = SettlementGas {
    hop: PerVenue {
        uniswap_v3: 116_000,
        slipstream: 232_500,
        slipstream_v3: 256_000,
        // R44, `testSwapGasFirstAndSecondInTheBlock` at block 58,230,400: one
        // swap as its own transaction is 155,310 on Uniswap's pool and 365,911
        // on the hooked pool when it is the pool's first of the block (the
        // hook reads the TWAP, stores the block's fee and writes its tape);
        // its second is 228,218. Uniswap's figure plus the first swap's
        // excess: an arm cannot know it will not be first.
        slipstream_hook: 326_700,
        pancake_v3: 126_300,
        aerodrome_v2: 168_400,
        // R37, `test/fork/LeanExecutor2Fork.t.sol` at block 53,155,787, AXIS's
        // hooked pool then v3 under PoolManager's loan (403,479 gas): the v4
        // hop (swap 141,429 with the hook's 3,469, settle 11,012, take 39,014)
        // plus half the trade's fixed cost (76,119), less the two ticks it
        // crossed (`tests/live_v4_quote.rs`), rounded up to the next 100.
        uniswap_v4: 175_200,
    },
    ..MEASURED
};
