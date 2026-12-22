//! P0-5: gate live on realised numbers, not projections
//! (`docs/audit/2026-12-01-apex-competitiveness-audit.md`). The evaluator
//! overstated live results 7 to 13 times twice, so the sized lane's senders,
//! and the priors its expected net is charged with, are held to what the
//! chain did.
//!
//! After each run, `apex armed-eval` counts the sized lane's judged arms by
//! tier group and UTC day ([`Calibration::count`]): every fire as it judged
//! the arm's own bid, and every fire of an arm armed-live sent, with what its
//! receipt said. It then derives, over the last `days` days
//! ([`Calibration::derive`]):
//! - each group's realised win rate, with one-sided [`CONFIDENCE`]
//!   Clopper-Pearson bounds, against the mean `p_win` its fires predicted;
//! - the gate ([`Gate`]): one sender until the lower bound is at least
//!   [`RATIO`] of the predicted, then the configuration's senders; none once
//!   the upper bound is under it;
//! - the `NoTrade` and revert rates per fire the engine charges: the live
//!   ones once [`MIN_RATE_FIRES`] live fires stand behind them, else the
//!   judged ones, else the configuration's prior;
//! - each sender-day's realised net, from the live ledger's landings;
//! - the gas the model priced each simulated or landed fire at, against the
//!   gas it used.
//!
//! `apex canary` reads the file at boot (the gate, the priors), and its sized
//! worker reads it every minute (the gate). The worker holds a group to what
//! its evidence allows now; the boot refuses only a count the evidence has
//! never allowed ([`Calibration::earned`]).

use super::lines::Arm;
use super::live_ledger::{dec, utc_day, LandedClass, LiveRecord};
use super::run::Verdict;
use super::sized::P_WIN_FLOOR;
use super::threshold::SPIKE_TIER_BASE;
use alloy_primitives::{Address, B256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Write as _};
use std::path::Path;

/// The calibration file's format.
pub const VERSION: u32 = 1;
/// The one-sided confidence of each bound on a realised rate.
pub const CONFIDENCE: f64 = 0.90;
/// The share of its predicted win rate a group must credibly reach for more
/// senders, and credibly miss to stop.
pub const RATIO: f64 = 0.5;
/// The fires a measured `NoTrade` or revert rate needs before the engine
/// charges it: a bucket under 30 rows is reported, not judged (R38).
pub const MIN_RATE_FIRES: u64 = 30;
/// The gas samples kept for each route and outcome: the newest.
pub const GAS_SAMPLES: usize = 256;
/// A send the engine made just before its arm's own stamp still counts as
/// that arm's: the two clocks are the process's, read moments apart.
const CLOCK_SLACK_MS: u64 = 1_000;
/// How long after a compaction its archive is read beside the ledger: the
/// sends compaction drops belong to arms the evaluator may not have judged.
pub const ARCHIVE_WINDOW_MS: u64 = 86_400_000;

/// The senders a gate is applied to: the ordinary tiers, 1 and 2, share the
/// lane's first senders and are gated together; each spike tier holds its
/// own (R43).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TierGroup {
    Ordinary,
    /// `armed.sized.tiers[k]`.
    Spike(u8),
}

impl TierGroup {
    /// The group an arm of `tier` is in.
    pub fn of(tier: u8) -> Self {
        tier.checked_sub(SPIKE_TIER_BASE).map_or(Self::Ordinary, Self::Spike)
    }

