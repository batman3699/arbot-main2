//! Task 8.5 R1 — the websocket feed (`apex-chain::rpc::ws`).
//!
//! Parsing is tested against recorded message shapes; the session — subscribe,
//! forward, reconnect — against [`support::ws::WsNode`], a scripted node on a
//! real local socket.

mod support;

use alloy_primitives::{address, b256, Address, B256};
use apex_chain::rpc::ws::{
    parse_notification, subscribe_request, Kind, LogFilter, Notification, Subscription, WsFeed,
    WsSettings,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use support::ws::{Push, Script, WsNode};

const POOL: Address = address!("d0b53D9277642d899DF5C87A3966A349A798F224");
const SWAP: B256 = b256!("c42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67");

fn filter() -> LogFilter {
    LogFilter { addresses: vec![POOL], topics0: vec![SWAP], topics1: Vec::new() }
}

fn subs() -> Vec<Subscription> {
    vec![
        Subscription::NewHeads,
        Subscription::Logs(filter()),
        Subscription::PendingLogs(filter()),
    ]
}

fn fast() -> WsSettings {
    WsSettings {
        connect_timeout: Duration::from_millis(500),
        stall_after: Duration::from_secs(5),
        min_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(100),
        channel_capacity: 64,
    }
}

fn head_json(n: u64) -> Value {
    json!({
        "number": format!("0x{n:x}"),
        "hash": format!("0x{:064x}", n),
        "timestamp": "0x6720d0a0",
        "baseFeePerGas": "0x5f5e10",
        "gasUsed": "0x1c9c380",
        "gasLimit": "0x8f0d180"
    })
}

fn log_json(block: Option<u64>, removed: bool) -> Value {
    let mut v = json!({
        "address": POOL,
        "topics": [SWAP, format!("0x{:064x}", 1), format!("0x{:064x}", 2)],
        "data": "0x00ff",
        "removed": removed,
    });
    if let Some(b) = block {
        v["blockNumber"] = json!(format!("0x{b:x}"));
        v["transactionHash"] = json!(format!("0x{:064x}", 0xabcu64));
        v["logIndex"] = json!("0x3");
    }
    v
}

fn ids() -> BTreeMap<String, Kind> {
    BTreeMap::from([
        ("0x1".to_string(), Kind::NewHeads),
        ("0x2".to_string(), Kind::Logs),
        ("0x3".to_string(), Kind::PendingLogs),
    ])
}

fn note(sub: &str, result: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"eth_subscription","params":{"subscription":sub,"result":result}})
}

// ------------------------------------------------------------------ parsing

#[test]
fn a_new_head_parses() {
    match parse_notification(&note("0x1", head_json(51_985_044)), &ids()) {
        Some(Notification::Head(h)) => {
            assert_eq!(h.number, 51_985_044);
            assert_eq!(h.base_fee_per_gas, Some(0x5f5e10));
            assert_eq!(h.gas_used, 0x1c9c380);
            assert_eq!(h.gas_limit, 0x8f0d180);
            assert_eq!(h.timestamp, 0x6720d0a0);
        }
        other => panic!("expected a head, got {other:?}"),
    }
}

fn head_of(result: Value) -> apex_chain::rpc::ws::Head {
    match parse_notification(&note("0x1", result), &ids()) {
        Some(Notification::Head(h)) => h,
        other => panic!("expected a head, got {other:?}"),
    }
}

/// R41: a Denim head carries `timestampMs` beside its whole-second timestamp
/// (Base Sepolia, measured 2026-10-31).
#[test]
fn a_denim_head_carries_its_millisecond_timestamp() {
    let mut v = head_json(100);
    v["timestamp"] = json!("0x6ad8fda1");
    v["timestampMs"] = json!("0x1a15f9ebe78");
    let h = head_of(v);
    assert_eq!(h.timestamp, 1_792_605_601);
    assert_eq!(h.timestamp_ms, Some(1_792_605_601_400));
}

/// R41: a pre-fork head has none.
#[test]
fn a_head_without_timestamp_ms_has_none() {
    assert_eq!(head_of(head_json(100)).timestamp_ms, None);
}

