//! P1-2: `contracts/lean/LeanSizerN.sol` is held to `apex_math::walk::search`
//! through `apex-exec/tests/fixtures/sizer_n_cases.json`: three- and four-hop
//! routes over every pool kind the executor reads, each with the size, the
//! outputs, the boundaries and the flags the search gives, and every hop's
//! output as the pools pay it. Rust writes the file
//! (`cargo test -p apex-math --test sizer_n_cases -- --ignored`), and this
//! test and `test/lean/LeanSizerN.t.sol` both check every case in it.

use apex_math::cl_math::{get_sqrt_ratio_at_tick, MAX_TICK, MIN_TICK};
use apex_math::cl_state::ClPoolState;
use apex_math::cl_swap::TickLadder;
use apex_math::walk::search::{evaluate, quote_route, search, search_work, Searched};
use apex_math::walk::{to_start, WalkLeg, WalkPrice, MAX_STEPS, MAX_STEPS_LIMIT};
use ethers_core::types::U256;
use serde_json::{json, Value};
use std::path::PathBuf;

fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../apex-exec/tests/fixtures/sizer_n_cases.json")
}

/// The executor's hop kinds: 0 Uniswap v3, 1 PancakeSwap, 2 Aerodrome v2,
/// 3 Uniswap v4, 4 Slipstream.
#[derive(Clone)]
enum Pool {
    Cl { kind: u8, tick: i32, liquidity: u128, fee: u32, spacing: i32, cross_gas: u64, ticks: Vec<(i32, i128)>, hooks: &'static str },
    /// Reserves in the hop's direction: what it is sold, what it pays.
    Reserves { reserve_in: u128, reserve_out: u128, fee: u32 },
}

#[derive(Clone)]
struct Case {
    name: String,
    /// The tokens the route visits, by the rank of their addresses (0 the
    /// lowest): hop i sells `path[i]` for `path[i + 1]`, the last back to
    /// `path[0]`. A hop sells its pool's token0 when it goes up the ranks.
    path: Vec<u8>,
    pools: Vec<Pool>,
    cap: U256,
    wei_per_gas: u64,
    rate: Option<u64>,
    max_steps: u32,
}

impl Case {
    fn zero_for_one(&self, hop: usize) -> bool {
        self.path[hop] < self.path[(hop + 1) % self.path.len()]
    }
}

const L: u128 = 1_000_000_000_000_000_000_000_000;
const NO_HOOK: &str = "0x0000000000000000000000000000000000000000";
/// beforeSwap and afterSwap, neither returning a delta.
const HOOK: &str = "0x00000000000000000000000000000000000010c0";

fn cl(kind: u8, tick: i32, fee: u32, spacing: i32, ticks: Vec<(i32, i128)>) -> Pool {
    Pool::Cl { kind, tick, liquidity: L, fee, spacing, cross_gas: 30_000, ticks, hooks: NO_HOOK }
}

fn case(name: &str, path: &[u8], pools: Vec<Pool>) -> Case {
    assert_eq!(path.len(), pools.len());
    Case { name: name.into(), path: path.to_vec(), pools, cap: U256::MAX, wei_per_gas: 0, rate: None, max_steps: MAX_STEPS }
}

fn state(tick: i32, liquidity: u128, fee: u32, spacing: i32) -> ClPoolState {
    ClPoolState {
        sqrt_price_x96: get_sqrt_ratio_at_tick(tick).unwrap(),
        liquidity,
        tick,
        tick_spacing: spacing,
        fee_ppm: fee,
        balance0: None,
        balance1: None,
    }
}

/// Each case's gap is what its hops' prices multiply to, in ticks: a hop
/// selling token0 adds its tick, one selling token1 takes it away. A gap of
/// 100 ticks moves each of three pools about 30 ticks at the best size, so
/// the boundaries meant to be met sit within that.
fn matrix() -> Vec<Case> {
    let half = (L / 2) as i128;
    let whole = L as i128;
    let flat = |t: [i32; 3]| vec![cl(0, t[0], 500, 60, vec![]), cl(0, t[1], 500, 60, vec![]), cl(0, t[2], 500, 60, vec![])];
    let one_tick = |net: i128| {
        vec![cl(0, 3_000, 500, 10, vec![(2_990, net)]), cl(0, 3_000, 500, 60, vec![]), cl(0, 5_900, 500, 60, vec![])]
    };
    let words = || vec![cl(0, -240, 100, 1, vec![]), cl(0, -500, 100, 1, vec![]), cl(0, -940, 100, 1, vec![])];
    let mut out = vec![
        case("flat_triangle", &[0, 1, 2], flat([3_000, 3_000, 5_900])),
        case("flat_triangle_the_other_way", &[0, 2, 1], flat([6_000, 3_000, 2_900])),
        case("start_in_the_middle", &[1, 2, 0], flat([3_000, 5_900, 3_000])),
        case("start_highest", &[2, 0, 1], flat([5_900, 3_000, 3_000])),
        case(
            "crossings_on_every_leg",
            &[0, 1, 2],
            vec![
                cl(0, 3_000, 500, 10, vec![(2_990, -half), (2_980, -half)]),
                cl(0, 3_000, 500, 10, vec![(2_990, half)]),
                cl(0, 5_900, 500, 10, vec![(5_910, half), (5_920, -half)]),
            ],
        ),
        case(
            "liquidity_runs_out_mid_route",
            &[0, 1, 2],
            vec![cl(0, 3_000, 500, 60, vec![]), cl(0, 3_000, 500, 10, vec![(2_990, whole)]), cl(0, 5_900, 500, 60, vec![])],
        ),
        case(
            "tick_exactly_at_boundary",
            &[0, 1, 2],
            vec![cl(0, 3_000, 500, 60, vec![(3_000, -half)]), cl(0, 3_000, 500, 60, vec![]), cl(0, 5_900, 500, 60, vec![])],
        ),
        case(
            "zero_net_ticks",
            &[0, 1, 2],
            vec![cl(0, 3_000, 500, 10, vec![(2_990, 0)]), cl(0, 3_000, 500, 10, vec![(2_990, 0)]), cl(0, 5_900, 500, 10, vec![(5_910, 0)])],
        ),
        // Falling from 10 and 20 the first two meet the word's edge at 0.
        case("word_edges", &[0, 1, 2], vec![cl(0, 10, 100, 1, vec![]), cl(0, 20, 100, 1, vec![]), cl(0, -70, 100, 1, vec![])]),
        // 200 ticks of gap: the first two cross the edges at -256 and -512.
        case("several_words_negative_ticks", &[0, 1, 2], words()),
        case(
            "pancake_aerodrome_slipstream",
            &[0, 1, 2],
            vec![
                cl(1, 3_000, 100, 1, vec![(2_985, -half)]),
                Pool::Reserves { reserve_in: L / 1_000, reserve_out: L / 1_000 * 135 / 100, fee: 3_000 },
                cl(4, 5_900, 400, 1, vec![(5_915, half)]),
            ],
        ),
        case(
            "aerodrome_first_and_last",
            &[0, 1, 2],
            vec![
                Pool::Reserves { reserve_in: L / 100, reserve_out: L / 100 * 135 / 100, fee: 3_000 },
                cl(0, 3_000, 500, 10, vec![(2_990, -half)]),
                Pool::Reserves { reserve_in: L * 18 / 10, reserve_out: L, fee: 500 },
            ],
        ),
        case(
            "v4_without_and_with_a_hook",
            &[0, 1, 2],
            vec![
                cl(3, 3_000, 3_000, 10, vec![(2_980, -half)]),
                Pool::Cl { kind: 3, tick: 3_000, liquidity: L, fee: 500, spacing: 10, cross_gas: 25_000, ticks: vec![(2_980, half)], hooks: HOOK },
                cl(0, 5_800, 500, 60, vec![]),
            ],
        ),
        case(
            "four_hops_every_kind",
            &[0, 1, 2, 3],
            vec![
                cl(3, 2_000, 3_000, 10, vec![(1_980, -half)]),
                cl(1, 2_000, 100, 1, vec![]),
                cl(4, 2_000, 400, 1, vec![(1_990, half)]),
                Pool::Reserves { reserve_in: L / 1_000, reserve_out: (L / 1_000) * 1_000 / 1_790, fee: 3_000 },
            ],
        ),
        case(
            "four_hops_zigzag",
            &[0, 2, 1, 3],
            // Up 6,000, down 3,000 (selling token1 of (1, 2)), up 4,000, down 6,900.
            vec![cl(0, 6_000, 500, 60, vec![]), cl(0, 3_000, 500, 10, vec![(3_010, half)]), cl(0, 4_000, 100, 1, vec![]), cl(0, 6_900, 500, 60, vec![])],
        ),
    ];
    let mut no_gap = case("fees_close_the_gap", &[0, 1, 2], vec![cl(0, 3_000, 5_000, 60, vec![]), cl(0, 3_000, 5_000, 60, vec![]), cl(0, 5_900, 5_000, 60, vec![])]);
    no_gap.wei_per_gas = 1_000_000_000;
    out.push(no_gap);
    for (name, steps) in [("max_steps_one", 1), ("max_steps_two", 2), ("max_steps_limit", MAX_STEPS_LIMIT)] {
        let mut c = case(name, &[0, 1, 2], words());
        c.max_steps = steps;
        out.push(c);
    }
    let mut capped = case("cap_clamp", &[0, 1, 2], flat([3_000, 3_000, 5_900]));
    capped.cap = U256::exp10(20) * 5;
    out.push(capped);
    let mut usdc = case(
        "usdc_six_decimals",
        &[0, 1, 2],
        vec![
            Pool::Cl { kind: 0, tick: 3_000, liquidity: 2_000_000_000_000, fee: 500, spacing: 10, cross_gas: 30_000, ticks: vec![(2_990, -1_000_000_000_000)], hooks: NO_HOOK },
            Pool::Cl { kind: 0, tick: 3_000, liquidity: 3_000_000_000_000, fee: 500, spacing: 10, cross_gas: 30_000, ticks: vec![], hooks: NO_HOOK },
            Pool::Cl { kind: 0, tick: 5_900, liquidity: 2_500_000_000_000, fee: 100, spacing: 1, cross_gas: 30_000, ticks: vec![], hooks: NO_HOOK },
        ],
    );
    usdc.wei_per_gas = 10_000_000;
    usdc.rate = Some(3_150_000_000);
    out.push(usdc);
    for (name, wei, rate) in [
        ("rate_charges_crossings", 1_000_000_000, Some(3_150_000_000)),
        ("crossing_too_dear", 1_000_000_000_000_000_000, None),
    ] {
        let mut c = case(name, &[0, 1, 2], one_tick(-whole));
        (c.wei_per_gas, c.rate) = (wei, rate);
        out.push(c);
    }
    out
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % (hi - lo + 1) as u64) as i64
    }
    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.range(0, of.len() as i64 - 1) as usize]
    }
}