    /// Its key in the calibration file.
    pub fn key(self) -> String {
        match self {
            Self::Ordinary => "ordinary".into(),
            Self::Spike(k) => format!("tiers[{k}]"),
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        if key == "ordinary" {
            return Some(Self::Ordinary);
        }
        key.strip_prefix("tiers[")?.strip_suffix(']')?.parse().ok().map(Self::Spike)
    }

    /// The configuration's name for it, as a refusal names it.
    pub fn name(self) -> String {
        match self {
            Self::Ordinary => "armed.sized's ordinary tiers".into(),
            Self::Spike(k) => format!("armed.sized.tiers[{k}]"),
        }
    }

    /// The first tier in it.
    pub fn tier(self) -> u8 {
        match self {
            Self::Ordinary => 1,
            Self::Spike(k) => SPIKE_TIER_BASE.saturating_add(k),
        }
    }
}

/// One tier group's arms of one UTC day (the day each was armed), as counted.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DayCounts {
    /// Every fire, as the evaluator judged the arm's own bid: a win where it
    /// landed in the next flashblock and the mirror traded there; a
    /// `NoTrade` or revert where it landed in the trigger's own.
    pub fires: u64,
    /// The sum of the fires' `p_win`, each floored at [`P_WIN_FLOOR`].
    pub predicted: f64,
    pub judged_wins: u64,
    pub judged_no_trades: u64,
    pub judged_reverts: u64,
    /// The fires of arms armed-live sent: a fire as judged, or any landing,
    /// whose predicates must have held. A win is a landing that traded.
    pub live_fires: u64,
    pub live_predicted: f64,
    pub live_wins: u64,
    pub live_no_trades: u64,
    pub live_reverts: u64,
    /// Every landing of a sent arm, fired as judged or not, and their net.
    pub live_landings: u64,
    #[serde(with = "dec")]
    pub live_net_wei: i128,
}

impl DayCounts {
    fn add(&mut self, o: &Self) {
        self.fires += o.fires;
        self.predicted += o.predicted;
        self.judged_wins += o.judged_wins;
        self.judged_no_trades += o.judged_no_trades;
        self.judged_reverts += o.judged_reverts;
        self.live_fires += o.live_fires;
        self.live_predicted += o.live_predicted;
        self.live_wins += o.live_wins;
        self.live_no_trades += o.live_no_trades;
        self.live_reverts += o.live_reverts;
        self.live_landings += o.live_landings;
        self.live_net_wei = self.live_net_wei.saturating_add(o.live_net_wei);
    }
}

/// A group's fires over the window, and what they say of its win rate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub fires: u64,
    pub wins: u64,
    pub no_trades: u64,
    pub reverts: u64,
    /// The mean chance of winning its fires predicted.
    pub predicted: f64,
    /// `wins / fires`; 0 with no fires.
    pub realised: f64,
    /// One-sided [`CONFIDENCE`] Clopper-Pearson bounds on the realised rate.
    pub lower: f64,
    pub upper: f64,
}

impl Evidence {
    pub fn of(fires: u64, wins: u64, no_trades: u64, reverts: u64, predicted_sum: f64) -> Self {
        let (lower, upper) = binomial_bounds(wins, fires, CONFIDENCE);
        let per = |x: f64| if fires == 0 { 0.0 } else { x / fires as f64 };
        Self { fires, wins, no_trades, reverts, predicted: per(predicted_sum), realised: per(wins as f64), lower, upper }
    }
}

/// What a group's live evidence allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    /// No live fire yet: one sender, to find out.
    NoEvidence,
    /// The bounds straddle [`RATIO`] of the predicted: one sender, as before.
    Hold,
    /// The lower bound has reached it: the configuration's senders.
    Grow,
    /// The upper bound is under it: the model overstates this group's wins,
    /// and it sends nothing.
    Stop,
}

impl Gate {
    pub fn of(live: &Evidence) -> Self {
        if live.fires == 0 {
            return Self::NoEvidence;
        }
        let bar = RATIO * live.predicted;
        if live.upper < bar {
            Self::Stop
        } else if live.lower >= bar {
            Self::Grow
        } else {
            Self::Hold
        }
    }

    /// The most senders it lets the group send from; `None`, as many as the
    /// configuration gives it.
    pub const fn allowed(self) -> Option<usize> {
        match self {
            Self::NoEvidence | Self::Hold => Some(1),
            Self::Grow => None,
            Self::Stop => Some(0),
        }
    }
}

/// One tier group's calibration over the window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupCalibration {
    /// [`TierGroup::key`].
    pub group: String,
    /// What armed-live's sends did: what the gate reads.
    pub live: Evidence,
    /// Every fire as the evaluator judged it: its own calibration.
    pub judged: Evidence,
    pub gate: Gate,
    /// [`Gate::allowed`].
    pub allowed_senders: Option<usize>,
    /// The `NoTrade` and revert rates per fire the engine charges; `None`
    /// leaves the configuration's priors.
    pub no_trade_ppm: Option<u32>,
    pub revert_ppm: Option<u32>,
    /// Where they were measured: `live`, `judged`, or `prior` (not measured).
    pub rates_from: String,
    pub live_landings: u64,
    /// What the group's landings netted, after their gas.
    #[serde(with = "dec")]
    pub live_net_wei: i128,
}

