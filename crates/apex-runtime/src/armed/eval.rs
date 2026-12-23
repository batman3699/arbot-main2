//! Judging an arm against what the chain did (R26): when its predicates first
//! held, which transaction turned them false again (the rival), where each
//! landed, and what each bid would have netted.
//!
//! The words are rebuilt exactly: a Swap carries its pool's post-swap price,
//! tick and liquidity, a Sync its reserves, and a Mint or Burn moves the
//! in-range liquidity by its amount when the pool's tick is inside its range.

use super::lines::{Arm, ArmedLine, Renewal};
use super::predicate::{liquidity_floor, liquidity_mask, Op, Predicate};
use ethers_core::types::U256;
use std::collections::BTreeMap;

/// The bid fractions swept, per mille.
pub const F_PERMILLE: [u32; 7] = [50, 100, 200, 300, 500, 700, 900];
/// P0-6: the floors on a sized arm's trigger liquidity swept, in bps of what
/// the engine priced its threshold with.
pub const TRIGGER_FLOORS_BPS: [u32; 6] = [5_000, 7_500, 9_000, 9_500, 9_800, 10_000];
/// Base's last flashblock index in a block; index 0 holds the block's system
/// transactions, so a block's first user flashblock is 1.
const LAST_INDEX: u32 = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Write {
    Set { address: String, slot: U256, value: U256 },
    Tick { address: String, tick: i32 },
    /// `pool` is whose tick the range is held against: the storage address
    /// for a v3 pool, the key address for a v4 one, whose words are all at
    /// PoolManager (R37).
    Liquidity { address: String, slot: U256, pool: String, lower: i32, upper: i32, delta: i128 },
}

/// One write, as the log it came from: its index in the block, and the pool
/// it is a write to (a v4 pool's key address, whose words are PoolManager's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Logged {
    pub log_index: u64,
    pub pool: String,
    pub write: Write,
}

/// One transaction's writes to the watched pools, in chain order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxEffect {
    pub block: u64,
    pub tx_index: u64,
    pub tx: String,
    pub writes: Vec<Logged>,
}

#[derive(Clone, Debug, Default)]
pub struct Words {
    /// Keyed by whole 256-bit slots: a v4 pool's are keccak hashes (R37).
    values: BTreeMap<(String, U256), U256>,
    ticks: BTreeMap<String, i32>,
}

fn parse_hex(s: &str) -> Option<U256> {
    U256::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}

fn parse_slot(s: &str) -> Option<U256> {
    parse_hex(s)
}

impl Words {
    pub fn from_arm(arm: &Arm) -> Option<Self> {
        let mut w = Self::default();
        for word in &arm.start_words {
            w.values.insert((word.address.clone(), parse_slot(&word.slot)?), parse_hex(&word.value)?);
        }
        w.ticks = arm.start_ticks.iter().cloned().collect();
        Some(w)
    }

    pub fn apply(&mut self, write: &Write) {
        match write {
            Write::Set { address, slot, value } => {
                self.values.insert((address.clone(), *slot), *value);
            }
            Write::Tick { address, tick } => {
                self.ticks.insert(address.clone(), *tick);
            }
            Write::Liquidity { address, slot, pool, lower, upper, delta } => {
                let in_range = self.ticks.get(pool).is_some_and(|t| lower <= t && t < upper);
                if in_range {
                    if let Some(v) = self.values.get_mut(&(address.clone(), *slot)) {
                        let d = U256::from(delta.unsigned_abs());
                        *v = if *delta >= 0 { v.saturating_add(d) } else { v.saturating_sub(d) };
                    }
                }
            }
        }
    }

    /// The word at `address`'s `slot`, as it now stands; `None` if never seen.
    pub fn word(&self, address: &str, slot: U256) -> Option<U256> {
        self.values.get(&(address.to_string(), slot)).copied()
    }

