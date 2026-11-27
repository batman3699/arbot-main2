//! R55: the outage alert's readings, from the canary's report (Stage 1 step 4).

use apex_runtime::outage::{reading_of, status, Reading, Status};

const KEYED: &str = "https://base.blockpi.network";

/// A report line: written at `unix_s`, `uptime_s` into its boot, the book live
/// or not, and the keyed endpoint's calls and faults since boot over two
/// methods, beside a public fallback's.
fn line(unix_s: u64, uptime_s: u64, book_live: bool, attempts: u64, faults: u64) -> String {
    serde_json::json!({
        "unix_s": unix_s,
        "uptime_s": uptime_s,
        "armed": { "book_live": book_live, "book_events": 0 },
        "rpc": [
            { "endpoint": "https://base.blockpi.network/***#3b0e08", "method": "eth_call", "attempts": attempts - attempts / 2, "faults": faults - faults / 2, "bytes_out": 0, "bytes_in": 0 },
            { "endpoint": "https://base.blockpi.network/***#3b0e08", "method": "eth_getCode", "attempts": attempts / 2, "faults": faults / 2, "bytes_out": 0, "bytes_in": 0 },
            { "endpoint": "https://base-rpc.publicnode.com", "method": "eth_call", "attempts": 900, "faults": 900, "bytes_out": 0, "bytes_in": 0 },
        ],
    })
    .to_string()
}

fn read(unix_s: u64, uptime_s: u64, book_live: bool, attempts: u64, faults: u64) -> Reading {
    reading_of(&line(unix_s, uptime_s, book_live, attempts, faults), KEYED).unwrap()
}

#[test]
fn a_report_line_reads_as_its_time_its_book_and_the_keyed_endpoint_s_calls() {
    let r = read(1_000, 400, true, 120, 30);
    assert_eq!((r.unix_s, r.uptime_s, r.book_live, r.keyed_attempts, r.keyed_faults), (1_000, 400, Some(true), 120, 30));
    assert!(reading_of("{not json", KEYED).is_none());
}

/// A report no older than two of its five-minute intervals is a canary up.
#[test]
fn the_canary_is_up_while_its_report_is_fresh() {
    let r = read(10_000, 4_000, true, 100, 0);
    assert!(status(10_600, Some(&r), None).canary_up);
    let stale = status(10_601, Some(&r), None);
    assert_eq!(stale, Status { canary_up: false, book_live: None, keyed_ok: None }, "nothing else is read from a stale report");
    assert!(!status(10_000, None, None).canary_up, "no report at all");
}

#[test]
fn the_book_is_the_report_s() {
    assert_eq!(status(10_000, Some(&read(10_000, 4_000, false, 100, 0)), None).book_live, Some(false));
    assert_eq!(status(10_000, Some(&read(10_000, 4_000, true, 100, 0)), None).book_live, Some(true));
}

/// The keyed endpoint fails when half or more of its calls since the last
/// reading faulted: 11-26..28, BlockPI answered 503 to every call while the
/// canary went on asking it first.
#[test]
fn the_keyed_endpoint_fails_when_half_its_calls_since_the_last_reading_faulted() {
    let before = read(9_700, 3_700, true, 1_000, 100);
    let ok = status(10_000, Some(&read(10_000, 4_000, true, 1_100, 149)), Some(&before));
    assert_eq!(ok.keyed_ok, Some(true), "49 of 100 faulted");
    let failing = status(10_000, Some(&read(10_000, 4_000, true, 1_100, 150)), Some(&before));
    assert_eq!(failing.keyed_ok, Some(false), "50 of 100 faulted");
}

/// Too few calls say nothing: the alarm keeps its state.
#[test]
fn too_few_calls_since_the_last_reading_say_nothing() {
    let before = read(9_700, 3_700, true, 1_000, 100);
    assert_eq!(status(10_000, Some(&read(10_000, 4_000, true, 1_009, 109)), Some(&before)).keyed_ok, None);
    assert_eq!(status(10_000, Some(&read(10_000, 4_000, true, 1_010, 110)), Some(&before)).keyed_ok, Some(false));
    assert_eq!(status(10_000, Some(&before), Some(&before)).keyed_ok, None, "the same report read twice");
}

/// After a restart the counters start again: the calls since boot are the
/// ones to judge.
#[test]
fn after_a_restart_the_calls_since_boot_are_judged() {
    let old_boot = read(9_700, 50_000, true, 90_000, 0);
    let fresh = read(10_000, 290, true, 40, 40);
    assert_eq!(status(10_000, Some(&fresh), Some(&old_boot)).keyed_ok, Some(false));
}

/// One check: the report's newest line judged against the reading the last
/// check left, which this one then replaces.
#[test]
fn a_check_judges_the_newest_line_against_the_last_check_s_reading() {
    use apex_runtime::outage::check;
    let dir = tempfile::tempdir().unwrap();
    let (report, state) = (dir.path().join("shadow.report.jsonl"), dir.path().join("outage.json"));
    assert!(!check(&report, &state, KEYED, 10_000).unwrap().canary_up, "no report yet");
    std::fs::write(&report, format!("{}\n{}\n", line(9_400, 3_400, true, 900, 0), line(9_700, 3_700, true, 1_000, 100))).unwrap();
    let first = check(&report, &state, KEYED, 10_000).unwrap();
    assert_eq!(first, Status { canary_up: true, book_live: Some(true), keyed_ok: Some(true) }, "100 of 1,000 since boot");
    std::fs::write(&report, format!("{}\n{}\n", line(9_700, 3_700, true, 1_000, 100), line(10_000, 4_000, false, 1_100, 190))).unwrap();
    let second = check(&report, &state, KEYED, 10_300).unwrap();
    assert_eq!(second, Status { canary_up: true, book_live: Some(false), keyed_ok: Some(false) }, "90 of the 100 since the first");
}

/// A line the canary is still writing is passed over for the one before it.
#[test]
fn a_line_still_being_written_is_passed_over() {
    use apex_runtime::outage::check;
    let dir = tempfile::tempdir().unwrap();
    let (report, state) = (dir.path().join("shadow.report.jsonl"), dir.path().join("outage.json"));
    let half = &line(10_000, 4_000, false, 1_100, 190)[..40];
    std::fs::write(&report, format!("{}\n{half}", line(9_700, 3_700, true, 1_000, 100))).unwrap();
    assert_eq!(check(&report, &state, KEYED, 10_000).unwrap().book_live, Some(true));
}