impl GroupCalibration {
    fn of(group: TierGroup, c: &DayCounts) -> Self {
        let live = Evidence::of(c.live_fires, c.live_wins, c.live_no_trades, c.live_reverts, c.live_predicted);
        let judged = Evidence::of(c.fires, c.judged_wins, c.judged_no_trades, c.judged_reverts, c.predicted);
        let gate = Gate::of(&live);
        let (rated, from) = if live.fires >= MIN_RATE_FIRES {
            (Some(live), "live")
        } else if judged.fires >= MIN_RATE_FIRES {
            (Some(judged), "judged")
        } else {
            (None, "prior")
        };
        Self {
            group: group.key(),
            live,
            judged,
            gate,
            allowed_senders: gate.allowed(),
            no_trade_ppm: rated.map(|e| ppm(e.no_trades, e.fires)),
            revert_ppm: rated.map(|e| ppm(e.reverts, e.fires)),
            rates_from: from.into(),
            live_landings: c.live_landings,
            live_net_wei: c.live_net_wei,
        }
    }
}

/// `k` in `n`, in parts per million, rounded.
fn ppm(k: u64, n: u64) -> u32 {
    if n == 0 {
        return 0;
    }
    let v = (u128::from(k.min(n)) * 1_000_000 + u128::from(n) / 2) / u128::from(n);
    u32::try_from(v).unwrap_or(1_000_000)
}

/// One sender's UTC day of landings: what the chain paid, not a projection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderDay {
    pub day: String,
    pub sender: Address,
    pub landings: u64,
    pub traded: u64,
    pub no_trades: u64,
    pub reverts: u64,
    /// What its landings netted after their gas: the live ledger's figures.
    #[serde(with = "dec")]
    pub net_wei: i128,
    #[serde(with = "dec")]
    pub cost_wei: u128,
    /// Worst cases counted spent at nonces whose outcome is unknown.
    #[serde(with = "dec")]
    pub abandoned_wei: u128,
}

/// Where a gas figure was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GasSource {
    /// The evaluator's `eth_simulateV1` of the fire.
    Simulation,
    /// The landing's receipt.
    Receipt,
}

/// The model's gas for what a fire did, and the gas it used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GasPair {
    pub model: u64,
    pub used: u64,
    pub source: GasSource,
    pub at_ms: u64,
}

/// A route and outcome's gas, used over modelled.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GasFit {
    pub key: String,
    pub n: usize,
    pub simulated: usize,
    pub landed: usize,
    pub median: f64,
    pub p10: f64,
    pub p90: f64,
}

impl GasFit {
    fn of(key: &str, pairs: &VecDeque<GasPair>) -> Self {
        let mut ratios: Vec<f64> = pairs.iter().filter(|p| p.model > 0).map(|p| p.used as f64 / p.model as f64).collect();
        ratios.sort_by(f64::total_cmp);
        let at = |q: f64| {
            if ratios.is_empty() {
                return 0.0;
            }
            let i = ((ratios.len() - 1) as f64 * q).round() as usize;
            ratios[i.min(ratios.len() - 1)]
        };
        Self {
            key: key.to_string(),
            n: ratios.len(),
            simulated: pairs.iter().filter(|p| p.source == GasSource::Simulation).count(),
            landed: pairs.iter().filter(|p| p.source == GasSource::Receipt).count(),
            median: at(0.5),
            p10: at(0.1),
            p90: at(0.9),
        }
    }
}

/// The gas samples' key: the executor's plan, the route's venues in leg
/// order (P1-2: three or four on a longer route), and whether the fire
/// traded.
pub fn gas_key(arm: &Arm, traded: bool) -> String {
    let plan = if arm.plan4().is_some() { 4 } else { 3 };
    format!("plan{plan} {} {}", arm.venues.join("/"), if traded { "trade" } else { "no_trade" })
}

/// One send armed-live recorded for an arm.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Send {
    pools: Vec<Address>,
    at_ms: u64,
    to_block: u64,
    tx: B256,
}

