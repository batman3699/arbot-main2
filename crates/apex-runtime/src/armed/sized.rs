//! The sized arming engine (Task 8.5 R40.1): standing arms for
//! `LeanExecutor3`, which sizes each trade itself at execution. Beside R39's
//! [`super::engine::Engine`], not in place of it: both run on one feed until
//! this one is flipped live.
//!
//! # What differs from R39
//!
//! - **A slot is priced through the mirror** ([`sized_points`]): a threshold
//!   at the band's adverse edge, no size, and a second tier when it can pay.
//! - **A candidate's value is its expected net**: the mirror's net across the
//!   move distribution, times the contest's chance, less the expected cost of
//!   `NoTrade`s and reverts.
//! - **The fill is greedy on marginal net** ([`fill`]). Arms sharing a
//!   trigger pool and direction are a group: one move makes them all
//!   eligible. A second route in a group is worth what is left after
//!   replaying the trades chosen before it on the book, and a tier 2 only
//!   what it adds to its tier 1.
//! - **A sample's zero is not evidence of zero**: the chance of winning is
//!   floored at [`P_WIN_FLOOR`], and of the move at [`P_MOVE_FLOOR`], so an
//!   unmeasured route ranks last instead of being left out. An arm costs
//!   nothing unless it pays, and routes never armed were 54% of the gap.
//! - **The fingerprint** is the threshold, the band and the bid, and an
//!   Aerodrome v2 pool's fee words (P0-1c). Size is the executor's, so a
//!   pool's liquidity moving doesn't re-arm.

use super::bid::{BidModel, ShareSample};
use super::engine::{position, window_end, words_of, BidInputs, EngineStats, RouteBids};
use super::targets::RouteWinners;
use super::lines::{Arm, ArmedLine, Plan4, SizedLine, StartAt, TriggerLiquidity};
use super::moves::{gap_key, spread_key, MoveStats};
use super::plan::{sized_call, sized_trade, SizedOutcome, SizedTerms};
use super::predicate;
use super::threshold::{expected_net, sized_points, spike_point, trigger_up, Pricing, SizedArmPoint, SpikeTier, StartRates, BAND_WIDTHS, SPIKE_TIER_BASE, TIER1_BID_STEPS};
use crate::live::book::PoolSnapshot;
use crate::live::frontier::Cycle;
use crate::live::gas::{SettlementGas, HOOK_SAVING4, LEAN, LEAN4, N_HOP_LIMIT, SIZED, SIZED4, ZERO_SLOT_PREMIUM};
use alloy_primitives::{keccak256, Address};
use apex_exec::lean2::Lean2Lender;
use apex_search::frontier::RouteId;
use ethers_core::types::U256;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The L2 gas price oracle, whose `getL1FeeUpperBound` a sized plan's L1
/// bound comes from.
pub const GAS_PRICE_ORACLE: Address = alloy_primitives::address!("420000000000000000000000000000000000000F");
/// A sized arm's transaction, unsigned, in bytes: a 162-byte plan's calldata
/// (260) and the envelope, rounded up.
pub const SIZED_TX_BYTES: u64 = 512;

/// `getL1FeeUpperBound(uint256)`'s calldata for a transaction of `bytes`.
pub fn l1_upper_call(bytes: u64) -> Vec<u8> {
    let mut data = keccak256("getL1FeeUpperBound(uint256)")[..4].to_vec();
    let mut word = [0u8; 32];
    U256::from(bytes).to_big_endian(&mut word);
    data.extend_from_slice(&word);
    data
}

/// The oracle's answer as wei; None for one that is not a word, or past 128 bits.
pub fn l1_upper_of(answer: &[u8]) -> Option<u128> {
    let word: [u8; 32] = answer.get(..32)?.try_into().ok()?;
    let v = U256::from_big_endian(&word);
    (v.bits() <= 128).then(|| v.as_u128())
}

/// The least chance of winning a candidate is valued at.
pub const P_WIN_FLOOR: f64 = 0.001;
/// The least chance of a move a candidate is valued at: a pool or spread not
/// yet seen moving that far is not known never to.
pub const P_MOVE_FLOOR: f64 = 0.000_1;

/// R43: what a pending spike arm holds of the day's budget. R43.1: an
/// ordinary sized arm always holds its worst case.
///
/// The executor trades only when the trade nets its floor after its own gas
/// at the price it was included at, so an inclusion costs the sender either
/// nothing net, or a `NoTrade`'s gas, or, rarely, a revert's. `WorstCase`
/// holds the whole gas limit at the arm's fee, which no bid for a large trade
/// fits under a small budget: at 20 gwei the limit alone is 0.02 ETH.
/// `NoTrade` holds what an inclusion that does not trade costs; a revert is
/// then the day's loss cap's to stop, after the fact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reserve {
    #[default]
    WorstCase,
    NoTrade,
}

impl Reserve {
    /// The gas a pending spike arm holds at its fee, `no_trade` being what a
    /// `NoTrade` on its route uses ([`crate::live::gas::SizedGas::no_trade`])
    /// and `limit` the arm's own gas limit (R57).
    pub const fn gas(self, no_trade: u64, limit: u64) -> u64 {
        match self {
            Self::WorstCase => limit,
            Self::NoTrade => no_trade,
        }
    }
}

/// R43: the lane's senders, and which of them each spike tier holds: the
/// ordinary tiers arm on the first, each spike tier on its own after them, in
/// the tiers' order. A sender is funded for its tier's cap, so the engine
/// and the live worker both read the split from here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Senders {
    pub total: usize,
    pub tiers: Vec<SpikeTier>,
}

impl Senders {
    pub fn ordinary(&self) -> usize {
        self.total.saturating_sub(self.tiers.iter().map(|t| t.senders).sum())
    }

    /// `tier`'s spike tier; None for 1 and 2, and past the last configured.
    pub fn spike(&self, tier: u8) -> Option<&SpikeTier> {
        self.tiers.get(usize::from(tier.checked_sub(SPIKE_TIER_BASE)?))
    }

    /// The slots `tier`'s arms are sent from.
    pub fn slots(&self, tier: u8) -> std::ops::Range<usize> {
        let ordinary = self.ordinary();
        let Some(k) = tier.checked_sub(SPIKE_TIER_BASE).map(usize::from) else { return 0..ordinary };
        let start = ordinary + self.tiers.iter().take(k).map(|t| t.senders).sum::<usize>();
        start..start + self.tiers.get(k).map_or(0, |t| t.senders)
    }
}

#[derive(Clone, Debug)]
pub struct SizedSettings {
    pub max_senders: usize,
    pub window_s: u64,
    pub block_time_ms: u64,
    pub band_cap_bps: u32,
    pub liquidity_floor_bps: u32,
    /// P0-6: a floor on the trigger pool's in-range liquidity, in bps of what
    /// the engine priced the threshold with (`armed.sized`'s
    /// `trigger_liquidity_floor_bps`). None: the arm records the threshold's
    /// liquidity, and `apex armed-eval` measures floors on its fires.
    pub trigger_liquidity_floor_bps: Option<u32>,
    pub tier2_multiple: u32,
    pub executor3: Address,
    /// P0-1: `LeanExecutor4`, when configured: the lane's arms are then plan
    /// 4's, priced with its own gas model, and `executor3` is not sent to.
    pub executor4: Option<Address>,
    pub chain_id: u64,
    pub max_size_wei: u128,
    pub max_size_usdc: u128,
    pub max_priority_wei_per_gas: u128,
    pub min_net_wei: u64,
    pub max_steps: u8,
    /// The priors a candidate's value is charged with, in parts per million of
    /// its fires.
    pub p_no_trade_ppm: u32,
    pub p_revert_ppm: u32,
    /// P0-5: the `NoTrade` and revert rates measured for each tier group
    /// (`armed.sized.calibration`), as read at boot; a group not in it is
    /// charged the priors.
    pub measured: std::collections::BTreeMap<super::calibration::TierGroup, (u32, u32)>,
    /// How long a pass goes on pricing slots, and on how many threads.
    pub reprice_for: Duration,
    pub workers: usize,
    pub l1_fee_bound_wei: u128,
    /// R43: the tiers for large moves, each with its own senders, cap and
    /// size; none is R40.1's lane.
    pub tiers: Vec<SpikeTier>,
    /// R43: what a pending spike arm holds of the budget.
    pub reserve: Reserve,
    /// R43.1: the most the ordinary tiers' pending worst cases may hold:
    /// `armed`'s day's budget. The lane's own budget, which a pass is given,
    /// is for its spike tiers.
    pub ordinary_budget_wei: u128,
}

impl SizedSettings {
    /// R43: the senders, split by tier.
    pub fn senders(&self) -> Senders {
        Senders { total: self.max_senders, tiers: self.tiers.clone() }
    }

