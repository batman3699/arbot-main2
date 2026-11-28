//! R55: the outage alert's readings (Stage 1 step 4).
//!
//! The keyed provider was out from 2026-11-26 08:29 UTC and nothing said so.
//! Every two minutes `apex outage-status` prints three readings, which the
//! host pushes to CloudWatch (`ops/host/outage-heartbeat.sh`). An alarm on
//! each emails the operator when it starts and when it clears:
//! - the canary is up: its report is fresh;
//! - the book is live: `armed.book_live` (R52), from the same report line;
//! - the keyed endpoint answers: asked directly (R55.1), not judged from the
//!   canary's calls. Once it faults the canary reads from the fallback and
//!   asks it almost nothing (11-28: 3 calls in 5 minutes), so its counts say
//!   nothing of an outage or of the recovery after a top-up.
//!
//! A reading that cannot be judged is left out, and its alarm keeps its state.

use apex_chain::rpc::{FailoverSettings, FailoverTransport, RpcTransport};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

/// A report older than this, two of its five-minute intervals, is a canary
/// down.
pub const STALE_S: u64 = 600;

/// What one report line says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reading {
    pub unix_s: u64,
    pub book_live: Option<bool>,
}

/// The three readings: `None` where nothing can be judged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    pub canary_up: bool,
    pub book_live: Option<bool>,
    pub keyed_ok: Option<bool>,
}

/// A report line's reading; `None` for a line that does not read.
pub fn reading_of(line: &str) -> Option<Reading> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    Some(Reading {
        unix_s: v.get("unix_s")?.as_u64()?,
        book_live: v.get("armed").and_then(|a| a.get("book_live")).and_then(serde_json::Value::as_bool),
    })
}

/// The readings at `now_s`, from the newest report line and the keyed
/// endpoint's own reading. Nothing else is read from a stale report.
pub fn status(now_s: u64, current: Option<&Reading>, keyed_ok: Option<bool>) -> Status {
    match current.filter(|r| now_s.saturating_sub(r.unix_s) <= STALE_S) {
        Some(r) => Status { canary_up: true, book_live: r.book_live, keyed_ok },
        None => Status { canary_up: false, book_live: None, keyed_ok },
    }
}

/// One check at `now_s`: the report's newest line, with the keyed endpoint's
/// reading. A missing report is a canary down.
pub fn check(report: &Path, now_s: u64, keyed_ok: Option<bool>) -> io::Result<Status> {
    // The last line may be one the canary is still writing: then the one
    // before it.
    let current = match tail(report) {
        Ok(text) => text.lines().rev().filter(|l| !l.trim().is_empty()).take(2).find_map(reading_of),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    Ok(status(now_s, current.as_ref(), keyed_ok))
}

/// Whether the keyed endpoint answers: its chain id and a head, on any of
/// `tries` tries `pause` apart. Two calls a try, a few hundred a day.
pub async fn keyed_ok(url: &str, chain_id: u64, tries: u32, pause: Duration) -> bool {
    let settings = FailoverSettings { request_timeout: Duration::from_secs(5), extra_passes: 0, base_backoff: Duration::ZERO };
    for i in 0..tries {
        if i > 0 {
            tokio::time::sleep(pause).await;
        }
        // `connect` asks the chain id, and fails unless it is `chain_id`.
        let Ok(rpc) = FailoverTransport::connect(&[url.to_string()], chain_id, settings).await else { continue };
        if rpc.call("eth_blockNumber", serde_json::json!([])).await.is_ok() {
            return true;
        }
    }
    false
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