/// A landing, as the live ledger recorded it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveLanding {
    pub class: Option<LandedClass>,
    pub net_wei: i128,
    pub gas_used: Option<u64>,
}

/// What armed-live did with one arm: it sent it, and perhaps it landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveArm {
    pub landing: Option<LiveLanding>,
}

/// The sized lane's live ledger, read for its sends and landings.
#[derive(Clone, Debug, Default)]
pub struct LiveView {
    sends: BTreeMap<u64, Vec<Send>>,
    refused: BTreeSet<B256>,
    landed: BTreeMap<B256, LiveLanding>,
}

impl LiveView {
    /// From the ledger's records, in any order and with repeats: an archive
    /// and the compacted ledger after it hold some of the same.
    pub fn of<'a>(records: impl IntoIterator<Item = &'a LiveRecord>) -> Self {
        let mut view = Self::default();
        for r in records {
            match r {
                LiveRecord::Submitting { arm_id, pools, at_ms, to_block, tx, .. } => {
                    view.sends.entry(*arm_id).or_default().push(Send { pools: pools.clone(), at_ms: *at_ms, to_block: *to_block, tx: *tx });
                }
                LiveRecord::Answered { tx, accepted: Some(false), .. } => {
                    view.refused.insert(*tx);
                }
                LiveRecord::Landed { tx, class, net_wei, gas_used, .. } => {
                    view.landed.insert(*tx, LiveLanding { class: *class, net_wei: *net_wei, gas_used: *gas_used });
                }
                _ => {}
            }
        }
        view
    }

    /// What armed-live did with `arm` (its renewals folded in): `None` when
    /// it sent nothing the sequencer may have taken. An arm ID is the
    /// engine's count since its boot, and a restart begins it again, so a
    /// send is the arm's only on its pools, sent no earlier than the arm was
    /// made and bound within its window; a landing only by a hash it sent.
    pub fn of_arm(&self, arm: &Arm) -> Option<LiveArm> {
        let pools: Vec<Address> = arm.pools.iter().map(|p| p.parse().ok()).collect::<Option<_>>()?;
        let from_ms = (arm.at_ns / 1_000_000).saturating_sub(CLOCK_SLACK_MS);
        let mine: Vec<&Send> = self
            .sends
            .get(&arm.arm_id)?
            .iter()
            .filter(|s| s.pools == pools && s.at_ms >= from_ms && s.to_block > arm.armed_block && s.to_block <= arm.to_block)
            .collect();
        let landing = mine.iter().find_map(|s| self.landed.get(&s.tx).copied());
        let sent = landing.is_some() || mine.iter().any(|s| !self.refused.contains(&s.tx));
        sent.then_some(LiveArm { landing })
    }
}

/// One arm the evaluator judged, with what armed-live did with it.
pub struct Judged<'a> {
    pub arm: &'a Arm,
    pub verdict: &'a Verdict,
    pub live: Option<LiveArm>,
}

/// The sized lane's calibration: the counts it is derived from, and what
/// they say.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Calibration {
    pub version: u32,
    /// When it was last derived.
    pub at_ms: u64,
    /// The sized lane's evaluator cursor its counts run through: a run's arms
    /// are counted once.
    pub through_cursor: u64,
    /// The live ledger the evaluator read armed-live's sends from: a worker
    /// that writes another takes the file as no evidence
    /// ([`Self::about`]). Absent: none was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_ledger: Option<std::path::PathBuf>,
    pub window_days: u32,
    pub groups: Vec<GroupCalibration>,
    pub sender_days: Vec<SenderDay>,
    pub gas_fit: Vec<GasFit>,
    /// By UTC day, then [`TierGroup::key`].
    pub days: BTreeMap<String, BTreeMap<String, DayCounts>>,
    /// By [`gas_key`]: the newest [`GAS_SAMPLES`].
    pub gas: BTreeMap<String, VecDeque<GasPair>>,
    /// By [`TierGroup::key`]: when the group's gate first read
    /// [`Gate::Grow`] in the evidence it still has. Its live evidence aging
    /// out clears it: a stopped group sends again from one sender, and the
    /// boot holds it to one, once its stop has aged out.
    #[serde(default)]
    pub grown: BTreeMap<String, u64>,
}