    /// P0-5: the `NoTrade` and revert rates `tier`'s fires are charged:
    /// its group's measured ones, else the priors.
    pub fn rates_for(&self, tier: u8) -> (u32, u32) {
        self.measured.get(&super::calibration::TierGroup::of(tier)).copied().unwrap_or((self.p_no_trade_ppm, self.p_revert_ppm))
    }

    /// R43: the priority cap `tier`'s bid is held to.
    pub fn cap_for(&self, tier: u8) -> u128 {
        tier.checked_sub(SPIKE_TIER_BASE).and_then(|k| self.tiers.get(usize::from(k))).map_or(self.max_priority_wei_per_gas, |t| t.cap_wei_per_gas)
    }

    pub fn window_blocks(&self) -> u64 {
        (self.window_s * 1_000).div_ceil(self.block_time_ms.max(1)).max(1)
    }

    /// The size cap in `start`'s units. P1-3: another start token's is the
    /// wei cap at `rate` ([`super::threshold::cap_in`]); zero without one.
    pub fn max_size(&self, start: Address, rate: Option<(U256, U256)>) -> U256 {
        super::threshold::cap_in(start, self.max_size_wei, self.max_size_usdc, rate).unwrap_or_default()
    }

    /// The executor the lane's arms call: `LeanExecutor4` when configured,
    /// else `LeanExecutor3`.
    pub fn executor(&self) -> Address {
        self.executor4.unwrap_or(self.executor3)
    }
}

/// A cycle, its trigger leg, and the tier.
pub type SizedKey = (RouteId, u8, u8);

/// One arm the fill can choose.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub key: SizedKey,
    /// The trigger pool, and whether the trigger's price rises.
    pub group: (Address, bool),
    /// The pool across from the trigger.
    pub other: Address,
    pub ev: f64,
    pub worst_wei: u128,
    /// R43: what the census values the arm's pair at: a spike tier's senders
    /// go to the highest. Nothing for a pair it does not target. R48/R49:
    /// split between its two legs by [`spike_rank`].
    pub rank: f64,
}

/// R43: the spike tiers' arms: for each tier, up to its senders
/// (`senders[k]` for tier `SPIKE_TIER_BASE + k`), the best ranked first, then
/// the most valuable, one for each trigger pool, direction and pool across
/// from it. Indices into `cands`, tier by tier.
///
/// A spike move happens a few times a day on a pair, so its measured chance
/// says little, and what orders these arms is where such trades have been:
/// the census's value of the pair. R48: one for each trigger *and partner*.
/// R43 kept one for each trigger, on the view that the first arm to trade on
/// a move takes it back. On a deep pool it does not: arbing a shallower
/// partner moves the partner. On 2026-11-14 at 02:28:34 UTC one swap on
/// Uniswap's WETH/USDC pool was followed by $2,913, $2,510 and $793 of
/// arbitrage against three other pools in the same block, and R43's rule had
/// let one route wait on that pool while the next two waited on their own
/// pools, which did not move. A second arm whose gap is gone costs nothing:
/// its trigger's predicate no longer holds, so it is never included.
pub fn fill_spike(cands: &[Candidate], senders: &[usize], budget_wei: u128) -> Vec<usize> {
    let mut chosen = Vec::new();
    let mut left = budget_wei;
    for (k, held) in senders.iter().enumerate() {
        let tier = SPIKE_TIER_BASE.saturating_add(u8::try_from(k).unwrap_or(u8::MAX));
        let mut order: Vec<usize> = (0..cands.len()).filter(|i| cands[*i].key.2 == tier && cands[*i].ev > 0.0).collect();
        order.sort_by(|a, b| cands[*b].rank.total_cmp(&cands[*a].rank).then(cands[*b].ev.total_cmp(&cands[*a].ev)).then(a.cmp(b)));
        let mut gaps: BTreeSet<((Address, bool), Address)> = BTreeSet::new();
        for i in order {
            if gaps.len() >= *held {
                break;
            }
            let gap = (cands[i].group, cands[i].other);
            if cands[i].worst_wei > left || gaps.contains(&gap) {
                continue;
            }
            gaps.insert(gap);
            left -= cands[i].worst_wei;
            chosen.push(i);
        }
    }
    chosen
}

/// R48: what a spike candidate's census rank is multiplied by when its
/// trigger is the shallower pool of its pair. Its predicates hold the other
/// pool where it was, so it fires only when its own pool moves first, and
/// in 2026-11-13..18's arbitrage of $50 or more on the census routes, where
/// both pools' depth was known, the shallower pool moved first in 11% of the
/// value ($1,382 of $12,987), the deeper in 89%.
pub const LAGGARD_RANK: f64 = 0.11;

/// R48: whether `trigger` is the deeper pool of its pair, a tie counting for
/// both: by in-range liquidity, or for a constant-product pool the same
/// quantity, the square root of its reserves' product. Both pools of a pair
/// trade the same two tokens, so the two compare.
pub fn leads(trigger: &PoolSnapshot, other: &PoolSnapshot) -> bool {
    depth(trigger) >= depth(other)
}

/// R49: what R48's depth rule counts for, in dollars of the census's
/// observed triggers, when a leg is ranked by its route's trigger split.
pub const TRIGGER_PRIOR_USD: f64 = 100.0;

/// R49: a spike candidate's rank, for the leg `leg` of a route worth
/// `route_usd`, whose trigger is the deeper pool when `leads`: the route's
/// value times the share of it the census saw start on that leg's pool, the
/// depth rule (R48's weight, 1 or [`LAGGARD_RANK`]) counting for
/// [`TRIGGER_PRIOR_USD`] of the observations. Without a split it is R48's
/// rank; with a large one, the route's value times the leg's share. Route #2
/// on 2026-11-20 is why: its $2,169 trade of the week began on the pool
/// R48's rule ranked second.
///
/// P1-2: a route of three pools splits its value over the three, in leg
/// order; their pools trade different pairs, so no depth rule ranks one under
/// another (`leads` is true for each).
pub fn spike_rank(route_usd: f64, trigger_usd: Option<&[f64]>, leg: usize, leads: bool) -> f64 {
    let prior = if leads { 1.0 } else { LAGGARD_RANK };
    let split = trigger_usd.unwrap_or(&[]);
    let seen = split.get(leg).copied().unwrap_or(0.0);
    route_usd * (seen + TRIGGER_PRIOR_USD * prior) / (split.iter().sum::<f64>() + TRIGGER_PRIOR_USD)
}

/// P1-2: the key a slot's trigger moves on in the statistics: its spread over
/// the pool across on two legs, the cycle's whole gap on more
/// ([`super::moves::Gap::of_cycle`]).
pub fn move_key(c: &Cycle, leg: usize) -> Address {
    if c.legs.len() == 2 {
        spread_key(c.legs[leg].pool, c.legs[1 - leg].pool)
    } else {
        gap_key(&c.legs.iter().map(|l| l.pool).collect::<Vec<_>>(), leg)
    }
}

/// P1-2: the steps a plan of `terms` on `c` may walk: `max_steps` on two
/// legs; on more, the most of them whose gas limit stays within
/// [`N_HOP_LIMIT`], the dearest pair's. `None` when not even one step does:
/// such a route is not armed.
pub fn steps_for(c: &Cycle, terms: &SizedTerms, gas: &SettlementGas, max_steps: u8) -> Option<u8> {
    if c.legs.len() == 2 {
        return Some(max_steps);
    }
    (1..=max_steps).rev().find(|s| SizedTerms { max_steps: *s, ..*terms }.gas_limit(c, gas) <= N_HOP_LIMIT)
}

/// P1-2: what a candidate's gap is told apart by in the spike fill: the pool
/// across from the trigger on two legs, the gap's own key on more.
fn across(c: &Cycle, leg: usize) -> Address {
    if c.legs.len() == 2 {
        c.legs[1 - leg].pool
    } else {
        move_key(c, leg)
    }
}

fn depth(p: &PoolSnapshot) -> f64 {
    let wide = |v: U256| v.0.iter().rev().fold(0.0, |acc, w| acc * 18_446_744_073_709_551_616.0 + *w as f64);
    match &p.reserves {
        Some(r) => (wide(r.reserve0) * wide(r.reserve1)).sqrt(),
        None => p.state.liquidity as f64,
    }
}