/// R41: anything but a `0x` quantity is no timestamp at all, never a wrong
/// one; the head still parses.
#[test]
fn a_timestamp_ms_that_is_not_a_quantity_is_absent() {
    for odd in [json!(1_792_605_601_400u64), json!("1792605601400")] {
        let mut v = head_json(100);
        v["timestampMs"] = odd.clone();
        let h = head_of(v);
        assert_eq!((h.number, h.timestamp_ms), (100, None), "{odd}");
    }
}

/// A preconfirmed log says so. The two kinds are different facts — a
/// flashblock the sequencer may still reorder, and a sealed block — and a
/// consumer that could not tell them apart would treat one as the other.
#[test]
fn a_pending_log_is_marked_pending_and_a_confirmed_one_is_not() {
    let Some(Notification::Log(pending)) = parse_notification(&note("0x3", log_json(None, false)), &ids())
    else {
        panic!("pending log did not parse")
    };
    assert!(pending.pending);
    assert_eq!(pending.address, POOL);
    assert_eq!(pending.topics[0], SWAP);
    assert_eq!(pending.data, vec![0x00, 0xff]);

    let Some(Notification::Log(confirmed)) =
        parse_notification(&note("0x2", log_json(Some(51_985_044), false)), &ids())
    else {
        panic!("confirmed log did not parse")
    };
    assert!(!confirmed.pending);
    assert_eq!(confirmed.block_number, Some(51_985_044));
    assert_eq!(confirmed.log_index, Some(3));
    assert!(confirmed.transaction_hash.is_some());
}

/// R25: a log's transaction's position in its block, which a preconfirmed log
/// already has: the race ledger finds a trigger's flashblock by it.
#[test]
fn a_log_carries_its_transaction_index_when_the_provider_sends_it() {
    let mut v = log_json(None, false);
    v["transactionIndex"] = json!("0x12f");
    let Some(Notification::Log(with)) = parse_notification(&note("0x3", v), &ids()) else {
        panic!("pending log did not parse")
    };
    assert_eq!(with.transaction_index, Some(303));
    let Some(Notification::Log(without)) = parse_notification(&note("0x3", log_json(None, false)), &ids()) else {
        panic!("pending log did not parse")
    };
    assert_eq!(without.transaction_index, None);
}

/// A reorged log arrives again with `removed: true`. Dropping the flag would
/// apply a swap that did not happen.
#[test]
fn a_removed_log_is_flagged() {
    let Some(Notification::Log(l)) = parse_notification(&note("0x2", log_json(Some(7), true)), &ids())
    else {
        panic!("did not parse")
    };
    assert!(l.removed);
}

/// A notification for a subscription this feed did not make is ignored, not
/// filed under whichever kind happened to be nearby.
#[test]
fn an_unknown_subscription_is_ignored() {
    assert!(parse_notification(&note("0x99", log_json(None, false)), &ids()).is_none());
    assert!(parse_notification(&json!({"jsonrpc":"2.0","id":1,"result":"0x1"}), &ids()).is_none());
}

/// Malformed payloads are ignored rather than defaulted: a head with no number
/// is not block zero.
#[test]
fn a_malformed_payload_is_not_defaulted() {
    let mut h = head_json(5);
    h.as_object_mut().unwrap().remove("number");
    assert!(parse_notification(&note("0x1", h), &ids()).is_none());
    let mut l = log_json(None, false);
    l["address"] = json!("not an address");
    assert!(parse_notification(&note("0x3", l), &ids()).is_none());
}

/// The only requests this module can make are `eth_subscribe` of the three
/// read kinds. There is no send path to guard: the enum has no variant for one.
#[test]
fn subscribe_requests_are_reads() {
    for (i, s) in subs().iter().enumerate() {
        let r = subscribe_request(i as u64 + 1, s);
        assert_eq!(r["method"], json!("eth_subscribe"));
        let kind = r["params"][0].as_str().unwrap();
        assert!(["newHeads", "logs", "pendingLogs"].contains(&kind), "{kind}");
    }
    let r = subscribe_request(2, &Subscription::Logs(filter()));
    assert_eq!(r["params"][1]["address"], json!([POOL]));
    assert_eq!(r["params"][1]["topics"], json!([[SWAP]]));
}

// ------------------------------------------------------------------ the session

async fn recv(rx: &mut tokio::sync::mpsc::Receiver<Notification>) -> Notification {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a notification within 5s")
        .expect("the channel is open")
}