impl Calibration {
    /// Count one run's judged arms; a fixed-size arm, or one taken on a
    /// frozen book (R52), is not counted.
    pub fn count(&mut self, judged: &[Judged<'_>], now_ms: u64) {
        for j in judged {
            let Some(sized) = j.arm.sized.as_ref() else { continue };
            let v = j.verdict;
            if v.stale_start.is_some() {
                continue;
            }
            let p = j.arm.p_win.max(P_WIN_FLOOR);
            let outcome = v.sized.as_ref().map(|s| s.outcome.as_str());
            let exits = outcome.is_some_and(|o| o.starts_with("early_exit"));
            let traded = outcome.is_some() && !exits;
            let reverts = v.quote_error.as_deref().is_some_and(|e| e.contains("revert"));
            let fired = v.fired && !v.shadowed;
            let day = utc_day(j.arm.at_ns / 1_000_000);
            let c = self.days.entry(day).or_default().entry(TierGroup::of(sized.tier).key()).or_default();
            if fired {
                c.fires += 1;
                c.predicted += p;
                if let Some(own) = &v.own {
                    c.judged_wins += u64::from(own.landing.pessimistic && traded);
                    c.judged_no_trades += u64::from(own.landing.optimistic && exits);
                    c.judged_reverts += u64::from(own.landing.optimistic && reverts);
                }
            }
            if let Some(live) = j.live {
                if fired || live.landing.is_some() {
                    c.live_fires += 1;
                    c.live_predicted += p;
                    match live.landing.and_then(|l| l.class) {
                        Some(LandedClass::Traded | LandedClass::Capped | LandedClass::Truncated) => c.live_wins += 1,
                        Some(LandedClass::EarlyExit) => c.live_no_trades += 1,
                        Some(LandedClass::Reverted) => c.live_reverts += 1,
                        None => {}
                    }
                }
                if let Some(l) = live.landing {
                    c.live_landings += 1;
                    c.live_net_wei = c.live_net_wei.saturating_add(l.net_wei);
                }
            }
            self.sample_gas(j, now_ms);
        }
    }

    /// The fire's gas pairs: the simulation's where it did what the mirror
    /// did (and traded to the wei, if it traded), and the receipt's.
    fn sample_gas(&mut self, j: &Judged<'_>, now_ms: u64) {
        let Some(s) = j.verdict.sized.as_ref() else { return };
        let exits = s.outcome.starts_with("early_exit");
        let mut push = |traded: bool, model: u64, used: u64, source: GasSource| {
            if model == 0 || used == 0 {
                return;
            }
            let samples = self.gas.entry(gas_key(j.arm, traded)).or_default();
            samples.push_back(GasPair { model, used, source, at_ms: now_ms });
            while samples.len() > GAS_SAMPLES {
                samples.pop_front();
            }
        };
        if let (Some(sim), Some(model)) = (&j.verdict.sim, s.model_gas) {
            let sim_traded = sim.gross_wei.is_some();
            if sim.ok && sim_traded != exits && (exits || sim.agrees) {
                push(!exits, model, sim.gas_used, GasSource::Simulation);
            }
        }
        if let Some(LiveLanding { class: Some(class), gas_used: Some(used), .. }) = j.live.and_then(|l| l.landing) {
            match class {
                LandedClass::EarlyExit => push(false, j.arm.no_trade_gas(), used, GasSource::Receipt),
                LandedClass::Traded | LandedClass::Capped | LandedClass::Truncated if !exits => {
                    if let Some(model) = s.model_gas {
                        push(true, model, used, GasSource::Receipt);
                    }
                }
                _ => {}
            }
        }
    }

    /// Drop what is older than `days` UTC days, and derive the groups, the
    /// gas fits and the sender-days (from `records`, the live ledger's: it
    /// keeps every landing through its compactions) as of `now_ms`.
    pub fn derive(&mut self, now_ms: u64, days: u32, records: &[LiveRecord]) {
        self.version = VERSION;
        self.at_ms = now_ms;
        self.window_days = days;
        let span_ms = u64::from(days.max(1) - 1) * 86_400_000;
        let first = utc_day(now_ms.saturating_sub(span_ms));
        let oldest_ms = now_ms.saturating_sub(span_ms + 86_400_000);
        self.days.retain(|d, _| *d >= first);
        for samples in self.gas.values_mut() {
            samples.retain(|p| p.at_ms >= oldest_ms);
        }
        self.gas.retain(|_, s| !s.is_empty());
        let mut sums: BTreeMap<TierGroup, DayCounts> = BTreeMap::new();
        for day in self.days.values() {
            for (key, c) in day {
                if let Some(group) = TierGroup::from_key(key) {
                    sums.entry(group).or_default().add(c);
                }
            }
        }
        self.groups = sums.iter().map(|(g, c)| GroupCalibration::of(*g, c)).collect();
        let groups = &self.groups;
        self.grown.retain(|key, _| groups.iter().any(|g| g.group == *key && g.gate != Gate::NoEvidence));
        for g in groups.iter().filter(|g| g.gate == Gate::Grow) {
            self.grown.entry(g.group.clone()).or_insert(now_ms);
        }
        self.gas_fit = self.gas.iter().map(|(k, v)| GasFit::of(k, v)).collect();
        self.sender_days = sender_days(records, &first);
    }

    /// Whether its live evidence is the sends of the worker that writes
    /// `ledger`: the evaluator's configuration names that ledger, or none.
    pub fn about(&self, ledger: &Path) -> bool {
        self.live_ledger.as_deref().is_none_or(|l| l == ledger)
    }

    /// The group's calibration, if it has any.
    pub fn group(&self, group: TierGroup) -> Option<&GroupCalibration> {
        let key = group.key();
        self.groups.iter().find(|g| g.group == key)
    }

    /// The most senders `group` may send from: one with no evidence, and at
    /// most one when the file is older than `max_age_ms` at `now_ms` (its
    /// evaluator has stopped). `None`: as many as configured.
    pub fn allowed(&self, group: TierGroup, now_ms: u64, max_age_ms: u64) -> Option<usize> {
        self.allowed_with(group, now_ms, max_age_ms, 0)
    }

    /// [`Self::allowed`] under a bootstrap of `bootstrap_fires` live fires
    /// (`armed.sized.calibration.bootstrap_fires`; 0 is none): a group whose
    /// gate reads [`Gate::NoEvidence`] or [`Gate::Hold`] on fewer live fires
    /// than that sends from every sender it is configured, so a funded pilot
    /// gathers its evidence at its full width. [`Gate::Stop`] still stops it,
    /// and a stale file still holds it to one: the evaluator has stopped.
    pub fn allowed_with(&self, group: TierGroup, now_ms: u64, max_age_ms: u64, bootstrap_fires: u64) -> Option<usize> {
        let allowed = if self.bootstrapping(group, bootstrap_fires) {
            None
        } else {
            self.group(group).map_or(Gate::NoEvidence.allowed(), |g| g.allowed_senders)
        };
        if now_ms.saturating_sub(self.at_ms) > max_age_ms {
            return Some(allowed.map_or(1, |n| n.min(1)));
        }
        allowed
    }

    /// Whether `group`'s evidence has allowed it more than one sender: its
    /// gate reads [`Gate::Grow`], or did in the evidence it still has. The
    /// boot refuses more than one sender for a group that has not earned
    /// them. Once earned, the worker's gate alone holds the group to what its
    /// evidence allows now, one sender or none: a group that falls back does
    /// not stop the next boot, the daily restart, of a process R39's lane
    /// shares.
    /// Whether `group` is inside its bootstrap: its gate is not
    /// [`Gate::Stop`] or [`Gate::Grow`], and it has fewer live fires than
    /// `bootstrap_fires` (never, at 0).
    pub fn bootstrapping(&self, group: TierGroup, bootstrap_fires: u64) -> bool {
        let (gate, fires) = self.group(group).map_or((Gate::NoEvidence, 0), |g| (g.gate, g.live.fires));
        bootstrap_fires > 0 && fires < bootstrap_fires && matches!(gate, Gate::NoEvidence | Gate::Hold)
    }

    pub fn earned(&self, group: TierGroup) -> bool {
        let key = group.key();
        self.grown.contains_key(&key) || self.group(group).is_some_and(|g| g.gate == Gate::Grow)
    }

    /// The `NoTrade` and revert rates per fire measured for `group`, when
    /// measured.
    pub fn priors(&self, group: TierGroup) -> Option<(u32, u32)> {
        let g = self.group(group)?;
        Some((g.no_trade_ppm?, g.revert_ppm?))
    }

    /// Every group's measured rates: what the engine charges in place of the
    /// configuration's priors.
    pub fn measured(&self) -> BTreeMap<TierGroup, (u32, u32)> {
        self.groups.iter().filter_map(|g| Some((TierGroup::from_key(&g.group)?, (g.no_trade_ppm?, g.revert_ppm?)))).collect()
    }

    /// The boot's check of a live lane's configured senders, `(group,
    /// senders)`: the first group given more than one sender that its
    /// evidence has not earned ([`Self::earned`]) is refused, by name, with
    /// what its evidence says.
    pub fn check_senders(&self, groups: &[(TierGroup, usize)]) -> Result<(), String> {
        self.check_senders_with(groups, 0)
    }

    /// [`Self::check_senders`] under a bootstrap of `bootstrap_fires` live
    /// fires: a group inside it ([`Self::bootstrapping`]) is not refused.
    pub fn check_senders_with(&self, groups: &[(TierGroup, usize)], bootstrap_fires: u64) -> Result<(), String> {
        for (group, senders) in groups {
            if *senders <= 1 || self.earned(*group) || self.bootstrapping(*group, bootstrap_fires) {
                continue;
            }
            let why = match self.group(*group).filter(|g| g.live.fires > 0) {
                None => "it has no live fire yet".to_string(),
                Some(g) => format!(
                    "{} wins in {} live fires: the {:.0}% lower bound on its win rate, {:.4}, is under {} of the {:.4} predicted",
                    g.live.wins,
                    g.live.fires,
                    CONFIDENCE * 100.0,
                    g.live.lower,
                    RATIO,
                    g.live.predicted
                ),
            };
            return Err(format!(
                "{} is given {senders} senders, and its realised evidence allows it one: {why}. Send from one until `apex armed-eval --calibration` shows it grown (P0-5)",
                group.name()
            ));
        }
        Ok(())
    }

    /// What `apex armed-eval --calibration` prints: the file without the
    /// counts it was derived from, with its age at `now_ms`.
    pub fn report(&self, now_ms: u64) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.remove("days");
            o.remove("gas");
            o.insert("age_s".into(), (now_ms.saturating_sub(self.at_ms) / 1_000).into());
        }
        v
    }

    /// The file at `path`; `None` when there is none.
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Written whole beside `path`, synced, then renamed over it: a reader
    /// sees the old file or the new one.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
        if let Some(dir) = dir {
            std::fs::create_dir_all(dir)?;
        }
        let staged = path.with_extension("staged");
        let text = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        let mut f = std::fs::File::create(&staged)?;
        f.write_all(&text)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&staged, path)?;
        if let Some(dir) = dir {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }
}