/// The greedy fill: indices of the chosen candidates, in the order chosen.
/// Each pick is the candidate with the greatest marginal value per unit of
/// what it holds (`1 / senders` of the senders, `worst_wei / budget_wei` of
/// the budget); only the group it was taken from is re-valued, by
/// `marginal(candidate, chosen in its group)`. It stops at no positive value,
/// or when senders or budget run out. Every arm holds a sender for one window,
/// so sender-time needs no term of its own. R43: a spike tier's candidate is
/// never chosen here, nor valued: its senders are [`fill_spike`]'s.
pub fn fill(
    cands: &[Candidate],
    senders: usize,
    budget_wei: u128,
    mut marginal: impl FnMut(&Candidate, &[usize]) -> f64,
) -> Vec<usize> {
    let mut value: Vec<f64> = cands.iter().map(|c| c.ev).collect();
    // How many of its group were chosen when each arm was last valued: its
    // own value to begin with, valued again only when it is about to be
    // chosen (R43.3). An arm is worth no more once another of its group is
    // armed, so a value from before a pick is at least what it is after: the
    // best by such values, once its own is current, is the best there is.
    // Valuing every arm of the group after every pick asked the same
    // question some twelve times as often, each time a trade replayed.
    let mut valued_at: Vec<usize> = vec![0; cands.len()];
    let mut picked: BTreeMap<(Address, bool), Vec<usize>> = BTreeMap::new();
    let mut chosen: Vec<usize> = Vec::new();
    let mut left = budget_wei;
    let density = |v: f64, c: &Candidate| v / (1.0 / senders.max(1) as f64 + c.worst_wei as f64 / budget_wei.max(1) as f64);
    while chosen.len() < senders {
        let best = (0..cands.len())
            .filter(|i| cands[*i].key.2 < SPIKE_TIER_BASE && !chosen.contains(i) && value[*i] > 0.0 && cands[*i].worst_wei <= left)
            .max_by(|a, b| density(value[*a], &cands[*a]).total_cmp(&density(value[*b], &cands[*b])).then(b.cmp(a)));
        let Some(i) = best else { break };
        let in_group = picked.entry(cands[i].group).or_default();
        if valued_at[i] != in_group.len() {
            // Valued before its group's last pick: again, and the choice again.
            value[i] = marginal(&cands[i], in_group);
            valued_at[i] = in_group.len();
            continue;
        }
        in_group.push(i);
        chosen.push(i);
        left -= cands[i].worst_wei;
    }
    chosen
}

/// A slot as last priced: the pools' versions, the band chosen, its points,
/// and the cap and lender its plans carry.
struct Priced {
    /// Each leg's pool's version, in leg order.
    seqs: Vec<u64>,
    at_ns: u64,
    points: Vec<SizedArmPoint>,
    terms: SizedTerms,
    lender: Lean2Lender,
    /// R43: each spike tier's own terms and lender, in the tiers' order: its
    /// size cap is not the slot's.
    spike: Vec<(SizedTerms, Lean2Lender)>,
}

impl Priced {
    /// The plan terms and lender `tier`'s arms carry.
    fn plan(&self, tier: u8) -> (&SizedTerms, Lean2Lender) {
        tier.checked_sub(SPIKE_TIER_BASE).and_then(|k| self.spike.get(usize::from(k))).map_or((&self.terms, self.lender), |(t, l)| (t, *l))
    }
}

struct Live {
    arm: Arm,
    fingerprint: String,
}

struct State {
    moves: MoveStats,
    priced: BTreeMap<(RouteId, u8), Priced>,
    live: BTreeMap<SizedKey, Live>,
    /// Each virtual sender's busy-until block; 0 is free.
    senders: Vec<u64>,
    next_arm_id: u64,
}

/// R43: what the census values a cycle's route at.
pub type RouteRank = Arc<dyn Fn(&Cycle) -> f64 + Send + Sync>;

/// R49: how much of a cycle's route's value the census saw start on each of
/// its pools, in the cycle's leg order; `None` without a split.
pub type TriggerSplit = Arc<dyn Fn(&Cycle) -> Option<Vec<f64>> + Send + Sync>;

pub struct SizedEngine {
    cycles: BTreeMap<RouteId, Cycle>,
    bids: RouteBids,
    rank: RouteRank,
    trigger_usd: TriggerSplit,
    contest: Option<Arc<ShareSample>>,
    bid_model: BidModel,
    /// P0-3: the validity pool's floor; no bid is sent under it.
    validity_floor: u128,
    settings: SizedSettings,
    unarmable: BTreeSet<Address>,
    /// P1-3: the start tokens of its cycles other than WETH and USDC, priced
    /// each pass at the book's rate ([`super::threshold::start_rates`]).
    other_starts: BTreeSet<Address>,
    state: Mutex<State>,
    arms: AtomicU64,
    renewals: AtomicU64,
    priced: AtomicU64,
    armable: AtomicU64,
    last_tick_us: AtomicU64,
    /// R43.3: the last pass's two parts: pricing its stale slots, and
    /// choosing among the candidates.
    last_price_us: AtomicU64,
    last_fill_us: AtomicU64,
}

impl SizedEngine {
    pub fn new(cycles: BTreeMap<RouteId, Cycle>, settings: SizedSettings, unarmable: BTreeSet<Address>) -> Self {
        let state = State {
            moves: MoveStats::new(settings.window_s * 1_000_000_000),
            priced: BTreeMap::new(),
            live: BTreeMap::new(),
            senders: vec![0; settings.max_senders],
            next_arm_id: 0,
        };
        let other_starts =
            cycles.values().map(|c| c.start).filter(|t| *t != crate::live::frontier::WETH && *t != apex_exec::lean2::USDC).collect();
        Self {
            cycles,
            other_starts,
            bids: Arc::new(|_, _| RouteWinners::default()),
            rank: Arc::new(|_| 0.0),
            trigger_usd: Arc::new(|_| None),
            contest: None,
            bid_model: BidModel::BestBid,
            validity_floor: 0,
            settings,
            unarmable,
            state: Mutex::new(state),
            arms: AtomicU64::new(0),
            renewals: AtomicU64::new(0),
            priced: AtomicU64::new(0),
            armable: AtomicU64::new(0),
            last_tick_us: AtomicU64::new(0),
            last_price_us: AtomicU64::new(0),
            last_fill_us: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub fn with_bids(mut self, bids: RouteBids) -> Self {
        self.bids = bids;
        self
    }

    /// R43: the census's value of each route, which orders the spike tiers'
    /// senders.
    #[must_use]
    pub fn with_rank(mut self, rank: RouteRank) -> Self {
        self.rank = rank;
        self
    }

    /// R49: where the census saw each route's trades start, which orders a
    /// spike tier's legs ([`spike_rank`]).
    #[must_use]
    pub fn with_trigger_usd(mut self, split: TriggerSplit) -> Self {
        self.trigger_usd = split;
        self
    }

    #[must_use]
    pub fn with_contest(mut self, contest: Option<Arc<ShareSample>>, model: BidModel) -> Self {
        self.contest = contest;
        self.bid_model = model;
        self
    }

    /// P0-3: the validity pool's floor (`armed.validity_floor_wei_per_gas`):
    /// a point's bid under it is lifted to it, and its threshold moves out to
    /// where that bid still pays at the band's adverse edge, or the point is
    /// not armed. A tier whose cap is under the floor arms nothing, which is
    /// said once here.
    #[must_use]
    pub fn with_validity_floor(mut self, floor_wei_per_gas: u128) -> Self {
        let s = &self.settings;
        if floor_wei_per_gas > s.max_priority_wei_per_gas {
            tracing::warn!(floor = floor_wei_per_gas, cap = s.max_priority_wei_per_gas, "armed sized: the ordinary tiers' cap is under the validity floor: they arm nothing");
        }
        for (k, t) in s.tiers.iter().enumerate() {
            if floor_wei_per_gas > t.cap_wei_per_gas {
                tracing::warn!(tier = k, floor = floor_wei_per_gas, cap = t.cap_wei_per_gas, "armed sized: a spike tier's cap is under the validity floor: it arms nothing");
            }
        }
        self.validity_floor = floor_wei_per_gas;
        self
    }

    /// The settings the engine was built with.
    pub fn settings_for_test(&self) -> &SizedSettings {
        &self.settings
    }

    pub fn restore_moves(&self, snapshot: &super::moves::MovesSnapshot) -> Result<usize, String> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).moves.restore(snapshot)
    }

    pub fn stats(&self) -> EngineStats {
        EngineStats {
            arms: self.arms.load(Relaxed),
            renewals: self.renewals.load(Relaxed),
            slots_priced: self.priced.load(Relaxed),
            slots_armable: self.armable.load(Relaxed),
            unarmable_pools: self.unarmable.len() as u64,
            last_tick_us: self.last_tick_us.load(Relaxed),
            last_price_us: self.last_price_us.load(Relaxed),
            last_fill_us: self.last_fill_us.load(Relaxed),
            ..EngineStats::default()
        }
    }

