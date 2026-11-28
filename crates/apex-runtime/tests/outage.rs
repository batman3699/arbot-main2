//! R55: the outage alert's readings (Stage 1 step 4). The canary and its book
//! from the canary's report; the keyed endpoint asked directly (R55.1).

use apex_runtime::outage::{check, keyed_ok, reading_of, status, Reading, Status};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A report line: written at `unix_s`, `uptime_s` into its boot, the book live
/// or not.
fn line(unix_s: u64, uptime_s: u64, book_live: bool) -> String {
    serde_json::json!({
        "unix_s": unix_s,
        "uptime_s": uptime_s,
        "armed": { "book_live": book_live, "book_events": 0 },
        "rpc": [
            { "endpoint": "https://base-rpc.publicnode.com", "method": "eth_call", "attempts": 900, "faults": 900, "bytes_out": 0, "bytes_in": 0 },
        ],
    })
    .to_string()
}

fn read(unix_s: u64, uptime_s: u64, book_live: bool) -> Reading {
    reading_of(&line(unix_s, uptime_s, book_live)).unwrap()
}

#[test]
fn a_report_line_reads_as_its_time_and_its_book() {
    let r = read(1_000, 400, true);
    assert_eq!((r.unix_s, r.book_live), (1_000, Some(true)));
    assert!(reading_of("{not json").is_none());
}

/// A report no older than ten minutes is a canary up. The keyed endpoint's
/// reading is its own: a canary down says nothing of it.
#[test]
fn the_canary_is_up_while_its_report_is_fresh() {
    let r = read(10_000, 4_000, true);
    assert!(status(10_600, Some(&r), Some(true)).canary_up);
    let stale = status(10_601, Some(&r), Some(false));
    assert_eq!(stale, Status { canary_up: false, book_live: None, keyed_ok: Some(false) }, "nothing else is read from a stale report");
    assert!(!status(10_000, None, None).canary_up, "no report at all");
}

#[test]
fn the_book_is_the_report_s() {
    assert_eq!(status(10_000, Some(&read(10_000, 4_000, false)), None).book_live, Some(false));
    assert_eq!(status(10_000, Some(&read(10_000, 4_000, true)), None).book_live, Some(true));
}

/// One check: the report's newest line, and the keyed endpoint's reading as
/// given.
#[test]
fn a_check_judges_the_report_s_newest_line() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("shadow.report.jsonl");
    assert!(!check(&report, 10_000, None).unwrap().canary_up, "no report yet");
    std::fs::write(&report, format!("{}\n{}\n", line(9_400, 3_400, true), line(9_700, 3_700, false))).unwrap();
    assert_eq!(check(&report, 10_000, Some(true)).unwrap(), Status { canary_up: true, book_live: Some(false), keyed_ok: Some(true) });
}

/// A line the canary is still writing is passed over for the one before it.
#[test]
fn a_line_still_being_written_is_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("shadow.report.jsonl");
    let half = &line(10_000, 4_000, false)[..40];
    std::fs::write(&report, format!("{}\n{half}", line(9_700, 3_700, true))).unwrap();
    assert_eq!(check(&report, 10_000, None).unwrap().book_live, Some(true));
}

/// A JSON-RPC endpoint on a local port: the `n`th request (from 0) is
/// answered by `answer(n, method)`, a status and a result; its id is echoed.
/// Returns the URL and the count of requests.
fn endpoint(answer: impl Fn(usize, &str) -> (u16, serde_json::Value) + Send + 'static) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/rpc/key", listener.local_addr().unwrap());
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(mut socket) = socket else { return };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let body = loop {
                let Ok(n) = socket.read(&mut chunk) else { break None };
                if n == 0 {
                    break None;
                }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).into_owned();
                let Some(end) = text.find("\r\n\r\n") else { continue };
                let len = text[..end]
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                    .unwrap_or(0);
                if buf.len() >= end + 4 + len {
                    break serde_json::from_slice::<serde_json::Value>(&buf[end + 4..end + 4 + len]).ok();
                }
            };
            let Some(body) = body else { continue };
            let n = count.fetch_add(1, Ordering::SeqCst);
            let (code, result) = answer(n, body["method"].as_str().unwrap_or(""));
            let payload = if code == 200 { serde_json::json!({ "jsonrpc": "2.0", "id": body["id"], "result": result }).to_string() } else { String::new() };
            let _ = write!(socket, "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}", payload.len());
        }
    });
    (url, asked)
}