/// What the evaluator reads of the live ledger at `path`, which the canary
/// may be appending to as it reads: the ledger's records, and those of its
/// newest archive when that is under [`ARCHIVE_WINDOW_MS`] old at `now_ms`.
/// Nothing is written; no ledger, no records.
pub struct LiveRead {
    pub current: Vec<LiveRecord>,
    pub archived: Vec<LiveRecord>,
}

impl LiveRead {
    pub fn of(path: &Path, now_ms: u64) -> io::Result<Self> {
        let current = super::live_ledger::read_only(path)?.unwrap_or_default();
        let archived = match newest_archive(path)? {
            Some((at_ms, archive)) if now_ms.saturating_sub(at_ms) <= ARCHIVE_WINDOW_MS => super::live_ledger::read_only(&archive)?.unwrap_or_default(),
            _ => Vec::new(),
        };
        Ok(Self { current, archived })
    }

    pub fn view(&self) -> LiveView {
        LiveView::of(self.archived.iter().chain(&self.current))
    }
}

/// The newest `<stem>.<ms>.<ext>` beside `path` (`LiveLedger::compact_file`'s
/// archives), and its stamp.
fn newest_archive(path: &Path) -> io::Result<Option<(u64, std::path::PathBuf)>> {
    let (Some(stem), Some(ext)) = (path.file_stem().and_then(|s| s.to_str()), path.extension().and_then(|s| s.to_str())) else {
        return Ok(None);
    };
    let dir = match path.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(d) => d.to_path_buf(),
        None => std::path::PathBuf::from("."),
    };
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut newest: Option<(u64, std::path::PathBuf)> = None;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(at_ms) = name.to_str().and_then(|n| n.strip_prefix(stem)?.strip_prefix('.')?.strip_suffix(ext)?.strip_suffix('.')?.parse::<u64>().ok()) else {
            continue;
        };
        if newest.as_ref().is_none_or(|(at, _)| at_ms > *at) {
            newest = Some((at_ms, entry.path()));
        }
    }
    Ok(newest)
}