    /// Whether every predicate holds in `block`. A word never seen fails.
    pub fn holds(&self, predicates: &[Predicate], block: u64) -> bool {
        predicates.iter().all(|p| match p {
            Predicate::Storage { address, slot, mask, op, value } => {
                let (Some(slot), Some(want)) = (parse_slot(slot), parse_hex(value)) else { return false };
                let Some(word) = self.values.get(&(address.clone(), slot)) else { return false };
                let masked = match mask.as_deref().and_then(parse_hex) {
                    Some(m) => *word & m,
                    None => *word,
                };
                match op {
                    Op::AtLeast => masked >= want,
                    Op::AtMost => masked <= want,
                }
            }
            Predicate::BlockNumber { op, value } => {
                let want = parse_hex(value).map_or(0, |v| v.low_u64());
                match op {
                    Op::AtLeast => block >= want,
                    Op::AtMost => block <= want,
                }
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Point {
    pub block: u64,
    pub tx_index: u64,
    pub tx: String,
}

impl Point {
    fn of(e: &TxEffect) -> Self {
        Self { block: e.block, tx_index: e.tx_index, tx: e.tx.clone() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Judged {
    pub fire: Option<Point>,
    pub rival: Option<Point>,
    /// The trigger pool's predicates held, alone, after some transaction in
    /// the window. An arm that never fired then missed on its band.
    pub trigger_met: bool,
    /// R52: the write the arm's start words missed ([`stale_start`]): the arm
    /// was taken on a book the feed had stopped moving, and is not judged.
    pub stale: Option<Point>,
    /// P0-6: the trigger pool's liquidity at the fire, and where each floor
    /// would have put it ([`trigger_floors`]). None without a fire, or for
    /// an arm without its trigger's liquidity word.
    pub floors: Option<TriggerFloors>,
}

/// P0-6: a fired arm's trigger liquidity, and the floors of
/// [`TRIGGER_FLOORS_BPS`] on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerFloors {
    /// What the engine priced the threshold with, and what the word held
    /// after the fire.
    pub threshold: U256,
    pub at_fire: U256,
    /// By floor, in [`TRIGGER_FLOORS_BPS`]' order: the first transaction
    /// after which every predicate and the floor held. The fire itself where
    /// the floor held there; else a later one, where the arm would have fired
    /// instead, or none in its window.
    pub fires: Vec<Option<Point>>,
}

impl TriggerFloors {
    /// The floors of [`TRIGGER_FLOORS_BPS`] the fire at `fire` fell under,
    /// each with where the arm would have fired instead, if anywhere.
    pub fn removed<'a>(&'a self, fire: &'a Point) -> impl Iterator<Item = (u32, Option<&'a Point>)> + 'a {
        TRIGGER_FLOORS_BPS.iter().zip(&self.fires).filter(move |(_, at)| at.as_ref() != Some(fire)).map(|(&bps, at)| (bps, at.as_ref()))
    }
}

/// Each transaction of `effects` in the arm's window, after its writes: `each`
/// is handed the words as they then stand, and says whether to go on.
///
/// R41: a write the arm's start words already hold (at or before its pool's
/// `start_at`) is not applied again: a Mint or Burn moves liquidity by a
/// delta, so replaying it would count it twice.
fn replay(arm: &Arm, effects: &[TxEffect], mut each: impl FnMut(&Words, &TxEffect) -> bool) -> Option<()> {
    let mut words = Words::from_arm(arm)?;
    for e in effects.iter().filter(|e| e.block > arm.armed_block && e.block <= arm.to_block) {
        for w in &e.writes {
            if !arm.start_at.iter().any(|s| s.pool == w.pool && s.holds(e.block, w.log_index)) {
                words.apply(&w.write);
            }
        }
        if !each(&words, e) {
            break;
        }
    }
    Some(())
}

/// The fire point (the first transaction after which every predicate holds)
/// and the rival (the first after that which makes one false). `effects`
/// must hold every transaction that touched the arm's pools, in chain order.
/// Writes are replayed as [`replay`] does.
pub fn judge(arm: &Arm, effects: &[TxEffect]) -> Option<Judged> {
    let trigger_pool = arm.pools.get(usize::from(arm.trigger_leg))?;
    let trigger: Vec<Predicate> = arm
        .predicates
        .iter()
        .filter(|p| matches!(p, Predicate::Storage { address, .. } if address == trigger_pool))
        .cloned()
        .collect();
    let (mut fire, mut rival, mut trigger_met) = (None, None, false);
    replay(arm, effects, |words, e| {
        trigger_met |= words.holds(&trigger, e.block);
        match (&fire, words.holds(&arm.predicates, e.block)) {
            (None, true) => fire = Some(Point::of(e)),
            (Some(_), false) => {
                rival = Some(Point::of(e));
                return false;
            }
            _ => {}
        }
        true
    })?;
    let floors = fire.as_ref().and_then(|_| trigger_floors(arm, effects));
    Some(Judged { fire, rival, trigger_met, stale: None, floors })
}

/// P0-6: the arm's trigger liquidity at its fire, and the first transaction
/// after which its predicates and each floor of [`TRIGGER_FLOORS_BPS`] held,
/// read through its whole window: a floor the fire falls under can let a
/// later one through, after its rival too. `None` for an arm without its
/// trigger's liquidity word ([`Arm::trigger_liquidity`]), or that never fired.
pub fn trigger_floors(arm: &Arm, effects: &[TxEffect]) -> Option<TriggerFloors> {
    let t = arm.trigger_liquidity.as_ref()?;
    let (slot, threshold) = (parse_slot(&t.slot)?, t.threshold.parse::<u128>().ok()?);
    let floors: Vec<U256> = TRIGGER_FLOORS_BPS.iter().map(|&bps| liquidity_floor(threshold, bps)).collect();
    let mut at_fire = None;
    let mut fires: Vec<Option<Point>> = vec![None; floors.len()];
    replay(arm, effects, |words, e| {
        if !words.holds(&arm.predicates, e.block) {
            return true;
        }
        let Some(liquidity) = words.word(&t.address, slot).map(|w| w & liquidity_mask()) else { return false };
        at_fire.get_or_insert(liquidity);
        for (fire, floor) in fires.iter_mut().zip(&floors) {
            if fire.is_none() && liquidity >= *floor {
                *fire = Some(Point::of(e));
            }
        }
        fires.iter().any(Option::is_none)
    })?;
    Some(TriggerFloors { threshold: U256::from(threshold), at_fire: at_fire?, fires })
}

/// R52: the first write to one of the arm's pools that its start words do not
/// hold, from more than `check` blocks before the arm was taken to `slack`
/// blocks before it; `None` for an arm without start points (before R41).
///
/// [`judge`] starts from the start words and reads nothing before the arm, so
/// an arm taken on a frozen book is judged on prices the chain had left. On
/// 2026-11-27 the feed's socket on publicnode carried about 1% of the logs:
/// arm 23018's words were 7,992 blocks old, its other pool had left its band,
/// and it "fired" with nothing to trade while on chain its predicates never
/// held. `slack` spares the feed's own delay behind the head.
///
/// A burn of nothing (a fee poke) is not a write: it moves no word, and the
/// feed drops it, so the pool's start point never passes it (R52.1).
pub fn stale_start(arm: &Arm, effects: &[TxEffect], check: u64, slack: u64) -> Option<Point> {
    let (from, to) = (arm.armed_block.saturating_sub(check), arm.armed_block.saturating_sub(slack));
    effects.iter().filter(|e| from < e.block && e.block <= to).find_map(|e| {
        e.writes
            .iter()
            .filter(|w| !matches!(w.write, Write::Liquidity { delta: 0, .. }))
            .any(|w| arm.start_at.iter().any(|s| s.pool == w.pool && !s.holds(e.block, w.log_index)))
            .then(|| Point::of(e))
    })
}

/// R52: an arm whose start words missed a write is not judged ([`stale_start`]);
/// any other is, by [`judge`].
pub fn judge_or_stale(arm: &Arm, effects: &[TxEffect], check: u64, slack: u64) -> Option<Judged> {
    match stale_start(arm, effects, check, slack) {
        Some(at) => Some(Judged { fire: None, rival: None, trigger_met: false, stale: Some(at), floors: None }),
        None => judge(arm, effects),
    }
}

/// Arms with their renewals folded in: the window and its block bound extended.
/// `lines` are in the order written. An arm id is the engine's count since its
/// boot, so an arm line whose id an earlier arm holds is a later boot's arm:
/// the earlier stays its own arm, and the renewals after it are the later
/// one's. The same line read twice is one arm.
pub fn merge_renewals(lines: Vec<ArmedLine>) -> Vec<Arm> {
    let mut arms: BTreeMap<u64, Arm> = BTreeMap::new();
    let mut earlier: Vec<Arm> = Vec::new();
    for line in lines {
        match line {
            ArmedLine::Arm(a) => match arms.get(&a.arm_id) {
                Some(held) if held.at_ns == a.at_ns => {}
                _ => {
                    if let Some(old) = arms.insert(a.arm_id, *a) {
                        earlier.push(old);
                    }
                }
            },
            ArmedLine::Renew { arm_id, to_block, deadline, calldata, .. } => {
                if let Some(a) = arms.get_mut(&arm_id) {
                    if let (Some(deadline), Some(calldata)) = (deadline, calldata) {
                        a.renewals.push(Renewal { after_block: a.to_block, to_block, deadline, calldata });
                    }
                    a.to_block = a.to_block.max(to_block);
                    for p in &mut a.predicates {
                        if let Predicate::BlockNumber { value, .. } = p {
                            *value = format!("{:#x}", a.to_block);
                        }
                    }
                }
            }
        }
    }
    earlier.extend(arms.into_values());
    earlier
}

pub fn next_flashblock((block, index): (u64, u32)) -> (u64, u32) {
    if index >= LAST_INDEX {
        (block + 1, 1)
    } else {
        (block, index + 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Landing {
    /// We land in the trigger's flashblock.
    pub optimistic: bool,
    /// We land in the next one.
    pub pessimistic: bool,
}

/// Who lands first. Ours is the trigger's flashblock, or the next one when
/// the trigger `closes` its own: nothing follows a flashblock's last
/// transaction in it, so the contest moves on and is decided by priority fee
/// (live arm 3114, 2026-10-29). A rival in a later flashblock than ours
/// always loses; in ours, the higher priority fee wins.
pub fn landing(fire: (u64, u32), closes: bool, rival: Option<(u64, u32)>, bid: u128, rival_bid: u128) -> Landing {
    let Some(r) = rival else { return Landing { optimistic: true, pessimistic: true } };
    let ours = if closes { next_flashblock(fire) } else { fire };
    let at = |ours: (u64, u32)| if r < ours { false } else if r == ours { bid > rival_bid } else { true };
    Landing { optimistic: at(ours), pessimistic: at(next_flashblock(ours)) }
}

/// R41: who lands first where only whole blocks place the fire and the
/// rival: the ledger's gaps before Denim, and every fire under it. Ours is
/// the trigger's block, or the next when the trigger `closes` its own (it was
/// the block's last transaction); in ours the higher priority fee wins, a
/// rival before it wins, and one after it loses.
pub fn landing_in_blocks(fire_block: u64, closes: bool, rival_block: Option<u64>, bid: u128, rival_bid: u128) -> Landing {
    let Some(r) = rival_block else { return Landing { optimistic: true, pessimistic: true } };
    let ours = fire_block + u64::from(closes);
    let at = |ours: u64| if r < ours { false } else if r == ours { bid > rival_bid } else { true };
    Landing { optimistic: at(ours), pessimistic: at(ours + 1) }
}

/// R41: where a fire and its rival were placed: by the flashblock ledger, or
/// by whole blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Flashblocks { fire: (u64, u32), closes: bool, rival: Option<(u64, u32)> },
    Blocks { fire: u64, closes: bool, rival: Option<u64> },
}

/// R41: a bid's landing at `p`: our own send's rule when the rival was ours,
/// else the placement's.
pub fn land(p: &Placement, ours: bool, bid: u128, rival_bid: u128) -> Landing {
    if ours {
        return own_landing(bid, rival_bid);
    }
    match *p {
        Placement::Flashblocks { fire, closes, rival } => landing(fire, closes, rival, bid, rival_bid),
        Placement::Blocks { fire, closes, rival } => landing_in_blocks(fire, closes, rival, bid, rival_bid),
    }
}

/// R54: a bid's landing ([`land`]) where Base's validity pool holds only
/// bids at or above `floor`, in wei a gas. The pool is full and evicts the
/// lowest bid first, without a word to the sender: under the floor an arm is
/// gone before its trigger, and lands nowhere. Our own send that landed was
/// held at its bid, whatever the floor.
pub fn land_held(p: &Placement, ours: bool, bid: u128, rival_bid: u128, floor: u128) -> Landing {
    if !ours && bid < floor {
        return Landing { optimistic: false, pessimistic: false };
    }
    land(p, ours, bid, rival_bid)
}

/// The rival was our own send, landed at `sent_bid`: a bid at least as high
/// lands, and a lower one is not known to, so it counts as lost.
pub fn own_landing(bid: u128, sent_bid: u128) -> Landing {
    let won = bid >= sent_bid;
    Landing { optimistic: won, pessimistic: won }
}

/// `f` (per mille) of the surplus at the threshold, spread over the gas.
pub fn bid_wei_per_gas(surplus: U256, gas: u64, f_permille: u32) -> u128 {
    if gas == 0 {
        return 0;
    }
    (surplus * U256::from(f_permille) / U256::from(1_000u32) / U256::from(gas)).low_u128()
}

/// What a landed arm nets in the start token: gross less gas at base fee plus
/// bid, less the L1 and other costs.
pub fn net_wei(gross: U256, gas: u64, base_fee: u128, bid: u128, other_wei: u128) -> i128 {
    let fees = u128::from(gas).saturating_mul(base_fee.saturating_add(bid)).saturating_add(other_wei);
    (gross.low_u128() as i128).saturating_sub(fees as i128)
}