/// Subscribes to all three, then forwards what arrives — heads and both kinds of
/// log — in order.
#[tokio::test]
async fn the_feed_subscribes_and_forwards() {
    let node = WsNode::start(vec![Script {
        pushes: vec![
            Push { subscription: 1, result: head_json(100) },
            Push { subscription: 3, result: log_json(None, false) },
            Push { subscription: 2, result: log_json(Some(100), false) },
        ],
        ..Script::default()
    }])
    .await;
    let feed = WsFeed::new(&node.url("/v1/ws/key"), subs(), fast()).expect("a feed");
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let (handle, mut rx) = feed.spawn(stop);

    assert!(matches!(recv(&mut rx).await, Notification::Head(h) if h.number == 100));
    assert!(matches!(recv(&mut rx).await, Notification::Log(l) if l.pending));
    assert!(matches!(recv(&mut rx).await, Notification::Log(l) if !l.pending));

    let requests = node.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|r| r["method"] == json!("eth_subscribe")));

    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle).await.expect("stops").expect("joins");
}

/// R41: what each subscription costs in bytes, which is what BlockPI bills:
/// every notification's text frame counted against its own kind, and every
/// other frame (the subscription answers) apart.
#[tokio::test]
async fn bytes_are_counted_by_subscription() {
    let pushes = [(1usize, head_json(100)), (3, log_json(None, false)), (2, log_json(Some(100), false))];
    let node = WsNode::start(vec![Script {
        pushes: pushes.iter().map(|(s, r)| Push { subscription: *s, result: r.clone() }).collect(),
        ..Script::default()
    }])
    .await;
    let feed = WsFeed::new(&node.url("/v1/ws/key"), subs(), fast()).expect("a feed");
    let stats = feed.stats();
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let (handle, mut rx) = feed.spawn(stop);
    for _ in 0..3 {
        recv(&mut rx).await;
    }
    // Each frame as `support/ws.rs` writes it.
    let frame = |s: usize, r: &Value| {
        json!({"jsonrpc":"2.0","method":"eth_subscription","params":{"subscription":format!("0x{s:x}"),"result":r}}).to_string().len() as u64
    };
    let answer = |id: u64| json!({"jsonrpc":"2.0","id":id,"result":format!("0x{id:x}")}).to_string().len() as u64;
    assert_eq!(stats.bytes(Kind::NewHeads), frame(1, &pushes[0].1));
    assert_eq!(stats.bytes(Kind::PendingLogs), frame(3, &pushes[1].1));
    assert_eq!(stats.bytes(Kind::Logs), frame(2, &pushes[2].1));
    assert_eq!(stats.bytes(Kind::NewFlashblocks), 0);
    assert_eq!(stats.bytes_other(), answer(1) + answer(2) + answer(3));

    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle).await.expect("stops").expect("joins");
}

/// **A dropped socket is a gap, and the feed says so.** It reconnects, resubscribes,
/// and emits `Reconnected` before anything from the new session — so whoever
/// holds state built from the old session knows it may have missed updates
/// (§5.6: a gap blocks live tickets until state is rebuilt).
#[tokio::test]
async fn a_dropped_socket_reconnects_and_reports_the_gap() {
    let node = WsNode::start(vec![
        Script { pushes: vec![Push { subscription: 1, result: head_json(1) }], close_after: true, ..Script::default() },
        Script { pushes: vec![Push { subscription: 1, result: head_json(2) }], ..Script::default() },
    ])
    .await;
    let feed = WsFeed::new(&node.url("/"), subs(), fast()).expect("a feed");
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let (handle, mut rx) = feed.spawn(stop);

    assert!(matches!(recv(&mut rx).await, Notification::Head(h) if h.number == 1));
    match recv(&mut rx).await {
        Notification::Reconnected { attempt, .. } => assert!(attempt >= 1),
        other => panic!("expected Reconnected before the new session, got {other:?}"),
    }
    assert!(matches!(recv(&mut rx).await, Notification::Head(h) if h.number == 2));
    assert!(node.connections() >= 2);
    assert_eq!(node.requests().len(), 6, "resubscribed to all three");

    stop_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}

