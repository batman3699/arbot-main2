//! The live frontier: 2-hop cycles over the pool book (Task 8.5 R4).
//!
//! # Which cycles
//!
//! For every pair in the book carrying two or more pools, every ordered pair of
//! distinct pools `(A, B)` is a cycle `start → A → other → B → start`. The event
//! census priced exactly this shape and nothing deeper, and this repository's
//! ~1,200-sample census found 3- and 4-hop routes strictly worse.
//!
//! **Native-token cycles only, for now.** `LiveEconomics` compares the gross —
//! output minus input, in the cycle's own token — against costs in wei, so a
//! cycle is priced exactly only when it starts and ends in WETH. A cycle through
//! USDC/cbBTC would need a token price in the economics, which it does not take
//! yet; pricing it anyway would compare USDC against wei.
//!
//! # Which capital
//!
//! The executor holds no inventory, so every cycle borrows its input from the
//! Balancer vault — zero-fee on Base. The template names it; the call builder
//! encodes it; last-mile revalidation checks the vault can actually lend it.

use crate::live::book::PoolSnapshot;
use crate::live::inventory::Venue;
use alloy_primitives::{address, keccak256, Address, B256};
use apex_search::frontier::{
    FeeVariant, Frontier, GasClass, RouteId, RouteTemplate, TickNeighborhood,
};
use apex_types::ids::{ChainId, FlashProviderId, PoolId, TokenId};
use apex_types::route::{ComplexityCost, RouteCommitment, RouteHop};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Wrapped ether on Base.
pub const WETH: Address = address!("4200000000000000000000000000000000000006");

/// The Balancer vault's flash loans. `FlashProviderId(0)` is "borrows nothing",
/// so the first real provider is 1.
pub const BALANCER_FLASH: FlashProviderId = FlashProviderId(1);

/// Balancer V2's vault on Base, the lender behind [`BALANCER_FLASH`]. The
/// executor borrows from its own configured vault whatever a plan says; this is
/// the address the plan names, and so the one its commitment covers.
pub const BALANCER_VAULT: Address = address!("BA12222222228d8Ba445958a75a0704d566BF2C8");

/// The adapter id `script/DeployAndConfigure.s.sol` registers Aerodrome
/// Slipstream's router under, with `exactInputSingle` allowlisted.
pub const SLIPSTREAM_ADAPTER: u16 = 1;

/// Aerodrome Slipstream's `SwapRouter` on Base: what adapter 1 must be. Its
/// `factory()` is Slipstream's, and its code holds `exactInputSingle`.
pub const SLIPSTREAM_ROUTER: Address = address!("BE6D8f0d05cC4be24d5167a3eF062215bE6D18a5");

/// The adapter id PancakeSwap v3's router is registered under. Not by the
/// deploy script: by the owner's own `registerAdapter`, after it.
pub const PANCAKE_ADAPTER: u16 = 2;

/// PancakeSwap's `SmartRouter` on Base: what adapter 2 must be. Its `factory()`
/// is PancakeSwap's v3 factory and its code holds `IV3SwapRouter`'s
/// `exactInputSingle` (read 2026-10-03).
pub const PANCAKE_SMART_ROUTER: Address = address!("678Aa4bF4E210cf2166753e054d5b7c31cc7fa86");

/// The adapter id Aerodrome's second Slipstream factory's router is registered
/// under: by the owner's `registerAdapter`, after the deploy (R22).
pub const SLIPSTREAM_V3_ADAPTER: u16 = 3;

/// The second Slipstream factory's `SwapRouter`: what adapter 3 must be. Its
/// `factory()` is `0xf8f2…`, and its code (9,908 bytes, as the first router's)
/// holds `exactInputSingle` `0xa026383e` (read 2026-10-08).
pub const SLIPSTREAM_V3_ROUTER: Address = address!("698Cb2b6dd822994581fEa6eA4Fc755d1363A92F");

/// The adapter id Aerodrome v2's router is registered under (R24).
pub const AERODROME_V2_ADAPTER: u16 = 4;

/// Aerodrome's v2 `Router` on Base: what adapter 4 must be. Its
/// `defaultFactory()` is `0x420D…`, its `weth()` WETH, and its
/// `getAmountsOut` matched the WETH/USDC pool's own quote to the unit
/// (2026-10-09).
pub const AERODROME_V2_ROUTER: Address = address!("cF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43");

/// Domain separator for [`route_hash`].
pub const ROUTE_HASH_DOMAIN: &[u8] = b"apex.route.v1";