/// Seeded routes of three and four hops: random orders of the tokens, kinds,
/// fees, spacings, liquidity, ticks in each hop's way, gaps from a loss to
/// four percent, gas prices, rates, caps and step limits.
fn random(n: usize) -> Vec<Case> {
    let mut rng = Rng(0x5EA2_C4F0_B1E5);
    let mut out = Vec::new();
    while out.len() < n {
        let hops = if rng.next().is_multiple_of(3) { 4 } else { 3 };
        let mut path: Vec<u8> = (0..hops as u8).collect();
        for i in (1..hops).rev() {
            path.swap(i, rng.range(0, i as i64) as usize);
        }
        // What each hop adds to the gap, in ticks; the last makes it whole.
        let gap = rng.range(-40, 400);
        let mut adds: Vec<i64> = (0..hops - 1).map(|_| rng.range(-8_000, 8_000)).collect();
        adds.push(gap - adds.iter().sum::<i64>());
        let mut pools = Vec::new();
        for (i, add) in adds.iter().enumerate() {
            let down = path[i] < path[(i + 1) % hops];
            if rng.next().is_multiple_of(5) {
                let reserve_in = 10u128.pow(rng.range(21, 24) as u32) * rng.range(1, 9) as u128;
                let reserve_out = (reserve_in as f64 * 1.0001f64.powf(*add as f64)) as u128;
                pools.push(Pool::Reserves { reserve_in, reserve_out, fee: rng.pick(&[100, 500, 3_000]) });
                continue;
            }
            let spacing = rng.pick(&[1, 10, 60, 200]);
            // Selling token0 adds the tick; selling token1 takes it away.
            let tick = if down { *add } else { -*add } as i32;
            let liquidity = 10u128.pow(rng.range(21, 25) as u32) * rng.range(1, 9) as u128;
            let mut ticks = Vec::new();
            let (mut at, mut l) = (tick.div_euclid(spacing) * spacing, liquidity as f64);
            if !down {
                at += spacing;
            } else if rng.next().is_multiple_of(4) {
                // One initialized at the tick itself, which a sale meets at once.
                at += spacing;
            }
            for _ in 0..rng.range(0, 4) {
                at = if down { at - rng.range(1, 6) as i32 * spacing } else { at + rng.range(0, 5) as i32 * spacing };
                if ticks.last().is_some_and(|(t, _)| *t == at) {
                    at = if down { at - spacing } else { at + spacing };
                }
                let after = l * rng.pick(&[0.4, 0.7, 1.5, 2.5]);
                ticks.push((at, (if down { l - after } else { after - l }) as i128));
                l = after;
            }
            let kind = rng.pick(&[0u8, 1, 3, 4]);
            let hooks = if kind == 3 && rng.next().is_multiple_of(2) { HOOK } else { NO_HOOK };
            let fee = rng.pick(&[100, 500, 3_000, 10_000]);
            pools.push(Pool::Cl { kind, tick, liquidity, fee, spacing, cross_gas: rng.pick(&[25_000, 30_000, 45_000]), ticks, hooks });
        }
        let mut c = case(&format!("random_{}", out.len()), &path, pools);
        c.wei_per_gas = rng.pick(&[0, 10_000_000, 1_000_000_000]);
        c.rate = rng.pick(&[None, None, Some(3_150_000_000)]);
        c.max_steps = rng.pick(&[1, 2, 3, 4, 8, 8, 16]);
        if rng.next().is_multiple_of(4) {
            c.cap = U256::exp10(rng.range(18, 23) as usize) * rng.range(1, 9);
        }
        out.push(c);
    }
    out
}