/// Base's chain id, and a head, as a healthy endpoint answers them.
fn healthy(method: &str) -> (u16, serde_json::Value) {
    match method {
        "eth_chainId" => (200, serde_json::json!("0x2105")),
        "eth_blockNumber" => (200, serde_json::json!("0x3c5c4f1")),
        _ => (404, serde_json::Value::Null),
    }
}

const PAUSE: Duration = Duration::from_millis(10);

#[tokio::test]
async fn the_keyed_endpoint_is_ok_when_it_answers_the_chain_and_a_head() {
    let (url, _) = endpoint(|_, m| healthy(m));
    assert!(keyed_ok(&url, 8453, 3, PAUSE).await);
}

/// 11-26..28: BlockPI answered 503 to every call while the canary read from
/// publicnode, so the canary's own counts said nothing of it.
#[tokio::test]
async fn a_keyed_endpoint_answering_503_is_failing_after_every_try() {
    let (url, asked) = endpoint(|_, _| (503, serde_json::Value::Null));
    let start = std::time::Instant::now();
    assert!(!keyed_ok(&url, 8453, 3, PAUSE).await);
    assert_eq!(asked.load(Ordering::SeqCst), 3, "asked once a try");
    assert!(start.elapsed() >= 2 * PAUSE, "the tries are a pause apart");
}

/// One fault is not an outage: the next try answers.
#[tokio::test]
async fn one_fault_is_not_a_failure_when_the_next_try_answers() {
    let (url, _) = endpoint(|n, m| if n == 0 { (503, serde_json::Value::Null) } else { healthy(m) });
    assert!(keyed_ok(&url, 8453, 3, PAUSE).await);
}

/// The chain id answers but a read does not: still failing.
#[tokio::test]
async fn an_endpoint_that_answers_only_its_chain_id_is_failing() {
    let (url, _) = endpoint(|_, m| if m == "eth_chainId" { healthy(m) } else { (503, serde_json::Value::Null) });
    assert!(!keyed_ok(&url, 8453, 2, PAUSE).await);
}

#[tokio::test]
async fn an_endpoint_on_another_chain_is_failing() {
    let (url, _) = endpoint(|_, m| if m == "eth_chainId" { (200, serde_json::json!("0x1")) } else { healthy(m) });
    assert!(!keyed_ok(&url, 8453, 2, PAUSE).await);
}

#[tokio::test]
async fn a_refused_connection_is_failing() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/rpc/key", listener.local_addr().unwrap());
    drop(listener);
    assert!(!keyed_ok(&url, 8453, 2, PAUSE).await);
}

/// 11-28 on the host: the heartbeat reads `apex outage-status`'s standard
/// output as JSON, and the probe's WARNs came first. The readings are its only
/// line; the log goes to standard error, and from there to the journal.
#[test]
fn outage_status_prints_its_readings_alone() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../ops/canary.base.yaml")).unwrap();
    let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let config = base
        .replace("https://base.blockpi.network/v1/rpc/${APEX_SECRET_BLOCKPI_KEY}", &format!("http://{dead}/v1/rpc/key"))
        .replace("wss://base.blockpi.network/v1/ws/${APEX_SECRET_BLOCKPI_KEY}", &format!("ws://{dead}/v1/ws/key"));
    assert!(!config.contains("${"), "the canary's config names no other secret");
    let path = dir.path().join("canary.base.yaml");
    std::fs::write(&path, config).unwrap();
    let report = dir.path().join("shadow.report.jsonl");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_apex"))
        .args(["outage-status", "--report", report.to_str().unwrap(), "--config", path.to_str().unwrap()])
        .env_remove("RUST_LOG")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "standard output: {stdout}");
    let readings: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(readings, serde_json::json!({ "canary_up": false, "book_live": null, "keyed_ok": false }));
    assert!(String::from_utf8_lossy(&out.stderr).contains("did not answer"), "the log is kept, on standard error");
}
