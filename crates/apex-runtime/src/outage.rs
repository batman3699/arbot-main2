//! R55: the outage alert's readings (Stage 1 step 4).
//!
//! The keyed provider was out from 2026-11-26 08:29 UTC and nothing said so.
//! Every five minutes `apex outage-status` reads the canary's newest report
//! line and prints three readings, which the host pushes to CloudWatch
//! (`ops/host/outage-heartbeat.sh`). An alarm on each emails the operator when
//! it starts and when it clears:
//! - the canary is up: its report is fresh;
//! - the book is live: `armed.book_live` (R52);
//! - the keyed endpoint answers: under half of its calls since the last
//!   reading faulted.
//!
//! A reading that cannot be judged is left out, and its alarm keeps its state.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// A report older than this, two of its five-minute intervals, is a canary
/// down.
pub const STALE_S: u64 = 600;
/// Fewer of the keyed endpoint's calls than this since the last reading say
/// nothing of it.
pub const MIN_CALLS: u64 = 10;

/// What one report line says, and what the next reading compares with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reading {
    pub unix_s: u64,
    pub uptime_s: u64,
    pub book_live: Option<bool>,
    /// The keyed endpoint's calls and faults since boot, every method.
    pub keyed_attempts: u64,
    pub keyed_faults: u64,
}

/// The three readings: `None` where nothing can be judged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    pub canary_up: bool,
    pub book_live: Option<bool>,
    pub keyed_ok: Option<bool>,
}

/// A report line's reading; `keyed` is the start of the keyed endpoint's
/// label (labels are safe to log: `rpc::endpoint_label`). `None` for a line
/// that does not read.
pub fn reading_of(line: &str, keyed: &str) -> Option<Reading> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let (mut keyed_attempts, mut keyed_faults) = (0u64, 0u64);
    for e in v.get("rpc").and_then(serde_json::Value::as_array).into_iter().flatten() {
        if e.get("endpoint").and_then(serde_json::Value::as_str).is_some_and(|l| l.starts_with(keyed)) {
            keyed_attempts = keyed_attempts.saturating_add(e.get("attempts").and_then(serde_json::Value::as_u64).unwrap_or(0));
            keyed_faults = keyed_faults.saturating_add(e.get("faults").and_then(serde_json::Value::as_u64).unwrap_or(0));
        }
    }
    Some(Reading {
        unix_s: v.get("unix_s")?.as_u64()?,
        uptime_s: v.get("uptime_s")?.as_u64()?,
        book_live: v.get("armed").and_then(|a| a.get("book_live")).and_then(serde_json::Value::as_bool),
        keyed_attempts,
        keyed_faults,
    })
}

/// The readings at `now_s`, from the newest report line and the reading
/// before it. Nothing else is read from a stale report. The keyed endpoint
/// is judged on its calls since `previous`, or since boot when `previous`
/// came from an earlier one: its counters start again at each boot.
pub fn status(now_s: u64, current: Option<&Reading>, previous: Option<&Reading>) -> Status {
    let Some(r) = current.filter(|r| now_s.saturating_sub(r.unix_s) <= STALE_S) else {
        return Status { canary_up: false, book_live: None, keyed_ok: None };
    };
    let same_boot = previous.filter(|p| p.uptime_s <= r.uptime_s && p.unix_s <= r.unix_s);
    let (calls, faults) = match same_boot {
        Some(p) => (r.keyed_attempts.saturating_sub(p.keyed_attempts), r.keyed_faults.saturating_sub(p.keyed_faults)),
        None => (r.keyed_attempts, r.keyed_faults),
    };
    let keyed_ok = (calls >= MIN_CALLS).then(|| faults.saturating_mul(2) < calls);
    Status { canary_up: true, book_live: r.book_live, keyed_ok }
}

/// One check at `now_s`: the report's newest line judged against the reading
/// the last check left in `state`, which this one then replaces. A missing
/// report is a canary down; a missing or unreadable state, no reading before.
pub fn check(report: &Path, state: &Path, keyed: &str, now_s: u64) -> io::Result<Status> {
    // The last line may be one the canary is still writing: then the one
    // before it.
    let current = match tail(report) {
        Ok(text) => text.lines().rev().filter(|l| !l.trim().is_empty()).take(2).find_map(|l| reading_of(l, keyed)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let previous = std::fs::read(state).ok().and_then(|b| serde_json::from_slice::<Reading>(&b).ok());
    let judged = status(now_s, current.as_ref(), previous.as_ref());
    if let Some(r) = &current {
        let tmp = state.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(r).map_err(io::Error::other)?)?;
        std::fs::rename(&tmp, state)?;
    }
    Ok(judged)
}

/// The file's last megabyte: a report line is tens of kilobytes, and the
/// file grows by about a gigabyte a day.
fn tail(path: &Path) -> io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(1 << 20)))?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