fn all() -> Vec<Case> {
    matrix().into_iter().chain(random(48)).collect()
}

/// The pools' states and ladders, which the legs borrow.
fn books(c: &Case) -> Vec<Option<(ClPoolState, TickLadder)>> {
    c.pools
        .iter()
        .map(|p| match p {
            Pool::Cl { tick, liquidity, fee, spacing, ticks, .. } => {
                Some((state(*tick, *liquidity, *fee, *spacing), TickLadder::new(ticks.clone(), MIN_TICK, MAX_TICK)))
            }
            Pool::Reserves { .. } => None,
        })
        .collect()
}

fn legs<'a>(c: &Case, books: &'a [Option<(ClPoolState, TickLadder)>]) -> Vec<WalkLeg<'a>> {
    c.pools
        .iter()
        .zip(books)
        .enumerate()
        .map(|(i, (p, b))| match (p, b) {
            (Pool::Cl { cross_gas, .. }, Some((state, ladder))) => {
                WalkLeg::Cl { state, ladder, zero_for_one: c.zero_for_one(i), cross_gas: *cross_gas }
            }
            (Pool::Reserves { reserve_in, reserve_out, fee }, _) => {
                WalkLeg::Reserves { reserve_in: U256::from(*reserve_in), reserve_out: U256::from(*reserve_out), fee_ppm: *fee }
            }
            _ => unreachable!(),
        })
        .collect()
}