/// Each sender's UTC days from `first` on: its landings and their net, and
/// the worst cases counted spent for nonces of unknown outcome.
pub fn sender_days(records: &[LiveRecord], first: &str) -> Vec<SenderDay> {
    let mut days: BTreeMap<(String, Address), SenderDay> = BTreeMap::new();
    for r in records {
        match r {
            LiveRecord::Landed { sender, net_wei, cost_wei, at_ms, class, .. } => {
                let day = utc_day(*at_ms);
                if day.as_str() < first {
                    continue;
                }
                let d = days.entry((day.clone(), *sender)).or_insert_with(|| SenderDay { day, sender: *sender, ..SenderDay::default() });
                d.landings += 1;
                match class {
                    Some(LandedClass::Traded | LandedClass::Capped | LandedClass::Truncated) => d.traded += 1,
                    Some(LandedClass::EarlyExit) => d.no_trades += 1,
                    Some(LandedClass::Reverted) => d.reverts += 1,
                    None => {}
                }
                d.net_wei = d.net_wei.saturating_add(*net_wei);
                d.cost_wei = d.cost_wei.saturating_add(*cost_wei);
            }
            LiveRecord::Abandoned { sender, worst_case_wei, at_ms, .. } => {
                let day = utc_day(*at_ms);
                if day.as_str() < first {
                    continue;
                }
                let d = days.entry((day.clone(), *sender)).or_insert_with(|| SenderDay { day, sender: *sender, ..SenderDay::default() });
                d.abandoned_wei = d.abandoned_wei.saturating_add(*worst_case_wei);
            }
            _ => {}
        }
    }
    days.into_values().collect()
}