    /// The plan terms and lender for `c` sized up to `max`: that cap, or the
    /// largest holding when no lender holds it. `pools` are its two legs',
    /// and `trigger` the leg whose move fires the arm. P0-1: with
    /// `LeanExecutor4` configured, plan 4's ([`Self::terms4`]).
    #[allow(clippy::too_many_arguments)]
    fn terms_for(&self, c: &Cycle, trigger: usize, pools: &[Arc<PoolSnapshot>], px: &Pricing, l1_upper_wei: u128, max: U256) -> (SizedTerms, Lean2Lender) {
        let s = &self.settings;
        if s.executor4.is_some() {
            return (self.terms4(c, trigger, pools, px, l1_upper_wei, max), Lean2Lender::Morpho);
        }
        let (cap, lender, extra) = match px.lenders {
            Some(l) => match l.for_size(max) {
                Some(choice) => (max, choice, choice.extra_gas),
                None => {
                    let (held, choice) = [(l.morpho.unwrap_or_default(), crate::live::lenders::MORPHO), (l.balancer, crate::live::lenders::BALANCER)]
                        .into_iter()
                        .max_by_key(|(h, _)| *h)
                        .unwrap_or((U256::zero(), crate::live::lenders::MORPHO));
                    (held.min(max), choice, choice.extra_gas)
                }
            },
            None => (max, crate::live::lenders::MORPHO, 0),
        };
        let lender = if lender.id == crate::live::lenders::MORPHO_FLASH { Lean2Lender::Morpho } else { Lean2Lender::Balancer };
        let read: u64 = c.legs.iter().map(|l| SIZED.read.of(l.venue)).sum();
        // R51: and PoolManager's write of each v4 swap's protocol fee.
        let fee_writes = pools.iter().filter(|p| p.v4_protocol_fee_on()).count() as u64 * crate::live::gas::PROTOCOL_FEE_WRITE;
        // R60: and each native-ETH leg's unwrap or wrap.
        let wraps = pools.iter().filter(|p| p.spec.v4.is_some_and(|k| k.native)).count() as u64 * crate::live::gas::NATIVE_WRAP;
        let swap = c.legs.iter().map(|l| LEAN.hop.of(l.venue)).sum::<u64>() + extra + fee_writes + wraps;
        // The plan's L1 bound is twice the oracle's; the reservation's never
        // less than the configured bound (`worst`).
        let terms = SizedTerms {
            cap,
            rate: px.rate,
            overhead: u32::try_from(SIZED.overhead).unwrap_or(u32::MAX),
            swap_gas: u32::try_from(swap).unwrap_or(u32::MAX),
            l1_bound: u64::try_from(l1_upper_wei.saturating_mul(2).max(1)).unwrap_or(u64::MAX),
            min_net: s.min_net_wei,
            max_steps: s.max_steps,
            read_gas: read,
            plan4: None,
        };
        (terms, lender)
    }

    /// P0-1, P0-2: plan 4's terms for `c` sized up to `max`. No lender: hop
    /// 0's pool pays its output first, so the cap is `max` whatever a lender
    /// holds, and no lender's gas is paid. Priced with `LeanExecutor4`'s own
    /// model ([`SIZED4`], [`LEAN4`]), each hooked hop's swap as its block's
    /// first in the plan and the limit. P0-7: the model prices the trigger's
    /// hop [`HOOK_SAVING4`] less when its pool is under the hook: the
    /// backrun follows the trigger's swap in the block, the hook has cached
    /// the block's fee, and the executor takes the saving off its floor.
    /// Any other hooked hop is priced as the block's first: it may be.
    ///
    /// P1-2: on three or four hops, each venue's read, swap and fee writes
    /// summed, and the steps [`steps_for`] allows, which may be none: the
    /// terms then carry 0 steps, and the slot is not priced.
    ///
    /// P1-3: a cycle that starts in a token other than WETH and USDC pays its
    /// profit to a recipient that may hold none of it: its balance written
    /// from zero ([`ZERO_SLOT_PREMIUM`]), counted every time, as converting
    /// the profit may empty it again.
    fn terms4(&self, c: &Cycle, trigger: usize, pools: &[Arc<PoolSnapshot>], px: &Pricing, l1_upper_wei: u128, max: U256) -> SizedTerms {
        let s = &self.settings;
        let read: u64 = c.legs.iter().map(|l| SIZED4.read.of(l.venue)).sum();
        let fee_writes = pools.iter().filter(|p| p.v4_protocol_fee_on()).count() as u64 * crate::live::gas::PROTOCOL_FEE_WRITE;
        let wraps = pools.iter().filter(|p| p.spec.v4.is_some_and(|k| k.native)).count() as u64 * crate::live::gas::NATIVE_WRAP;
        let fresh = if c.start == crate::live::frontier::WETH || c.start == apex_exec::lean2::USDC { 0 } else { ZERO_SLOT_PREMIUM };
        let swap = c.legs.iter().map(|l| LEAN4.hop.of(l.venue)).sum::<u64>() + fee_writes + wraps + fresh;
        let terms = SizedTerms {
            cap: max,
            rate: px.rate,
            overhead: u32::try_from(SIZED4.overhead).unwrap_or(u32::MAX),
            swap_gas: u32::try_from(swap).unwrap_or(u32::MAX),
            l1_bound: u64::try_from(l1_upper_wei.saturating_mul(2).max(1)).unwrap_or(u64::MAX),
            min_net: s.min_net_wei,
            max_steps: s.max_steps,
            read_gas: read,
            plan4: Some(Plan4 {
                hook_saving: HOOK_SAVING4,
                step_gas: SIZED4.step,
                cached: u8::from(c.legs[trigger].venue == crate::live::inventory::Venue::SlipstreamHook),
            }),
        };
        SizedTerms { max_steps: steps_for(c, &terms, &px.gas, s.max_steps).unwrap_or(0), ..terms }
    }