fn price(c: &Case) -> WalkPrice {
    WalkPrice { wei_per_gas: U256::from(c.wei_per_gas), rate: c.rate.map(U256::from) }
}

fn sized(c: &Case) -> Searched {
    let books = books(c);
    search(&legs(c, &books), c.cap, price(c), c.max_steps).unwrap_or_else(|| panic!("{}: the search reverted", c.name))
}

fn expected(c: &Case) -> Value {
    let books = books(c);
    let legs = legs(c, &books);
    let (s, work) = search_work(&legs, c.cap, price(c), c.max_steps).unwrap_or_else(|| panic!("{}: the search reverted", c.name));
    let outs: Vec<String> = if s.size.is_zero() {
        Vec::new()
    } else {
        let q = quote_route(&legs, s.size).unwrap_or_else(|| panic!("{}: the pools refuse the size", c.name));
        assert_eq!((q[0], q[q.len() - 1]), (s.mid, s.out), "{}: the search's walk is not the pools' swap", c.name);
        q.iter().map(U256::to_string).collect()
    };
    json!({
        "size": s.size.to_string(), "mid": s.mid.to_string(), "out": s.out.to_string(), "steps": s.steps,
        "flags": u8::from(s.capped) | (u8::from(s.truncated) << 1), "cross_gas": s.cross_gas, "outs": outs,
        "work": { "evals": work.evals, "legs": work.legs, "swap_steps": work.swap_steps, "bounds": work.bounds, "nets": work.nets },
    })
}