/// One hop of a cycle, as the pricer and the call builder both need it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leg {
    pub pool: Address,
    pub venue: Venue,
    pub token_in: Address,
    pub token_out: Address,
    /// Selling token0 for token1, which moves the price down.
    pub zero_for_one: bool,
    pub fee_ppm: u32,
    /// R37: a v4 pool's key, which `LeanExecutor2`'s hop carries.
    pub v4: Option<crate::live::v4::V4Key>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cycle {
    pub id: RouteId,
    pub start: Address,
    /// In trade order, each leg taking the one before's output. Two for every
    /// cycle [`cycles`] enumerates; P1-2: three for a census-targeted route
    /// ([`route_through`]), which only the sized lane on `LeanExecutor4` arms.
    pub legs: Vec<Leg>,
    pub commitment: RouteCommitment,
}

/// keccak over the chain and the normalized hop list — §25's dedup key. The
/// domain separator keeps it from colliding with any other hash in the system,
/// and every field of every hop is in it: two cycles over the same pools in
/// opposite directions are different trades.
pub fn route_hash(chain: ChainId, legs: &[Leg]) -> B256 {
    let mut buf = Vec::with_capacity(ROUTE_HASH_DOMAIN.len() + 8 + legs.len() * 66);
    buf.extend_from_slice(ROUTE_HASH_DOMAIN);
    buf.extend_from_slice(&chain.0.to_be_bytes());
    for l in legs {
        buf.extend_from_slice(&l.venue.id().0.to_be_bytes());
        buf.extend_from_slice(l.pool.as_slice());
        buf.extend_from_slice(l.token_in.as_slice());
        buf.extend_from_slice(l.token_out.as_slice());
        buf.extend_from_slice(&l.fee_ppm.to_be_bytes());
    }
    keccak256(&buf)
}

fn leg(p: &PoolSnapshot, token_in: Address) -> Leg {
    let zero_for_one = token_in == p.spec.token0;
    Leg {
        pool: p.spec.pool,
        venue: p.spec.venue,
        token_in,
        token_out: if zero_for_one { p.spec.token1 } else { p.spec.token0 },
        zero_for_one,
        fee_ppm: p.state.fee_ppm,
        v4: p.spec.v4,
    }
}

/// The cycle over `legs`, in trade order: its id and commitment.
fn cycle_of(chain: ChainId, start: Address, legs: Vec<Leg>) -> Cycle {
    let hash = route_hash(chain, &legs);
    let id = RouteId(u64::from_be_bytes(hash.0[..8].try_into().unwrap_or([0; 8])));
    let hops = legs.len();
    let commitment = RouteCommitment {
        hops: legs
            .iter()
            .map(|l| RouteHop {
                venue: l.venue.id(),
                pool: PoolId { chain, address: l.pool },
                token_in: TokenId { chain, address: l.token_in },
                token_out: TokenId { chain, address: l.token_out },
                fee_ppm: l.fee_ppm,
            })
            .collect(),
        complexity_cost: ComplexityCost {
            hops: u8::try_from(hops).unwrap_or(u8::MAX),
            external_calls: u16::try_from(hops).unwrap_or(u16::MAX),
            calldata_bytes: u32::try_from(132 + hops * 196).unwrap_or(u32::MAX),
            state_deps: u16::try_from(hops).unwrap_or(u16::MAX),
            tick_crossings: 0,
            hooks: 0,
            gas_estimate: 455_000,
            failure_surface: 0.0,
        },
        route_hash: hash,
    };
    Cycle { id, start, legs, commitment }
}

/// P1-2: the cycle from `start` through `pools` in that order, each pool
/// taking the one before's output and the last returning `start`: a route the
/// census targets. `None` when a pool is not in `snapshot`, the tokens do not
/// chain, or a pool is named twice. The census names a route's pools in
/// trade order, start-in first, but the order is taken from the tokens, so a
/// file naming the rest in another order builds the same cycle: each next
/// pool is the one of the rest that takes what the last paid. On a triangle
/// that order is the only one.
pub fn route_through(chain: ChainId, start: Address, pools: &[Address], snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>) -> Option<Cycle> {
    let (first, rest) = pools.split_first()?;
    let head = snapshot.get(first)?;
    if head.spec.token0 != start && head.spec.token1 != start {
        return None;
    }
    let mut legs = vec![leg(head, start)];
    let mut left: Vec<&Arc<PoolSnapshot>> = rest.iter().map(|p| snapshot.get(p)).collect::<Option<_>>()?;
    while !left.is_empty() {
        let paid = legs.last()?.token_out;
        let at = left.iter().position(|p| p.spec.token0 == paid || p.spec.token1 == paid)?;
        legs.push(leg(left.remove(at), paid));
    }
    let distinct: std::collections::BTreeSet<Address> = legs.iter().map(|l| l.pool).collect();
    (legs.last()?.token_out == start && distinct.len() == legs.len() && legs.len() >= 2).then(|| cycle_of(chain, start, legs))
}