    /// The band, of [`BAND_WIDTHS`] within the cap, with the best chance of a
    /// fire inside it: the move must reach a threshold the band's width
    /// raises, while the other pool stays inside it.
    ///
    /// P1-2: on more legs, while every other pool stays inside its band.
    fn band_for(&self, moves: &MoveStats, c: &Cycle, leg: usize, step_at_5: u32) -> u32 {
        let key = move_key(c, leg);
        let up = trigger_up(c, leg);
        BAND_WIDTHS
            .into_iter()
            .filter(|b| *b <= self.settings.band_cap_bps)
            .map(|b| {
                let fire = moves.p_at_least(key, up, step_at_5 + b - BAND_WIDTHS[0]);
                let stays: f64 = c
                    .legs
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != leg)
                    .map(|(_, o)| 1.0 - (moves.p_at_least(o.pool, true, b) + moves.p_at_least(o.pool, false, b)).min(1.0))
                    .product();
                (b, fire * stays)
            })
            .max_by(|x, y| x.1.total_cmp(&y.1).then(y.0.cmp(&x.0)))
            .map_or(BAND_WIDTHS[0], |(b, _)| b)
    }

    /// P1-3: `px` for `c`: WETH and USDC as R37 prices them
    /// ([`Pricing::for_cycle`]); a cycle in any other start token only on
    /// `LeanExecutor4`, at the book's rate for it this pass ([`Pricing::for_start`]).
    /// None for one without a rate, which is not priced.
    fn pricing(&self, c: &Cycle, px: &Pricing, rates: &StartRates) -> Option<Pricing> {
        match px.for_cycle(c) {
            Some(p) => Some(p),
            None if self.settings.executor4.is_some() => rates.get(&c.start).map(|r| px.for_start(*r)),
            None => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn price_slot(
        &self,
        c: &Cycle,
        leg: u8,
        snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>,
        px: &Pricing,
        rates: &StartRates,
        l1_upper_wei: u128,
        moves: &MoveStats,
    ) -> Option<Priced> {
        // P1-2: three hops or more trade only on `LeanExecutor4`.
        if c.legs.len() != 2 && self.settings.executor4.is_none() {
            return None;
        }
        let pair: Vec<Arc<PoolSnapshot>> = c.legs.iter().map(|l| snapshot.get(&l.pool).cloned()).collect::<Option<_>>()?;
        let pxc = self.pricing(c, px, rates)?;
        let (terms, lender) = self.terms_for(c, usize::from(leg), &pair, &pxc, l1_upper_wei, self.settings.max_size(c.start, pxc.rate));
        // P1-2: a longer route whose limit is over the dearest pair's at
        // every step count.
        if terms.max_steps == 0 {
            return None;
        }
        let route: Vec<Address> = c.legs.iter().map(|l| l.pool).collect();
        let winners = (self.bids)(c.start, &route);
        let inputs = BidInputs {
            winners: &winners.all,
            banded: Some(&winners),
            sample: self.contest.as_deref(),
            model: self.bid_model,
            floor_wei_per_gas: self.validity_floor,
        };
        let cap = self.settings.max_priority_wei_per_gas;
        let l = usize::from(leg);
        // P0-3: the band is chosen, and the spike tiers anchored, on the
        // ordinary points at the rules' own bids, as before the floor: a floor
        // that moves or removes an ordinary point moves no spike tier. The
        // ordinary points armed are then priced at the floor.
        let bare = BidInputs { floor_wei_per_gas: 0, ..inputs };
        let at5 = sized_points(c, &pair, l, &pxc, &terms, BAND_WIDTHS[0], self.settings.tier2_multiple, &bare, cap);
        let band = at5.first().map_or(BAND_WIDTHS[0], |p| self.band_for(moves, c, l, p.step));
        let anchors =
            if band == BAND_WIDTHS[0] { at5 } else { sized_points(c, &pair, l, &pxc, &terms, band, self.settings.tier2_multiple, &bare, cap) };
        let mut from = anchors.last().map(|p| p.step);
        let mut points = if inputs.floor_wei_per_gas == 0 {
            anchors
        } else {
            sized_points(c, &pair, l, &pxc, &terms, band, self.settings.tier2_multiple, &inputs, cap)
        };
        // R43: each spike tier past the points before it, on its own terms. A
        // slot no ordinary move pays has no spike arm either.
        let mut spike = Vec::with_capacity(self.settings.tiers.len());
        // R57.1: the trigger's move record, which a spike bid's expected net
        // is read against; the candidates' chance of a fire reads the same.
        let key = move_key(c, l);
        let up = trigger_up(c, l);
        let chance = |s: u32| moves.p_at_least(key, up, s);
        for (k, tier) in self.settings.tiers.iter().enumerate() {
            let max = tier.max_size(c.start, pxc.rate);
            let mut plan = self.terms_for(c, l, &pair, &pxc, l1_upper_wei, max);
            // R57.3: and its own steps; P1-2: on a longer route, as many as
            // its limit allows.
            plan.0.max_steps = steps_for(c, &plan.0, &pxc.gas, tier.max_steps).unwrap_or(0);
            if let Some(after) = from.filter(|_| plan.0.max_steps > 0) {
                let number = SPIKE_TIER_BASE.saturating_add(u8::try_from(k).unwrap_or(u8::MAX));
                if let Some(p) = spike_point(c, &pair, l, &pxc, &plan.0, band, number, tier, after, &inputs, &chance) {
                    from = Some(p.step);
                    points.push(p);
                }
            }
            spike.push(plan);
        }
        Some(Priced { seqs: pair.iter().map(|p| p.seq).collect(), at_ns: 0, points, terms, lender, spike })
    }

    /// One pass: observe moves, reprice stale slots, choose by marginal net,
    /// arm the chosen and renew the unchanged. `budget_left_wei` is what the
    /// day's budget has left for pending worst cases; `l1_upper_wei` the
    /// oracle's L1 fee bound for a plan's transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn tick(
        &self,
        snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>,
        head: u64,
        base_fee_wei: u128,
        px: &Pricing,
        now_ns: u64,
        budget_left_wei: u128,
        l1_upper_wei: u128,
    ) -> Vec<ArmedLine> {
        let started = std::time::Instant::now();
        let s = &self.settings;
        let window_ns = s.window_s * 1_000_000_000;
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let st = &mut *guard;
        for p in snapshot.values() {
            st.moves.observe(p.spec.pool, position(p), now_ns);
        }
        for c in self.cycles.values() {
            if let [l0, l1] = c.legs.as_slice() {
                let (Some(a), Some(b)) = (snapshot.get(&l0.pool), snapshot.get(&l1.pool)) else { continue };
                let (x, y) = (position(a), position(b));
                st.moves.observe(spread_key(a.spec.pool, b.spec.pool), x - y, now_ns);
                st.moves.observe(spread_key(b.spec.pool, a.spec.pool), y - x, now_ns);
                continue;
            }
            // P1-2: a longer cycle's gap, as each of its legs sees it.
            let legs: Vec<(Address, bool)> = c.legs.iter().map(|l| (l.pool, l.zero_for_one)).collect();
            for leg in 0..legs.len() {
                let Some(gap) = super::moves::Gap::of_cycle(&legs, leg) else { continue };
                if let Some(v) = gap.value(|p| snapshot.get(&p).map(|q| position(q))) {
                    st.moves.observe(gap.key, v, now_ns);
                }
            }
        }
        // No plan before the oracle's bound has been read: its floor would
        // leave the L1 fee out.
        if l1_upper_wei == 0 {
            return Vec::new();
        }
        // P1-3: the book's rate for each other start token, once a pass.
        let rates = super::threshold::start_rates(snapshot, &self.other_starts);

        // Reprice: the changed first, then the oldest, while the pass has time.
        let mut stale: Vec<((RouteId, u8), (bool, u64))> = Vec::new();
        for (id, c) in &self.cycles {
            if c.legs.iter().any(|l| self.unarmable.contains(&l.pool)) {
                continue;
            }
            let Some(seqs) = c.legs.iter().map(|l| snapshot.get(&l.pool).map(|p| p.seq)).collect::<Option<Vec<u64>>>() else { continue };
            for leg in 0..u8::try_from(c.legs.len()).unwrap_or(0) {
                let k = st.priced.get(&(*id, leg));
                let current = k.is_some_and(|k| k.seqs == seqs);
                let fresh = current && k.is_some_and(|k| now_ns < k.at_ns.saturating_add(window_ns));
                if !fresh {
                    stale.push(((*id, leg), (current, k.map_or(0, |k| k.at_ns))));
                }
            }
        }
        stale.sort_by_key(|(_, order)| *order);
        let work: Vec<(RouteId, u8)> = stale.into_iter().map(|(slot, _)| slot).collect();
        // On the pass's threads, while it has time; the first slot always, or
        // a book too slow for the time would never be priced at all.
        let next = std::sync::atomic::AtomicUsize::new(0);
        let moves = &st.moves;
        let price = || {
            let mut done = Vec::new();
            loop {
                let i = next.fetch_add(1, Relaxed);
                if i >= work.len() || (i > 0 && started.elapsed() >= s.reprice_for) {
                    return done;
                }
                let (id, leg) = work[i];
                if let Some(mut p) = self.price_slot(&self.cycles[&id], leg, snapshot, px, &rates, l1_upper_wei, moves) {
                    p.at_ns = now_ns;
                    done.push(((id, leg), p));
                }
            }
        };
        let threads = s.workers.clamp(1, work.len().max(1));
        let done: Vec<((RouteId, u8), Priced)> = if threads == 1 {
            price()
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..threads).map(|_| scope.spawn(price)).collect();
                // A thread that panicked loses its slots to the next pass.
                handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
            })
        };
        self.priced.fetch_add(done.len() as u64, Relaxed);
        st.priced.extend(done);
        let micros = |d: Duration| u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
        let priced_in = started.elapsed();
        self.last_price_us.store(micros(priced_in), Relaxed);
        self.armable.store(st.priced.values().filter(|p| !p.points.is_empty()).count() as u64, Relaxed);

        // Candidates: every point of every slot priced at this book.
        let mut cands: Vec<Candidate> = Vec::new();
        for ((id, leg), p) in &st.priced {
            let c = &self.cycles[id];
            let Some(pools) = c.legs.iter().map(|l| snapshot.get(&l.pool)).collect::<Option<Vec<_>>>() else { continue };
            if !p.seqs.iter().copied().eq(pools.iter().map(|q| q.seq)) {
                continue;
            }
            let l = usize::from(*leg);
            let (pool, other) = (c.legs[l].pool, across(c, l));
            let up = trigger_up(c, l);
            let key = move_key(c, l);
            let chance = |step: u32| st.moves.p_at_least(key, up, step).max(P_MOVE_FLOOR);
            // R48: a spike arm on the shallower pool of its pair ranks lower;
            // R49: unless the census saw the route's trades begin there. P1-2:
            // a longer cycle's pools trade different pairs: none is shallower.
            let leading = match pools.as_slice() {
                [a, b] => if l == 0 { leads(a, b) } else { leads(b, a) },
                _ => true,
            };
            let rank = spike_rank((self.rank)(c), (self.trigger_usd)(c).as_deref(), l, leading);
            for point in &p.points {
                cands.push(Candidate {
                    key: (*id, *leg, point.tier),
                    group: (pool, up),
                    other,
                    ev: self.value(point, p, base_fee_wei, &chance),
                    worst_wei: self.worst(c, point, p, &px.gas, base_fee_wei, l1_upper_wei),
                    rank,
                });
            }
        }
        // The set to hold this window: the arms already pending are in it, on
        // their own senders and reservations, so the fill counts them all.
        // R43: the spike tiers' senders first, on what the budget has; the
        // ordinary tiers then fill theirs on what is left of it.
        let senders = s.senders();
        let chosen = {
            let priced = &st.priced;
            let moves = &st.moves;
            let mut chosen = fill_spike(&cands, &s.tiers.iter().map(|t| t.senders).collect::<Vec<_>>(), budget_left_wei);
            let held: u128 = chosen.iter().map(|i| cands[*i].worst_wei).sum();
            // R43.1: and never more than `armed`'s own budget.
            let ordinary = budget_left_wei.saturating_sub(held).min(s.ordinary_budget_wei).max(1);
            chosen.extend(fill(&cands, senders.ordinary(), ordinary, |cand, in_group| {
                self.marginal(cand, in_group.iter().map(|i| &cands[*i]), priced, moves, snapshot, (px, &rates), base_fee_wei)
            }));
            chosen
        };

        self.last_fill_us.store(micros(started.elapsed().saturating_sub(priced_in)), Relaxed);
        for busy in &mut st.senders {
            if *busy <= head {
                *busy = 0;
            }
        }
        // P1-4: each sender's window ends on its own phase.
        let (window, slots) = (s.window_blocks(), st.senders.len());
        let mut out = Vec::new();
        for i in chosen {
            let key = cands[i].key;
            let (id, leg, tier) = key;
            let c = &self.cycles[&id];
            let Some(p) = st.priced.get(&(id, leg)) else { continue };
            let Some(point) = p.points.iter().find(|x| x.tier == tier) else { continue };
            // P0-1c: and the Aerodrome v2 fees the plan carries, which plan
            // 4's predicates hold it to: a renewal keeps an arm's predicates,
            // so a changed fee makes a new arm.
            let fees: String = c
                .legs
                .iter()
                .filter(|l| l.venue == crate::live::inventory::Venue::AerodromeV2)
                .filter_map(|l| snapshot.get(&l.pool))
                .map(|q| format!(":{}/{:?}", q.state.fee_ppm, q.custom_fee))
                .collect();
            let edges: String = point.edges.iter().map(|[lo, hi]| format!("{:#x}:{:#x}:", lo.state.sqrt_price_x96, hi.state.sqrt_price_x96)).collect();
            let fingerprint = format!("{}:{}:{edges}{}{fees}", point.tier, point.step, point.bid.sent.per_gas);
            if let Some(live) = st.live.get_mut(&key) {
                if live.fingerprint == fingerprint {
                    if live.arm.to_block <= head {
                        let deadline = now_ns / 1_000_000_000 + s.window_s + 1;
                        let (terms, lender) = p.plan(tier);
                        let Ok(call) = sized_call(c, snapshot, terms, s.executor(), s.chain_id, deadline, lender, &px.gas) else { continue };
                        let calldata = format!("0x{}", alloy_primitives::hex::encode(call.data()));
                        let to_block = window_end(head, usize::from(live.arm.sender_slot), slots, window);
                        live.arm.to_block = to_block;
                        live.arm.deadline = deadline;
                        live.arm.calldata.clone_from(&calldata);
                        live.arm.calldata_hash = format!("{:#x}", keccak256(call.data()));
                        st.senders[usize::from(live.arm.sender_slot)] = to_block;
                        self.renewals.fetch_add(1, Relaxed);
                        out.push(ArmedLine::Renew { arm_id: live.arm.arm_id, to_block, at_ns: now_ns, deadline: Some(deadline), calldata: Some(calldata) });
                    }
                    continue;
                }
                if live.arm.to_block > head {
                    continue;
                }
            }
            // R43: on one of its tier's own senders. A spike tier with none
            // free waits; the ordinary tiers, chosen after them, end the pass.
            let Some(sender) = senders.slots(tier).find(|i| st.senders.get(*i).is_some_and(|b| *b == 0)) else {
                if tier >= SPIKE_TIER_BASE {
                    continue;
                }
                break;
            };
            let to_block = window_end(head, sender, slots, window);
            let Some(arm) = self.arm(c, leg, point, p, snapshot, (head, to_block), base_fee_wei, (px, &rates), now_ns, sender, st.next_arm_id) else { continue };
            st.next_arm_id += 1;
            st.senders[sender] = to_block;
            // R42: the arm this sender carried is no longer the worker's, as in
            // R39's engine: 7,459 renewals of such arms on 2026-11-08.
            st.live.retain(|_, l| usize::from(l.arm.sender_slot) != sender);
            self.arms.fetch_add(1, Relaxed);
            out.push(ArmedLine::Arm(Box::new(arm.clone())));
            st.live.insert(key, Live { arm, fingerprint });
        }
        self.last_tick_us.store(u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX), Relaxed);
        out
    }

    /// A candidate's expected net, in wei: its net across the move, times its
    /// chance of winning, less what its `NoTrade`s and reverts are expected to
    /// cost.
    fn value(&self, point: &SizedArmPoint, p: &Priced, base_fee_wei: u128, chance: &impl Fn(u32) -> f64) -> f64 {
        let s = &self.settings;
        let terms = p.plan(point.tier).0;
        let won = point.bid.sent.p_win.max(P_WIN_FLOOR) * expected_net(&point.grid, chance);
        let price = (base_fee_wei + point.bid.sent.per_gas) as f64;
        let no_trade = terms.read_gas as f64 * price + terms.l1_bound as f64;
        let revert = (terms.read_gas + u64::from(terms.swap_gas)) as f64 * price + terms.l1_bound as f64;
        let (p_no_trade_ppm, p_revert_ppm) = s.rates_for(point.tier);
        let costs = f64::from(p_no_trade_ppm) / 1e6 * no_trade + f64::from(p_revert_ppm) / 1e6 * revert;
        won - chance(point.step) * costs
    }

    /// What the arm holds of the day's budget while it is pending
    /// ([`Reserve`]), at twice the base fee and its bid under its tier's cap:
    /// the live worker's own figure.
    fn worst(&self, c: &Cycle, point: &SizedArmPoint, p: &Priced, gas: &SettlementGas, base_fee_wei: u128, l1_upper_wei: u128) -> u128 {
        let s = &self.settings;
        let fee = base_fee_wei.saturating_mul(2).saturating_add(point.bid.sent.per_gas.min(s.cap_for(point.tier)));
        // R43.1: the reserve is the spike tiers' alone; an ordinary arm holds
        // its whole limit, as before them.
        // R44: a NoTrade's gas is the route's own: its two venues' reads.
        // R57: and the limit is the route's own.
        let terms = p.plan(point.tier).0;
        let limit = terms.gas_limit(c, gas);
        let gas = if point.tier >= SPIKE_TIER_BASE { s.reserve.gas(terms.read_gas, limit) } else { limit };
        u128::from(gas).saturating_mul(fee).saturating_add(s.l1_fee_bound_wei.max(l1_upper_wei.saturating_mul(2)))
    }

    /// What `cand` adds once `chosen` (its group's arms, in the order chosen)
    /// are armed. Its own tier 1 chosen: a tier 2 adds only the chance its
    /// higher bid wins and tier 1's would not. Another route chosen: replay
    /// that route's trade at its reference move on the book, and scale the
    /// candidate by what its net keeps there.
    #[allow(clippy::too_many_arguments)]
    fn marginal<'a>(
        &self,
        cand: &Candidate,
        chosen: impl Iterator<Item = &'a Candidate>,
        priced: &BTreeMap<(RouteId, u8), Priced>,
        moves: &MoveStats,
        snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>,
        (px, rates): (&Pricing, &StartRates),
        base_fee_wei: u128,
    ) -> f64 {
        let (id, leg, tier) = cand.key;
        let Some(p) = priced.get(&(id, leg)) else { return 0.0 };
        let Some(point) = p.points.iter().find(|x| x.tier == tier) else { return 0.0 };
        let c = &self.cycles[&id];
        let l = usize::from(leg);
        let pool = c.legs[l].pool;
        let up = trigger_up(c, l);
        let key = move_key(c, l);
        let chance = |step: u32| moves.p_at_least(key, up, step).max(P_MOVE_FLOOR);
        let mut ev = self.value(point, p, base_fee_wei, &chance);
        // The trigger, moved as far as the reference move takes it.
        let reference = point.step + TIER1_BID_STEPS;
        let Some(trigger) = snapshot.get(&pool).and_then(|t| t.triggered(super::threshold::move_of(t, up, reference))) else { return 0.0 };
        let mut after = trigger.clone();
        for prior in chosen {
            let (pid, pleg, ptier) = prior.key;
            if (pid, pleg) == (id, leg) {
                // Its own tier 1: only what the higher bid wins over it.
                if ptier < tier {
                    let one = p.points.iter().find(|x| x.tier == ptier).map_or(0.0, |x| x.bid.sent.p_win.max(P_WIN_FLOOR));
                    let two = point.bid.sent.p_win.max(P_WIN_FLOOR);
                    ev *= ((two - one) / two).max(0.0);
                }
                continue;
            }
            let pc = &self.cycles[&pid];
            let Some(pp) = priced.get(&(pid, pleg)) else { continue };
            let pl = usize::from(pleg);
            let Some(pxc) = self.pricing(pc, px, rates) else { continue };
            // The prior route's book, its trigger where the trades before it
            // left it.
            let shared = Arc::new(after.clone());
            let Some(book) = pc
                .legs
                .iter()
                .enumerate()
                .map(|(i, x)| if i == pl { Some((x.pool, Arc::clone(&shared))) } else { snapshot.get(&x.pool).map(|q| (x.pool, Arc::clone(q))) })
                .collect::<Option<BTreeMap<Address, Arc<PoolSnapshot>>>>()
            else {
                continue;
            };
            let price = U256::from(pxc.costs.wei_per_gas);
            if let SizedOutcome::Trade { size, mid, .. } = sized_trade(pc, &book, pp.plan(ptier).0, price, &pxc.gas) {
                // The trigger is the prior route's hop `pl`: its input there is
                // the size on hop 0, and what hop 0 returned on hop 1. P1-2:
                // on a longer route, what the hops before it returned.
                let input = match pl {
                    0 => Some(size),
                    1 => Some(mid),
                    _ => super::plan::hop_inputs(pc, &book, size, &pxc.gas).and_then(|ins| ins.get(pl).copied()),
                };
                if let Some(next) = input.and_then(|x| after.swapped(x, pc.legs[pl].zero_for_one)) {
                    after = next;
                }
            }
        }
        if ev <= 0.0 {
            return ev;
        }
        let alone = self.reference_net(c, l, &trigger, snapshot, (px, rates));
        let left = self.reference_net(c, l, &after, snapshot, (px, rates));
        if alone <= 0.0 {
            return 0.0;
        }
        ev * (left / alone).clamp(0.0, 1.0)
    }

    /// The gross `c` trades with its trigger at `trigger`, in wei.
    fn reference_net(
        &self,
        c: &Cycle,
        leg: usize,
        trigger: &PoolSnapshot,
        snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>,
        (px, rates): (&Pricing, &StartRates),
    ) -> f64 {
        let Some(pxc) = self.pricing(c, px, rates) else { return 0.0 };
        let trigger = Arc::new(trigger.clone());
        let Some(pools) = c
            .legs
            .iter()
            .enumerate()
            .map(|(i, l)| if i == leg { Some(Arc::clone(&trigger)) } else { snapshot.get(&l.pool).cloned() })
            .collect::<Option<Vec<Arc<PoolSnapshot>>>>()
        else {
            return 0.0;
        };
        let book: BTreeMap<Address, Arc<PoolSnapshot>> = c.legs.iter().map(|l| l.pool).zip(pools.iter().cloned()).collect();
        let (terms, _) = self.terms_for(c, leg, &pools, &pxc, 0, self.settings.max_size(c.start, pxc.rate));
        match sized_trade(c, &book, &terms, U256::from(pxc.costs.wei_per_gas), &pxc.gas) {
            SizedOutcome::Trade { gross, .. } => pxc.in_wei(gross).as_u128() as f64,
            SizedOutcome::NoTrade(_) => 0.0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn arm(
        &self,
        c: &Cycle,
        leg: u8,
        point: &SizedArmPoint,
        p: &Priced,
        snapshot: &BTreeMap<Address, Arc<PoolSnapshot>>,
        (head, to_block): (u64, u64),
        base_fee_wei: u128,
        (px, rates): (&Pricing, &StartRates),
        now_ns: u64,
        sender: usize,
        arm_id: u64,
    ) -> Option<Arm> {
        let s = &self.settings;
        let (terms, plan_lender) = p.plan(point.tier);
        let t = usize::from(leg);
        // In leg order; the trigger's first among them as the worker reads.
        let pools = c.legs.iter().map(|l| snapshot.get(&l.pool)).collect::<Option<Vec<_>>>()?;
        let trigger_pool = *pools.get(t)?;
        let others: Vec<usize> = (0..pools.len()).filter(|i| *i != t).collect();
        let mut predicates = predicate::trigger(trigger_pool, &point.trigger, trigger_up(c, t))?;
        // P0-6: the trigger's liquidity at the threshold, recorded on every
        // concentrated trigger and held to its floor where one is set.
        let trigger_liquidity = predicate::trigger_liquidity(trigger_pool, &point.trigger).map(|(address, slot, threshold)| {
            if let Some(bps) = s.trigger_liquidity_floor_bps {
                predicates.push(predicate::trigger_floor(address, slot, threshold, bps));
            }
            TriggerLiquidity {
                address: format!("{address:#x}"),
                slot: format!("{slot:#x}"),
                threshold: threshold.to_string(),
                floor_bps: s.trigger_liquidity_floor_bps,
            }
        });
        // R58: the other pool bounded on the side that closes the gap alone,
        // as `adverse_edge` prices it: the executor sizes at execution. P1-2:
        // each other pool of a longer cycle, as `adverse_pools` prices them.
        for (k, i) in others.iter().enumerate() {
            predicates.extend(predicate::adverse_band(pools[*i], point.edges.get(k)?, !trigger_up(c, *i), s.liquidity_floor_bps)?);
        }
        let deadline = now_ns / 1_000_000_000 + s.window_s + 1;
        let pxc = self.pricing(c, px, rates)?;
        let call = sized_call(c, snapshot, terms, s.executor(), s.chain_id, deadline, plan_lender, &px.gas).ok()?;
        let read_order: Vec<&Arc<PoolSnapshot>> = std::iter::once(t).chain(others.iter().copied()).map(|i| pools[i]).collect();
        let mut start_words: Vec<_> = read_order.iter().flat_map(|q| words_of(q)).collect();
        // P0-1c: plan 4 carries each Aerodrome v2 pool's fee, and the arm
        // holds only while the factory charges no more: a raised fee would
        // revert at the pool's k check. A pool whose word was not read is not
        // armed.
        if matches!(call.plan(), apex_exec::call::CallPlan::Lean4(_)) {
            for leg in c.legs.iter().filter(|l| l.venue == crate::live::inventory::Venue::AerodromeV2) {
                let pool = snapshot.get(&leg.pool)?;
                let (guard, words) = predicate::aerodrome_fee(leg.pool, pool.custom_fee?, pool.state.fee_ppm);
                predicates.extend(guard);
                start_words.extend(words);
            }
        }
        predicates.push(predicate::expiry(to_block));
        let lender = match call.plan() {
            // P0-1: hop 0's pool pays first; nothing is borrowed.
            apex_exec::call::CallPlan::Lean4(_) => "none",
            apex_exec::call::CallPlan::Lean3(plan) if plan.lender == Lean2Lender::PoolManager => "pool_manager",
            _ if plan_lender == Lean2Lender::Morpho => "morpho",
            _ => "balancer",
        };
        // The engine's prediction at the threshold: logged, never enforced.
        let mut at = snapshot.clone();
        at.insert(c.legs[t].pool, Arc::new(point.trigger.clone()));
        let price = U256::from(base_fee_wei.saturating_add(point.bid.sent.per_gas));
        let (size, gross) = match sized_trade(c, &at, terms, price, &pxc.gas) {
            SizedOutcome::Trade { size, gross, .. } => (size, gross),
            SizedOutcome::NoTrade(_) => (U256::zero(), U256::zero()),
        };
        let start_ticks = read_order.iter().filter(|q| q.reserves.is_none()).map(|q| (format!("{:#x}", q.spec.pool), q.state.tick)).collect();
        Some(Arm {
            arm_id,
            at_ns: now_ns,
            armed_block: head,
            to_block,
            route_hash: format!("{:#x}", c.commitment.route_hash),
            trigger_leg: leg,
            rung: point.tier,
            step: point.step,
            pools: c.legs.iter().map(|l| format!("{:#x}", l.pool)).collect(),
            venues: c.legs.iter().map(|l| format!("{:?}", l.venue)).collect(),
            predicates,
            start_words,
            start_ticks,
            size_wei: size.to_string(),
            mid: "0".into(),
            output_wei: size.saturating_add(gross).to_string(),
            // R43: in the start token's units, as the line's other amounts
            // are; the grid holds it in wei.
            surplus_wei: pxc.in_start(U256::from(point.grid[0].1.max(0.0) as u128)).to_string(),
            cost_wei: "0".into(),
            gas_expected: point.gas,
            gas_limit: terms.gas_limit(c, &px.gas),
            base_fee_wei: base_fee_wei.to_string(),
            other_wei: pxc.costs.other_wei.to_string(),
            deadline,
            calldata: format!("0x{}", alloy_primitives::hex::encode(call.data())),
            calldata_hash: format!("{:#x}", keccak256(call.data())),
            sender_slot: u16::try_from(sender).unwrap_or(u16::MAX),
            lender: lender.into(),
            bid_wei_per_gas: point.bid.sent.per_gas.to_string(),
            p_win: point.bid.sent.p_win,
            renewals: Vec::new(),
            start: (c.start != crate::live::frontier::WETH).then_some(c.start),
            executor: Some(s.executor()),
            start_per_eth: pxc.rate.map(|(num, den)| [num.to_string(), den.to_string()]),
            bid_model: Some(point.bid.choice.label()),
            alt_bid_wei_per_gas: point.bid.alt.map(|b| b.per_gas.to_string()),
            alt_p_win: point.bid.alt.map(|b| b.p_win),
            model_version: self.contest.as_ref().map(|x| x.model_version.clone()),
            start_at: pools
                .iter()
                .map(|q| StartAt { pool: format!("{:#x}", q.spec.pool), block: q.through.map_or(q.block, |x| x.0), log_index: q.through.map(|x| x.1) })
                .collect(),
            sized: Some(SizedLine {
                tier: point.tier,
                cap: terms.cap.to_string(),
                rate: terms.plan_rate().unwrap_or_default().to_string(),
                gas_overhead: terms.overhead,
                swap_gas: terms.swap_gas,
                l1_bound: terms.l1_bound,
                min_net: terms.min_net,
                max_steps: terms.max_steps,
                plan4: terms.plan4,
            }),
            trigger_liquidity,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::econ::RouteCosts;
    use crate::live::inventory::{PoolSpec, Venue};
    use alloy_primitives::address;
    use apex_math::cl_math::get_sqrt_ratio_at_tick;
    use apex_math::cl_state::ClPoolState;
    use apex_math::cl_swap::TickLadder;

    const USDC: Address = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
    const UNI: Address = address!("d0b53D9277642d899DF5C87A3966A349A798F224");
    const CAKE: Address = address!("72AB388E2E2F6FaceF59E3C3FA2C4E29011c2D38");
    const SLIP: Address = address!("dbc6998296caA1652A810dc8D3BaF4A8294330f1");
    const L: u128 = 1_400_000_000_000_000_000_000;

    fn pool(addr: Address, venue: Venue, liquidity: u128) -> PoolSnapshot {
        let tick = -197_350;
        PoolSnapshot {
            spec: PoolSpec { pool: addr, venue, token0: crate::live::frontier::WETH, token1: USDC, fee_ppm: 100, depth_usd: 5e6, v4: None },
            state: ClPoolState {
                sqrt_price_x96: get_sqrt_ratio_at_tick(tick).unwrap_or_default(),
                liquidity,
                tick,
                tick_spacing: 10,
                fee_ppm: 100,
                balance0: Some(U256::from(10u128.pow(24))),
                balance1: Some(U256::from(10u128.pow(16))),
            },
            ladder: TickLadder::new(vec![], tick - 30_000, tick + 30_000),
            decimals: (18, 6),
            factory: venue.factory(),
            code_hash: Default::default(),
            block: 100,
            last_log: None,
            through: None,
            dynamic_fee: None,
            seq: 1,
            reserves: None,
            custom_fee: None,
        }
    }

    /// Three pools on one pair, Slipstream's the deepest, and an engine over
    /// their cycles.
    fn fixture() -> (BTreeMap<Address, Arc<PoolSnapshot>>, SizedEngine, Pricing) {
        let snap: BTreeMap<Address, Arc<PoolSnapshot>> = [
            (UNI, pool(UNI, Venue::UniswapV3, L)),
            (CAKE, pool(CAKE, Venue::PancakeV3, L)),
            (SLIP, pool(SLIP, Venue::PancakeV3, L * 4)),
        ]
        .into_iter()
        .map(|(a, p)| (a, Arc::new(p)))
        .collect();
        let (_, cycles) = crate::live::frontier::build(apex_types::ids::ChainId(8453), crate::live::frontier::WETH, &snap);
        let settings = SizedSettings {
            max_senders: 64,
            window_s: 10,
            block_time_ms: 200,
            band_cap_bps: 5,
            liquidity_floor_bps: 9_800,
            trigger_liquidity_floor_bps: None,
            tier2_multiple: 10,
            executor3: Address::repeat_byte(0xe3),
            executor4: None,
            chain_id: 8453,
            max_size_wei: 10u128.pow(24),
            max_size_usdc: 12_000_000_000,
            max_priority_wei_per_gas: 20_000_000_000,
            min_net_wei: 1,
            max_steps: 8,
            p_no_trade_ppm: 0,
            p_revert_ppm: 0,
            measured: std::collections::BTreeMap::new(),
            reprice_for: Duration::MAX,
            workers: 1,
            l1_fee_bound_wei: 1_000_000_000_000,
            tiers: Vec::new(),
            reserve: Reserve::WorstCase,
            ordinary_budget_wei: u128::MAX,
        };
        let px = Pricing {
            costs: RouteCosts { other_wei: 0, wei_per_gas: 1 },
            gas: LEAN,
            lenders: None,
            margin_wei: U256::zero(),
            start_per_eth: None,
            rate: None,
            usdc_lenders: None,
            pool_manager: None,
        };
        (snap, SizedEngine::new(cycles, settings, BTreeSet::new()), px)
    }

    /// Before the oracle's L1 bound is read, a pass prices nothing.
    #[test]
    fn no_plan_without_the_l1_bound() {
        let (snap, e, px) = fixture();
        assert!(e.tick(&snap, 1_000, 1, &px, 1, u128::MAX / 4, 0).is_empty());
        assert!(e.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).priced.is_empty());
        e.tick(&snap, 1_000, 1, &px, 1, u128::MAX / 4, 1);
        assert!(!e.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).priced.is_empty());
    }

    /// P0-5: a tier group's measured `NoTrade` and revert rates are what its
    /// candidates are charged, in place of the priors; another group's
    /// measurement leaves them be.
    #[test]
    fn a_measured_rate_is_charged_in_place_of_the_prior() {
        use super::super::calibration::TierGroup;
        let (snap, mut e, px) = fixture();
        e.tick(&snap, 1_000, 1, &px, 1, u128::MAX / 4, 1);
        let values = |e: &SizedEngine| {
            let st = e.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let ((id, leg), p) = st.priced.iter().find(|(_, p)| !p.points.is_empty()).expect("a priced slot");
            let c = &e.cycles[id];
            let l = usize::from(*leg);
            let key = spread_key(c.legs[l].pool, c.legs[1 - l].pool);
            let chance = |s: u32| st.moves.p_at_least(key, trigger_up(c, l), s).max(P_MOVE_FLOOR);
            let point = &p.points[0];
            (point.tier, e.value(point, p, 1, &chance))
        };
        let (tier, prior) = values(&e);
        assert!(tier < SPIKE_TIER_BASE, "an ordinary tier's point");
        e.settings.measured = [(TierGroup::Spike(0), (1_000_000, 1_000_000))].into_iter().collect();
        assert_eq!(values(&e).1, prior, "another group's rates");
        e.settings.measured = [(TierGroup::Ordinary, (1_000_000, 0))].into_iter().collect();
        assert!(values(&e).1 < prior, "every fire a NoTrade: {} against {prior}", values(&e).1);
        assert_eq!(e.settings.rates_for(tier), (1_000_000, 0));
        assert_eq!(e.settings.rates_for(SPIKE_TIER_BASE), (0, 0), "unmeasured: the priors");
    }

    /// Two routes share the trigger, Uniswap's pool, in one direction: the
    /// first's trade, replayed on the book, moves it back, so the second is
    /// worth less with the first armed than alone, and more than nothing when
    /// its own pool is deeper.
    #[test]
    fn a_second_route_counts_only_what_the_first_leaves() {
        let (snap, e, px) = fixture();
        e.tick(&snap, 1_000, 1, &px, 1, u128::MAX / 4, 1);
        let st = e.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // The slots whose trigger is Uniswap's pool, in one direction, one per other pool.
        let mut by_other: BTreeMap<Address, Candidate> = BTreeMap::new();
        for ((id, leg), p) in &st.priced {
            let c = &e.cycles[id];
            let l = usize::from(*leg);
            if c.legs[l].pool != UNI || !trigger_up(c, l) {
                continue;
            }
            if let Some(point) = p.points.first() {
                let chance = |s: u32| st.moves.p_at_least(spread_key(UNI, c.legs[1 - l].pool), true, s).max(P_MOVE_FLOOR);
                let ev = e.value(point, p, 1, &chance);
                by_other.insert(c.legs[1 - l].pool, Candidate { key: (*id, *leg, 1), group: (UNI, true), other: c.legs[1 - l].pool, ev, worst_wei: 1, rank: 0.0 });
            }
        }
        let (Some(first), Some(second)) = (by_other.get(&CAKE).cloned(), by_other.get(&SLIP).cloned()) else {
            panic!("both routes priced: {:?}", by_other.keys().collect::<Vec<_>>())
        };
        let alone = e.marginal(&second, std::iter::empty(), &st.priced, &st.moves, &snap, (&px, &StartRates::new()), 1);
        let after = e.marginal(&second, std::iter::once(&first), &st.priced, &st.moves, &snap, (&px, &StartRates::new()), 1);
        assert!(alone > 0.0);
        assert!(after < alone, "{after} after the first against {alone} alone");
        assert!(after > 0.0, "a deeper second pool keeps some of the move");
    }
}