fn to_json(c: &Case) -> Value {
    let pools: Vec<Value> = c
        .pools
        .iter()
        .map(|p| match p {
            Pool::Cl { kind, tick, liquidity, fee, spacing, cross_gas, ticks, hooks } => json!({
                "kind": kind, "tick": tick, "liquidity": liquidity.to_string(), "fee": fee, "spacing": spacing,
                "cross_gas": cross_gas, "hooks": hooks,
                "ticks": ticks.iter().map(|t| t.0).collect::<Vec<_>>(),
                "nets": ticks.iter().map(|t| t.1.to_string()).collect::<Vec<_>>(),
            }),
            Pool::Reserves { reserve_in, reserve_out, fee } => json!({
                "kind": 2, "reserve_in": reserve_in.to_string(), "reserve_out": reserve_out.to_string(), "fee": fee,
            }),
        })
        .collect();
    json!({
        "path": c.path, "pools": pools, "cap": c.cap.to_string(), "wei_per_gas": c.wei_per_gas.to_string(),
        "rate": c.rate.unwrap_or(0).to_string(), "max_steps": c.max_steps, "expected": expected(c),
    })
}

fn cases() -> Value {
    let all = all();
    let names: Vec<String> = all.iter().map(|c| c.name.clone()).collect();
    let mut by_name = serde_json::Map::new();
    for c in &all {
        by_name.insert(c.name.clone(), to_json(c));
    }
    json!({
        "_provenance": "P1-2. Written by crates/apex-math/tests/sizer_n_cases.rs from apex_math::walk::search; \
            that test and test/lean/LeanSizerN.t.sol check every case. Tokens are named by the rank of their \
            addresses; hop i sells path[i] for path[i + 1], the last back to path[0]. Reserves are in the hop's \
            direction. Regenerate only when the Rust is right.",
        "names": names, "cases": by_name,
    })
}