/// A subscription the provider refuses is a configuration failure, not
/// something to run without: a feed missing `pendingLogs` would silently be a
/// block slower. The session ends and is retried, and the refusal is counted.
#[tokio::test]
async fn a_refused_subscription_is_not_run_without() {
    let node = WsNode::start(vec![Script { refuse: Some(3), ..Script::default() }]).await;
    let feed = WsFeed::new(&node.url("/"), subs(), fast()).expect("a feed");
    let stats = feed.stats();
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let (handle, _rx) = feed.spawn(stop);

    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(stats.refusals() >= 1, "the refusal was not counted");
    assert!(node.connections() >= 2, "it did not retry");

    stop_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}

/// INV-46: the key is in the URL path, and neither the label nor the failure a
/// refused connection produces may carry it.
#[tokio::test]
async fn the_credential_reaches_no_label_or_failure() {
    const KEY: &str = "SUPERSECRETWSKEY0123456789";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let feed = WsFeed::new(&format!("ws://{addr}/v1/ws/{KEY}"), subs(), fast()).expect("a feed");
    assert!(!feed.label().contains(KEY), "label: {}", feed.label());
    assert!(!format!("{feed:?}").contains(KEY));

    let stats = feed.stats();
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let (handle, _rx) = feed.spawn(stop);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let last = stats.last_failure().expect("the refused connection was recorded");
    assert!(!last.contains(KEY), "failure leaks: {last}");
    stop_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}

#[test]
fn a_non_websocket_url_is_refused() {
    assert!(WsFeed::new("https://example.org/rpc", subs(), fast()).is_err());
    assert!(WsFeed::new("not a url", subs(), fast()).is_err());
    assert!(WsFeed::new("wss://example.org/ws", Vec::new(), fast()).is_err(), "no subscriptions");
}

/// R26: a log object as `eth_getLogs` returns it parses like a notification's.
#[test]
fn a_log_object_from_get_logs_parses_like_a_notification() {
    let r = serde_json::json!({
        "address": "0xd0b53d9277642d899df5c87a3966a349a798f224",
        "topics": ["0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"],
        "data": "0x",
        "blockNumber": "0x10",
        "transactionHash": "0x00000000000000000000000000000000000000000000000000000000000000ab",
        "transactionIndex": "0x3",
        "logIndex": "0x7",
        "removed": false
    });
    let l = apex_chain::rpc::ws::parse_log(&r, false).unwrap();
    assert_eq!((l.block_number, l.transaction_index, l.log_index), (Some(16), Some(3), Some(7)));
    assert!(!l.pending && !l.removed);
    assert!(apex_chain::rpc::ws::parse_log(&serde_json::json!({"topics": []}), false).is_none());
}

/// R37: a filter on PoolManager's logs names its pools in topic 1. With no
/// topic-1 list, the filter is topic 0 alone, as before.
#[test]
fn a_filter_with_topic_one_lists_both_positions() {
    let ids = vec![B256::repeat_byte(0xc1), B256::repeat_byte(0x69)];
    let f = LogFilter { addresses: vec![POOL], topics0: vec![SWAP], topics1: ids.clone() };
    let r = subscribe_request(3, &Subscription::Logs(f));
    assert_eq!(r["params"][1]["topics"], json!([[SWAP], ids]));
    let r = subscribe_request(4, &Subscription::PendingLogs(filter()));
    assert_eq!(r["params"][1]["topics"], json!([[SWAP]]));
}


// ------------------------------------------------------------- R43: fallbacks

fn closes() -> Script {
    Script { close_after: true, ..Script::default() }
}

fn heads(n: u64) -> Script {
    Script { pushes: vec![Push { subscription: 1, result: head_json(n) }], ..Script::default() }
}

/// R43: a provider that takes the connection and delivers nothing gives way
/// to the next endpoint. On 2026-11-08 the one provider ran out of prepaid
/// units: its socket closed every session at once for two days, and the lane
/// with it.
#[tokio::test]
async fn an_endpoint_that_delivers_nothing_gives_way_to_the_next() {
    let primary = WsNode::start(vec![closes()]).await;
    let fallback = WsNode::start(vec![heads(7)]).await;
    let feed = WsFeed::new(&primary.url("/v1/ws/key"), subs(), fast()).unwrap().with_fallbacks(&[fallback.url("/")]).unwrap();
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let (handle, mut rx) = feed.spawn(stop);

    assert!(matches!(recv(&mut rx).await, Notification::Reconnected { .. }), "the gap is said first");
    assert!(matches!(recv(&mut rx).await, Notification::Head(h) if h.number == 7));
    assert_eq!(primary.connections(), 1, "one session that delivered nothing was enough");

    stop_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}

