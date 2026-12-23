//! The census's targets (R36): the routes where trigger-block arbitrage our
//! executor can run happens, start-in pool first, and what their winners
//! paid per gas, as `scripts/data/arb_census/targets.py` writes them each
//! day. R37: a route starts in WETH or USDC, and a v4 pool is named by its
//! 32-byte pool ID. P1-3: or, for `LeanExecutor4`, in any token the census
//! saw it start and gain.

use alloy_primitives::{Address, B256};
use ethers_core::types::U256;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

/// How far ahead of this host's clock a file's `generated_at` may be: the
/// census runs on the same host, so only a small step of the clock.
pub const CLOCK_SKEW_S: u64 = 300;

/// A route's key: its start token, then its pools, start-in pool first. WETH
/// into a WETH/USDC pool and USDC into it are opposite trades, with their own
/// winners. P1-2: two pools, or three for a triangle.
pub type RouteKey = (Address, Vec<Address>);

/// P1-2: the key a route is looked up by: its start token and pools,
/// start-in first, a longer route's other pools sorted. The census lists them
/// in trade order, as the frontier does (`frontier::route_through`), and a
/// file in another order of the rest names the same route: from one start-in
/// pool a triangle trades one way only.
fn key_of(start: Address, pools: &[Address]) -> RouteKey {
    let mut pools = pools.to_vec();
    if pools.len() > 2 {
        pools[1..].sort_unstable();
    }
    (start, pools)
}

/// P1-2: the most pools a route may name: `LeanExecutor4`'s hops.
pub const MAX_POOLS: usize = apex_exec::lean4::MAX_HOPS;

/// P1-3: whether `start` is a start token other than WETH and USDC: one only
/// `LeanExecutor4` trades.
pub fn is_other_start(start: Address) -> bool {
    start != crate::live::frontier::WETH && start != apex_exec::lean2::USDC
}

/// R41.2: the band edges in wei, ascending, and each band's winners: one
/// more list than edges.
pub type Bands = (Arc<[u128]>, Vec<Arc<[u128]>>);

/// R41.2: a route's measured winners' bids per gas, by the size of the gap
/// they took: cheap gaps are won at a few Mwei a gas, $1 ones at gwei.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RouteWinners {
    /// Every band's, R36's list: what a rung bids against with no bands.
    pub all: Arc<[u128]>,
    pub bands: Option<Bands>,
}

impl RouteWinners {
    /// R36's winners alone.
    pub fn unbanded(all: Vec<u128>) -> Self {
        Self { all: all.into(), bands: None }
    }

    /// The winners a rung taking `surplus_wei` bids against: those of gaps
    /// its size. An edge opens the band above it.
    pub fn at(&self, surplus_wei: U256) -> &[u128] {
        match &self.bands {
            Some((edges, lists)) => &lists[edges.iter().take_while(|e| surplus_wei >= U256::from(**e)).count()],
            None => &self.all,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "RawRoute")]
pub struct TargetRoute {
    /// Start-in pool first: the first leg of the cycle the route arms. A v4
    /// pool is its key address, as the book holds it. P1-2: two to
    /// [`MAX_POOLS`], in trade order from a census that records it; the
    /// frontier orders the rest by their tokens either way
    /// (`frontier::route_through`).
    pub pools: Vec<Address>,
    pub usd: f64,
    pub arbs: u32,
    /// The route's own winners' effective priority fees per gas, when it has
    /// twenty or more.
    pub bids_wei_per_gas: Option<Vec<u128>>,
    /// R41.2: the same by gap band, a band empty under twenty of its own.
    pub bands_wei_per_gas: Option<Vec<Vec<u128>>>,
    /// R37: the token the route starts in and gains; WETH when unnamed.
    pub start: Address,
    /// R37: the route's v4 pools' IDs, as the census named them.
    pub v4_ids: Vec<B256>,
    /// R49: the value of the route's arbitrage of $1 or more whose trigger
    /// the census saw on each of its pools, in `pools`' order; `None` from a
    /// census that did not record it.
    pub trigger_usd: Option<Vec<f64>>,
}

/// A route as the file holds it: pools as 20-byte addresses or 32-byte v4
/// pool IDs.
#[derive(Deserialize)]
struct RawRoute {
    pools: Vec<String>,
    usd: f64,
    arbs: u32,
    #[serde(default)]
    bids_wei_per_gas: Option<Vec<u128>>,
    #[serde(default)]
    bands_wei_per_gas: Option<Vec<Vec<u128>>>,
    #[serde(default)]
    start: Option<Address>,
    #[serde(default)]
    trigger_usd: Option<Vec<f64>>,
}

impl TryFrom<RawRoute> for TargetRoute {
    type Error = String;