#[test]
#[ignore = "writes the fixture"]
fn regenerate_sizer_n_cases() {
    std::fs::write(path(), serde_json::to_string_pretty(&cases()).unwrap() + "\n").unwrap();
}

#[test]
fn the_fixture_is_still_what_the_search_computes() {
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(path()).unwrap()).unwrap();
    assert_eq!(on_disk, cases());
}

/// A pool initializes only ticks on its spacing, and the contract's pools
/// refuse any other: a case with one would test nothing real.
#[test]
fn every_initialized_tick_is_on_its_pools_spacing() {
    for c in &all() {
        for p in &c.pools {
            if let Pool::Cl { spacing, ticks, .. } = p {
                for (t, _) in ticks {
                    assert_eq!(t % spacing, 0, "{}: tick {t} at spacing {spacing}", c.name);
                }
            }
        }
    }
}

#[test]
fn most_cases_trade_and_every_limit_is_met() {
    let all = all();
    let sized: Vec<Searched> = all.iter().map(sized).collect();
    let trading = sized.iter().filter(|s| !s.size.is_zero()).count();
    assert!(trading * 10 >= all.len() * 6, "{trading} of {} trade", all.len());
    let count = |f: fn(&Searched) -> bool| sized.iter().filter(|s| f(s)).count();
    assert!(count(|s| s.capped) >= 2, "the cap is met");
    assert!(count(|s| s.truncated && !s.size.is_zero()) >= 3, "the step limit is met");
    assert!(count(|s| s.cross_gas > 0) >= 5, "ticks are crossed");
    assert!(count(|s| s.steps >= 3) >= 2, "boundaries on several legs");
    assert_eq!(count(|s| s.ladder_end), 0, "the ladders cover every case");
}

/// The search's net against a brute-force best: 512 points up to twice its
/// size (or the cap), then 512 around the best of them, each over what the
/// step limit allows. Within a tenth of a percent on every case but one: at a
/// gas price that makes one crossing cost more than the route can make, every
/// point the search evaluates crosses, and it trades nothing where a smaller
/// size would net (the contract compares only what it evaluated). On Base a
/// crossing costs a few hundred billion wei.
#[test]
fn every_size_nets_within_a_tenth_of_a_percent_of_the_best() {
    let mut short = Vec::new();
    for c in &all() {
        let books = books(c);
        let legs = legs(c, &books);
        let s = sized(c);
        let net = |x: U256| -> Option<f64> {
            let at = evaluate(&legs, x, c.max_steps)?;
            let cost = to_start(U256::from(at.cross_gas) * U256::from(c.wei_per_gas), c.rate.map(U256::from))?;
            at.ok.then(|| at.out.as_u128() as f64 - x.as_u128() as f64 - cost.as_u128() as f64)
        };
        let reach = if s.size.is_zero() { U256::exp10(24) } else { s.size * 2 }.min(c.cap);
        let (mut best, mut best_x) = (0.0f64, U256::zero());
        for k in 1..=512u64 {
            let x = reach * k / 512;
            if let Some(n) = net(x).filter(|n| *n > best) {
                (best, best_x) = (n, x);
            }
        }
        let lo = best_x.saturating_sub(reach / 512);
        for k in 0..=512u64 {
            let x = (lo + reach / 256 * k / 512).min(c.cap);
            if let Some(n) = net(x).filter(|n| *n > best) {
                best = n;
            }
        }
        let got = if s.size.is_zero() { 0.0 } else { net(s.size).unwrap() };
        if got < best * 0.999 {
            short.push(format!("{}: {got} against {best}", c.name));
        }
    }
    assert_eq!(short.len(), 1, "{short:?}");
    assert!(short[0].starts_with("crossing_too_dear: 0 against"), "{short:?}");
}