/// R43: an endpoint that was delivering is the one reconnected to: one dropped
/// socket does not move a healthy feed to its fallback.
#[tokio::test]
async fn an_endpoint_that_was_delivering_is_reconnected_to() {
    let primary = WsNode::start(vec![Script { close_after: true, ..heads(1) }, heads(2)]).await;
    let fallback = WsNode::start(vec![heads(99)]).await;
    let feed = WsFeed::new(&primary.url("/"), subs(), fast()).unwrap().with_fallbacks(&[fallback.url("/")]).unwrap();
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let (handle, mut rx) = feed.spawn(stop);

    assert!(matches!(recv(&mut rx).await, Notification::Head(h) if h.number == 1));
    assert!(matches!(recv(&mut rx).await, Notification::Reconnected { .. }));
    assert!(matches!(recv(&mut rx).await, Notification::Head(h) if h.number == 2));
    assert_eq!(fallback.connections(), 0);

    stop_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}

/// R43: the first endpoint is the preferred one: when a fallback's session
/// ends, it is the first that is tried again.
#[tokio::test]
async fn after_a_fallback_s_session_the_first_endpoint_is_tried_again() {
    let primary = WsNode::start(vec![closes(), heads(5)]).await;
    let fallback = WsNode::start(vec![Script { close_after: true, ..heads(9) }, heads(99)]).await;
    let feed = WsFeed::new(&primary.url("/"), subs(), fast()).unwrap().with_fallbacks(&[fallback.url("/")]).unwrap();
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let (handle, mut rx) = feed.spawn(stop);

    let mut seen = Vec::new();
    while seen.len() < 2 {
        if let Notification::Head(h) = recv(&mut rx).await {
            seen.push(h.number);
        }
    }
    assert_eq!(seen, vec![9, 5], "the fallback's head, then the first endpoint's");
    assert_eq!(fallback.connections(), 1);

    stop_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}

/// R43: a fallback is held to what the first endpoint is: a websocket URL.
#[test]
fn a_fallback_that_is_not_a_websocket_is_refused() {
    let feed = WsFeed::new("wss://example.invalid/ws", subs(), fast()).unwrap();
    assert!(feed.with_fallbacks(&["https://example.invalid".to_string()]).is_err());
}

// ------------------------------------------------------ R56: a restart asked for

/// R56: the consumer can ask for a fresh session. On 2026-11-28 a publicnode
/// session sent every head and none of the logs from 07:22 UTC, and its socket
/// never dropped, so nothing reconnected it. The session ends, the gap is
/// said, and the next session subscribes again.
#[tokio::test]
async fn a_restart_ends_the_session_and_says_the_gap() {
    let node = WsNode::start(vec![heads(1), heads(2)]).await;
    let feed = WsFeed::new(&node.url("/"), subs(), fast()).unwrap();
    let restart = feed.restarter();
    let stats = feed.stats();
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let (handle, mut rx) = feed.spawn(stop);

    assert!(matches!(recv(&mut rx).await, Notification::Head(h) if h.number == 1));
    restart.request();
    assert!(matches!(recv(&mut rx).await, Notification::Reconnected { .. }), "the gap is said first");
    assert!(matches!(recv(&mut rx).await, Notification::Head(h) if h.number == 2));
    assert_eq!(node.connections(), 2);
    assert_eq!(node.requests().len(), 6, "subscribed to all three again");
    assert_eq!(stats.last_failure().as_deref(), Some("restart asked for"));

    stop_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}

/// R56: a restart ends the session it was asked of. One asked for before a
/// session opened ends nothing: that session is already a fresh one.
#[tokio::test]
async fn a_restart_asked_before_a_session_opens_does_not_end_it() {
    let node = WsNode::start(vec![heads(1), heads(2)]).await;
    let feed = WsFeed::new(&node.url("/"), subs(), fast()).unwrap();
    let restart = feed.restarter();
    restart.request();
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let (handle, mut rx) = feed.spawn(stop);

    assert!(matches!(recv(&mut rx).await, Notification::Head(h) if h.number == 1));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(node.connections(), 1, "the session was not ended");
    assert!(rx.try_recv().is_err(), "and no gap was said");

    stop_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}