/// One-sided `confidence` Clopper-Pearson bounds on a rate seen `k` times in
/// `n`: the lower is the rate under which `k` or more would be seen with
/// chance under `1 - confidence`, the upper the rate over which `k` or fewer
/// would. `(0, 1)` with no trials.
pub fn binomial_bounds(k: u64, n: u64, confidence: f64) -> (f64, f64) {
    if n == 0 {
        return (0.0, 1.0);
    }
    let k = k.min(n);
    let alpha = 1.0 - confidence;
    // P(X >= k) rises with the rate, P(X <= k) falls.
    let lower = if k == 0 { 0.0 } else { bisect(|p| 1.0 - binomial_cdf(k - 1, n, p) < alpha) };
    let upper = if k == n { 1.0 } else { bisect(|p| binomial_cdf(k, n, p) > alpha) };
    (lower, upper)
}

/// The rate in [0, 1] where `below` turns false.
fn bisect(below: impl Fn(f64) -> bool) -> f64 {
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    for _ in 0..64 {
        let mid = 0.5 * (lo + hi);
        if below(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

/// `P(X <= k)` for `X ~ Binomial(n, p)`, summed in logs so a long run's
/// terms do not underflow.
pub fn binomial_cdf(k: u64, n: u64, p: f64) -> f64 {
    if k >= n || p <= 0.0 {
        return 1.0;
    }
    if p >= 1.0 {
        return 0.0;
    }
    let (lp, lq) = (p.ln(), (-p).ln_1p());
    let mut log_choose = 0.0f64;
    let mut terms = Vec::with_capacity(usize::try_from(k).unwrap_or(usize::MAX).saturating_add(1));
    for i in 0..=k {
        if i > 0 {
            log_choose += ((n - i + 1) as f64).ln() - (i as f64).ln();
        }
        terms.push(log_choose + i as f64 * lp + (n - i) as f64 * lq);
    }
    let most = terms.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let sum: f64 = terms.iter().map(|t| (t - most).exp()).sum();
    (most + sum.ln()).exp().min(1.0)
}