    fn try_from(r: RawRoute) -> Result<Self, String> {
        let mut v4_ids = Vec::new();
        let mut pool = |s: &str| -> Result<Address, String> {
            let hex = s.strip_prefix("0x").unwrap_or(s);
            match hex.len() {
                40 => s.parse().map_err(|e| format!("pool {s:?}: {e}")),
                64 => {
                    let id: B256 = s.parse().map_err(|e| format!("pool {s:?}: {e}"))?;
                    v4_ids.push(id);
                    Ok(crate::live::v4::key_address(id))
                }
                _ => Err(format!("pool {s:?} is neither an address nor a v4 pool ID")),
            }
        };
        if !(2..=MAX_POOLS).contains(&r.pools.len()) {
            return Err(format!("a route of {} pools: two to {MAX_POOLS}", r.pools.len()));
        }
        let pools = r.pools.iter().map(|p| pool(p)).collect::<Result<Vec<_>, _>>()?;
        if r.trigger_usd.as_ref().is_some_and(|t| t.len() != pools.len()) {
            return Err(format!("a trigger split of {} values for {} pools", r.trigger_usd.as_ref().map_or(0, Vec::len), pools.len()));
        }
        Ok(Self {
            pools,
            usd: r.usd,
            arbs: r.arbs,
            bids_wei_per_gas: r.bids_wei_per_gas,
            bands_wei_per_gas: r.bands_wei_per_gas,
            start: r.start.unwrap_or(crate::live::frontier::WETH),
            v4_ids,
            trigger_usd: r.trigger_usd,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Targets {
    pub generated_at: String,
    pub days: Vec<String>,
    /// The census's own verdict: enough days, a route, finite values.
    pub ok: bool,
    pub routes: Vec<TargetRoute>,
    /// Every targeted route's winners, ascending.
    pub bids_wei_per_gas: Vec<u128>,
    /// R41.2: the gap bands' edges in wei, ascending.
    #[serde(default)]
    pub band_edges_wei: Option<Vec<u128>>,
    /// R38: the census's contest sample, read only by [`Targets::share_sample`]
    /// so that a malformed one never refuses the targets.
    #[serde(default)]
    pub contest: Option<serde_json::Value>,
    /// R41.2: each route's winners, by start token and pools, and
    /// everyone's (R36's, unbanded), built by `load`.
    #[serde(skip)]
    winners: BTreeMap<RouteKey, RouteWinners>,
    #[serde(skip)]
    everyone: RouteWinners,
    /// P1-1: each route's place in `routes`, by its key, built by `load`:
    /// the engines look a route up for every candidate of every pass, and
    /// the census may name 500.
    #[serde(skip)]
    by_key: BTreeMap<RouteKey, usize>,
}

/// R38: the contest section as the census writes it; its `report` is for
/// people and is not read.
#[derive(Deserialize)]
struct Contest {
    model_version: String,
    scale: u64,
    rows: Vec<(u128, u64)>,
    effective: u64,
    fit_ok: bool,
}

impl Targets {
    /// The file at `path`, refused when older than `max_age_s` at `now_unix`
    /// or stamped more than [`CLOCK_SKEW_S`] after it, when a route is
    /// malformed or named twice, or when a winners' list does not ascend.
    pub fn load(path: &Path, now_unix: u64, max_age_s: u64) -> Result<Self, String> {
        let shown = path.display();
        let text = std::fs::read_to_string(path).map_err(|e| format!("targets file {shown}: {e}"))?;
        let mut t: Self = serde_json::from_str(&text).map_err(|e| format!("targets file {shown}: {e}"))?;
        let at = unix_of(&t.generated_at)
            .ok_or_else(|| format!("targets file {shown}: generated_at {:?} is not YYYY-MM-DDTHH:MM:SSZ", t.generated_at))?;
        if at > now_unix.saturating_add(CLOCK_SKEW_S) {
            return Err(format!(
                "targets file {shown} is from the future: generated {}, {} s after this host's clock, at most {CLOCK_SKEW_S} s allowed",
                t.generated_at,
                at - now_unix
            ));
        }
        let age = now_unix.saturating_sub(at);
        if age > max_age_s {
            return Err(format!(
                "targets file {shown} is stale: generated {}, {age} s ago, at most {max_age_s} s allowed",
                t.generated_at
            ));
        }
        let ascends = |v: &[u128]| v.windows(2).all(|w| w[0] <= w[1]);
        if !ascends(&t.bids_wei_per_gas) {
            return Err(format!("targets file {shown}: everyone's winners do not ascend"));
        }
        let mut keys = BTreeSet::new();
        for r in &t.routes {
            let named = format!("the route {} from {:#x}", r.pools.iter().map(|p| format!("{p:#x}")).collect::<Vec<_>>().join(", "), r.start);
            if !keys.insert(key_of(r.start, &r.pools)) {
                return Err(format!("targets file {shown}: {named} is named twice"));
            }
            if !r.bids_wei_per_gas.as_deref().is_none_or(ascends) {
                return Err(format!("targets file {shown}: {named}'s winners do not ascend"));
            }
            if !r.bands_wei_per_gas.iter().flatten().all(|b| ascends(b)) {
                return Err(format!("targets file {shown}: {named}'s winners in a band do not ascend"));
            }
            if r.pools.iter().collect::<BTreeSet<_>>().len() != r.pools.len() {
                return Err(format!("targets file {shown}: {named} names a pool twice"));
            }
            if r.usd < 0.0 {
                return Err(format!("targets file {shown}: {named} is worth {}", r.usd));
            }
            if r.trigger_usd.as_ref().is_some_and(|v| v.iter().any(|x| *x < 0.0)) {
                return Err(format!("targets file {shown}: {named}'s trigger split {:?} is negative", r.trigger_usd));
            }
        }
        t.index();
        Ok(t)
    }

    /// R41.2: each route's winners by band: its own where the census measured
    /// twenty, its R36 list otherwise, so only a route with its own evidence
    /// bids differently. Edges that do not ascend, or a route's bands that do
    /// not line up with them, are not read: R36's lists.
    fn index(&mut self) {
        let all: Arc<[u128]> = Arc::from(self.bids_wei_per_gas.as_slice());
        let edges: Option<Arc<[u128]>> =
            self.band_edges_wei.as_ref().filter(|e| e.windows(2).all(|w| w[0] < w[1])).map(|e| Arc::from(e.as_slice()));
        let mut by_route = BTreeMap::new();
        for r in &self.routes {
            let own_all: Arc<[u128]> = r.bids_wei_per_gas.as_deref().map_or_else(|| Arc::clone(&all), Arc::from);
            let own = r.bands_wei_per_gas.as_ref();
            let bands = edges.as_ref().zip(own.filter(|b| edges.as_ref().is_some_and(|e| b.len() == e.len() + 1))).map(|(edges, own)| {
                let lists = own.iter().map(|b| if b.is_empty() { Arc::clone(&own_all) } else { Arc::from(b.as_slice()) }).collect();
                (Arc::clone(edges), lists)
            });
            // `load` refuses a route named twice: one entry a route.
            by_route.entry(key_of(r.start, &r.pools)).or_insert(RouteWinners { all: own_all, bands });
        }
        self.everyone = RouteWinners { all, bands: None };
        self.winners = by_route;
        self.by_key = self.routes.iter().enumerate().map(|(i, r)| (key_of(r.start, &r.pools), i)).collect();
    }

    /// P1-2: the route `start` through `pools`, start-in first, if targeted
    /// ([`key_of`]: a longer route in either order of its other pools).
    pub fn route_through(&self, start: Address, pools: &[Address]) -> Option<&TargetRoute> {
        self.by_key.get(&key_of(start, pools)).and_then(|i| self.routes.get(*i))
    }

    /// The route `start` into `start_in`, then `other`, if targeted.
    fn route(&self, start: Address, start_in: Address, other: Address) -> Option<&TargetRoute> {
        self.route_through(start, &[start_in, other])
    }

    /// Every pool a targeted route uses.
    pub fn pools(&self) -> BTreeSet<Address> {
        self.routes.iter().flat_map(|r| r.pools.iter().copied()).collect()
    }

    /// P1-2: the targeted routes of more than two pools, each with its start
    /// token: what the frontier builds cycles through (`build_routes`).
    pub fn longer_routes(&self) -> Vec<(Address, Vec<Address>)> {
        self.routes.iter().filter(|r| r.pools.len() > 2).map(|r| (r.start, r.pools.clone())).collect()
    }

    /// P1-3: the targeted routes that start in a token other than WETH and
    /// USDC, each with its start token: the frontier enumerates no cycle
    /// from one, and builds each through its pools (`build_routes`).
    pub fn other_start_routes(&self) -> Vec<(Address, Vec<Address>)> {
        self.routes.iter().filter(|r| is_other_start(r.start)).map(|r| (r.start, r.pools.clone())).collect()
    }

    /// Whether the route `start_in`, then `other`, is targeted, in any start
    /// token.
    pub fn has(&self, start_in: Address, other: Address) -> bool {
        self.routes.iter().any(|r| r.pools == [start_in, other])
    }

    /// Whether the route `start_in`, then `other`, is targeted in `start`
    /// (R37): WETH into a WETH/USDC pool and USDC into it are opposite trades.
    pub fn has_route(&self, start: Address, start_in: Address, other: Address) -> bool {
        self.route(start, start_in, other).is_some()
    }

    /// R43: what the census valued the route at, in dollars over its days:
    /// `start` into `start_in`, then `other`. Nothing for one it does not
    /// target.
    pub fn usd_for(&self, start: Address, start_in: Address, other: Address) -> f64 {
        self.route(start, start_in, other).map_or(0.0, |r| r.usd)
    }

    /// R49: the route's value by the pool its trades began on, `start_in`'s
    /// first; `None` for a route it does not target or has no split for.
    pub fn trigger_usd_for(&self, start: Address, start_in: Address, other: Address) -> Option<[f64; 2]> {
        self.trigger_split(start, &[start_in, other]).and_then(|t| <[f64; 2]>::try_from(t).ok())
    }

    /// P1-2: [`Self::trigger_usd_for`] for a route through `pools`, each
    /// pool's share in `pools`' order, whatever order the census listed
    /// them in.
    pub fn trigger_split(&self, start: Address, pools: &[Address]) -> Option<Vec<f64>> {
        let r = self.route_through(start, pools)?;
        let split = r.trigger_usd.as_deref()?;
        pools.iter().map(|p| r.pools.iter().position(|q| q == p).and_then(|i| split.get(i).copied())).collect()
    }

    /// P1-2: [`Self::usd_for`] for a route through `pools`.
    pub fn usd_through(&self, start: Address, pools: &[Address]) -> f64 {
        self.route_through(start, pools).map_or(0.0, |r| r.usd)
    }

    /// The winners' bids an arm on the route `start` into `start_in`, then
    /// `other`, bids against: its own when it has them, every targeted
    /// route's otherwise, never the other start token's on the same pools.
    pub fn bids_for(&self, start: Address, start_in: Address, other: Address) -> &[u128] {
        self.route(start, start_in, other).and_then(|r| r.bids_wei_per_gas.as_deref()).unwrap_or(&self.bids_wei_per_gas)
    }

    /// R41.2: the winners an arm on that route bids against, by the gap it
    /// would take: `bids_for`'s, banded when the census banded them.
    pub fn winners_for(&self, start: Address, start_in: Address, other: Address) -> RouteWinners {
        self.winners_through(start, &[start_in, other])
    }

    /// P1-2: [`Self::winners_for`] for a route through `pools`.
    pub fn winners_through(&self, start: Address, pools: &[Address]) -> RouteWinners {
        self.winners.get(&key_of(start, pools)).unwrap_or(&self.everyone).clone()
    }

    /// R38: the contest sample the arms' `best_share` bids against, or why
    /// there is none fit to use.
    pub fn share_sample(&self) -> Result<crate::armed::bid::ShareSample, String> {
        let raw = self.contest.as_ref().ok_or("the targets carry no contest sample")?;
        let c = Contest::deserialize(raw).map_err(|e| format!("the contest sample does not parse: {e}"))?;
        if c.scale != crate::armed::bid::SHARE_SCALE {
            return Err(format!("the contest sample's scale is {}, not {}", c.scale, crate::armed::bid::SHARE_SCALE));
        }
        if c.rows.is_empty() {
            return Err("the contest sample has no rows".into());
        }
        crate::armed::bid::ShareSample::new(c.rows, c.effective, c.fit_ok, c.model_version)
    }

    /// Fit to arm live: the census says so, and names a route.
    pub fn live_ready(&self) -> bool {
        self.ok && !self.routes.is_empty()
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ` as Unix seconds.
fn unix_of(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() != 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' || b[19] != b'Z' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| -> Option<u64> {
        let part = s.get(r)?;
        part.bytes().all(|c| c.is_ascii_digit()).then(|| part.parse().ok()).flatten()
    };
    let (y, m, d, hh, mm, ss) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 59 {
        return None;
    }
    let days = u64::try_from(days_from_civil(i64::try_from(y).ok()?, m as i64, d as i64)).ok()?;
    Some(days * 86_400 + hh * 3_600 + mm * 60 + ss)
}

/// Days from 1970-01-01 to a proleptic Gregorian date (H. Hinnant's
/// `days_from_civil`; the inverse of `shadow::ledger`'s `civil_from_days`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