/// Every 2-hop cycle from `start` over the pools in `snapshot`.
pub fn cycles(
    chain: ChainId,
    start: Address,
    snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>,
) -> Vec<Cycle> {
    let mut by_pair: BTreeMap<(Address, Address), Vec<&Arc<PoolSnapshot>>> = BTreeMap::new();
    for p in snapshot.values() {
        if p.spec.token0 == start || p.spec.token1 == start {
            by_pair.entry(p.spec.pair()).or_default().push(p);
        }
    }
    let mut out = Vec::new();
    for pools in by_pair.values().filter(|v| v.len() >= 2) {
        for a in pools {
            for b in pools {
                if a.spec.pool == b.spec.pool {
                    continue;
                }
                let first = leg(a, start);
                let second = leg(b, first.token_out);
                out.push(cycle_of(chain, start, vec![first, second]));
            }
        }
    }
    out
}

/// The frontier's view of a cycle.
pub fn template(chain: ChainId, c: &Cycle, snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>) -> RouteTemplate {
    RouteTemplate {
        id: c.id,
        chain,
        topology: std::iter::once(c.start).chain(c.legs.iter().map(|l| l.token_out)).map(|address| TokenId { chain, address }).collect(),
        venue_sequence: c.legs.iter().map(|l| l.venue.id()).collect(),
        fee_variants: c
            .legs
            .iter()
            .map(|l| FeeVariant {
                venue: l.venue.id(),
                pool: PoolId { chain, address: l.pool },
                fee_ppm: l.fee_ppm,
            })
            .collect(),
        tick_neighborhood: c
            .legs
            .iter()
            .filter_map(|l| {
                // A constant-product pool has no ticks to name (R24).
                snapshot.get(&l.pool).filter(|p| p.reserves.is_none()).map(|p| {
                    (
                        PoolId { chain, address: l.pool },
                        TickNeighborhood { lower: p.ladder.lower_bound(), upper: p.ladder.upper_bound() },
                    )
                })
            })
            .collect(),
        hook_fingerprint: None,
        // R29: Morpho Blue, the cheaper loan; the economics falls back to
        // Balancer's vault for an amount Morpho does not cover.
        flash_source: crate::live::lenders::MORPHO_FLASH,
        expected_gas_class: if c.legs.len() == 2 { GasClass::TwoHopConcentrated } else { GasClass::Deeper },
        last_profitable: None,
    }
}

/// The frontier and the cycles behind it, keyed by the same id.
pub fn build(
    chain: ChainId,
    start: Address,
    snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>,
) -> (Frontier, BTreeMap<RouteId, Cycle>) {
    build_starts(chain, &[start], snapshot)
}

/// R37: [`build`] from each of `starts` (WETH and USDC), one frontier over all
/// of their cycles. A cycle's `start` says which it begins and ends in.
pub fn build_starts(
    chain: ChainId,
    starts: &[Address],
    snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>,
) -> (Frontier, BTreeMap<RouteId, Cycle>) {
    build_routes(chain, starts, &[], snapshot)
}

/// P1-2: [`build_starts`], and the cycle through each of `routes` (a start
/// token and its pools, start-in first: the census's routes of three pools)
/// that [`route_through`] can chain on `snapshot`. Three-pool cycles are not
/// enumerated: through the hub tokens they would number in the hundreds of
/// thousands, and the census's value says which of them trade.
pub fn build_routes(
    chain: ChainId,
    starts: &[Address],
    routes: &[(Address, Vec<Address>)],
    snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>,
) -> (Frontier, BTreeMap<RouteId, Cycle>) {
    let mut frontier = Frontier::new();
    let mut by_id = BTreeMap::new();
    let longer = routes.iter().filter_map(|(start, pools)| route_through(chain, *start, pools, snapshot));
    for c in starts.iter().flat_map(|start| cycles(chain, *start, snapshot)).chain(longer) {
        // A template the frontier refuses as inconsistent is not priced either.
        if frontier.insert(template(chain, &c, snapshot)).is_ok() {
            by_id.insert(c.id, c);
        }
    }
    (frontier, by_id)
}
