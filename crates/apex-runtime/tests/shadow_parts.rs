//! Task 8.5 R9 — the shadow run's parts (`apex_runtime::shadow`): its
//! configuration, its funnel, its reload queue and the chain it says nothing
//! was sent to. The assembly over the network is R10's to run.

mod support;

use alloy_primitives::{address, b256, Address, B256};
use apex_capture::dispatch::NullDispatcher;
use apex_capture::recover::{ChainOutcomeSource, DispatchGate};
use apex_capture::registry::TicketRegistry;
use apex_capture::revalidate::LastMileCheck;
use apex_capture::signer::{ExecutorAuth, LaneConfig, SignerPool};
use apex_capture::{InMemoryJournal, ManualClock};
use apex_chain::adapter::RejectReason;
use apex_config::Env;
use apex_econ::eligibility::{Clause, Decision, EligibilityContext, EligibilityGate, EligibilityPolicy};
use apex_runtime::plane::{Decline, DispatchLane, Handled, Plane, Ports, SettlementFeed, Suppressed};
use apex_runtime::live::inventory::UniverseFilter;
use apex_runtime::shadow::config::{ShadowConfig, ShadowConfigError, UniverseConfig};
use apex_runtime::shadow::funnel::{decline_label, outcome_label, Funnel};
use apex_runtime::shadow::nothing_sent::{NothingSent, NEVER_SENT};
use apex_runtime::shadow::reload::{ReloadQueue, Work};
use apex_types::cost::GasLimit;
use apex_types::ids::{ChainId, SignerLaneId};
use apex_types::sim::RevertClass;
use apex_types::ticket::{TerminalFailure, TicketOutcome, TicketStatus};
use apex_types::time::{DurationNanos, UnixNanos};
use std::sync::Arc;
use std::time::Duration;
use support::*;

// ------------------------------------------------------------------ config

/// A shadow config whose endpoints name `var`, journalling to `journal`.
fn yaml(var: &str, journal: &str) -> String {
    format!(
        r#"
chain_id: 8453
rpc:
  http: ["https://rpc.example/v1/${{{var}}}"]
  ws: wss://rpc.example/ws/${{{var}}}
inventory: data/base
journal: {journal}
report: var/r.jsonl
misses: var/m.jsonl
race: var/r.jsonl
flashblocks:
  stream: wss://mainnet.flashblocks.base.org/ws
  ledger: var/f.jsonl
armed:
  mode: shadow
  ledger: var/a.jsonl
  verdicts: var/v.jsonl
  max_arms: 16
  rungs: 3
  window_s: 10
  block_time_ms: 2000
  margin_wei: 0
  band_cap_bps: 5
  liquidity_floor_bps: 9800
executor:
  address: "0x00000000000000000000000000000000000000e1"
  code_hash: "0x00000000000000000000000000000000000000000000000000000000000000c0"
  plan_version: 2
signer:
  lane: 1
  key_env: APEX_SECRET_SHADOW_TEST_TRADER
  address: "0x00000000000000000000000000000000000000a1"
  gas_reserve_wei: 1
policy:
  fee_ceiling_wei: 100000000
  min_profit_wei: 1
  slippage_bps_per_hop: 30
  max_evidence_age_blocks: 1800
  max_view_age_ms: 6000
  full_reload_every_s: 900
  report_every_s: 300
  l1_every_blocks: 30
  max_cost_confidence_bps: 10000
  rival_bids: ops/rival-bids.base.json
costs:
  gas_on_failure: 411945
  failure_ppm: 50000
capacity:
  boot_sample_s: 60
  sample_every_s: 900
  sample_for_s: 20
universe:
  max_fee_ppm: 3000
  min_depth_usd: 100000
"#
    )
}

const SECRET: &str = "k3y-that-must-never-print";

/// P0-1: the shipped canary's text without its `armed.sized.executor4`
/// block. That is the rollback of ARMED.md §5f: the lane is the deployed
/// `LeanExecutor3`'s again.
fn without_executor4(text: &str) -> String {
    let start = text.find("    executor4:\n").expect("the shipped executor4 block");
    let last = "      code_hash: \"0x8b25897a700e2cef39a6ce5bd5346347c1755f095864886dc0ff320bb6563be6\"\n";
    let end = start + text[start..].find(last).expect("its code_hash, the block's last line") + last.len();
    format!("{}{}", &text[..start], &text[end..])
}

/// `secrets_only` over one variable, never the process environment.
fn env(var: &str, value: &str) -> Env {
    Env::fixed_secrets([(var.to_string(), value.to_string())])
}

/// **The key is in the endpoint and in no rendering of the config.**
#[test]
fn a_resolved_key_is_held_as_a_secret() {
    let var = "APEX_SECRET_SHADOW_TEST_A";
    let c = ShadowConfig::from_yaml_str(&yaml(var, "var/apex/shadow.journal"), &env(var, SECRET)).unwrap();
    assert_eq!(c.rpc_http[0].expose(), &format!("https://rpc.example/v1/{SECRET}"));
    assert_eq!(c.rpc_ws.expose(), &format!("wss://rpc.example/ws/{SECRET}"));
    assert!(!format!("{c:?}").contains(SECRET), "Debug printed the key");
    assert_eq!(c.signer.key_env, "APEX_SECRET_SHADOW_TEST_TRADER");
    assert_eq!(c.executor.plan_version, 2);
    assert_eq!(c.race, std::path::PathBuf::from("var/r.jsonl"));
    let flashblocks = c.flashblocks.as_ref().expect("the flashblocks section");
    assert_eq!(flashblocks.stream, "wss://mainnet.flashblocks.base.org/ws");
    assert_eq!(flashblocks.ledger, std::path::PathBuf::from("var/f.jsonl"));
    assert!(c.feed.pending_logs, "before Denim, the feed takes pendingLogs");
    assert_eq!((c.armed.max_arms, c.armed.rungs, c.armed.window_s), (16, 3, 10));
    assert_eq!(c.armed.ledger, std::path::PathBuf::from("var/a.jsonl"));
}

/// R36, Denim: `pendingLogs` ends, so the feed is heads and canonical logs.
#[test]
fn after_denim_the_feed_is_heads_and_canonical_logs() {
    use apex_chain::rpc::ws::{LogFilter, Subscription};
    use apex_runtime::shadow::config::FeedConfig;
    use apex_runtime::shadow::subscriptions;
    let f = LogFilter { addresses: vec![address!("00000000000000000000000000000000000000a1")], topics0: vec![B256::repeat_byte(1)], topics1: Vec::new() };
    assert_eq!(
        subscriptions(&FeedConfig { pending_logs: true }, vec![f.clone()]),
        vec![Subscription::NewHeads, Subscription::PendingLogs(f.clone()), Subscription::Logs(f.clone())]
    );
    assert_eq!(subscriptions(&FeedConfig { pending_logs: false }, vec![f.clone()]), vec![Subscription::NewHeads, Subscription::Logs(f.clone())]);
    // R37: the v4 pools' filter is a second pair, and after Denim a second
    // canonical subscription alone.
    let g = apex_runtime::live::feed::v4_filter(&[B256::repeat_byte(0xc1)]).unwrap();
    assert_eq!(
        subscriptions(&FeedConfig { pending_logs: true }, vec![f.clone(), g.clone()]),
        vec![
            Subscription::NewHeads,
            Subscription::PendingLogs(f.clone()),
            Subscription::Logs(f.clone()),
            Subscription::PendingLogs(g.clone()),
            Subscription::Logs(g.clone())
        ]
    );
    assert_eq!(
        subscriptions(&FeedConfig { pending_logs: false }, vec![f.clone(), g.clone()]),
        vec![Subscription::NewHeads, Subscription::Logs(f), Subscription::Logs(g)]
    );

    let var = "APEX_SECRET_SHADOW_TEST_DENIM";
    // R41: a 2 s config that drops pendingLogs is half-flipped, and refused.
    let half = yaml(var, "var/apex/shadow.journal").replace("armed:\n", "feed:\n  pending_logs: false\narmed:\n");
    assert!(matches!(ShadowConfig::from_yaml_str(&half, &env(var, SECRET)), Err(ShadowConfigError::Invalid(m)) if m.contains("feed.pending_logs")));
    let c = ShadowConfig::from_yaml_str(&denim_yaml(var), &env(var, SECRET)).unwrap();
    assert!(!c.feed.pending_logs);
}

/// R41: `yaml` switched to Denim as the Denim files are: 200 ms blocks, no
/// pendingLogs, no flashblocks, and the head-lag bound.
fn denim_yaml(var: &str) -> String {
    yaml(var, "var/apex/shadow.journal")
        .replace("flashblocks:\n  stream: wss://mainnet.flashblocks.base.org/ws\n  ledger: var/f.jsonl\n", "")
        .replace("armed:\n", "feed:\n  pending_logs: false\narmed:\n")
        .replace("  block_time_ms: 2000\n", "  block_time_ms: 200\n  max_head_lag_ms: 1000\n")
}

/// R41: a config is one regime or the other, never half of each. Each refusal
/// names its field.
#[test]
fn a_half_flipped_config_is_refused() {
    let var = "APEX_SECRET_SHADOW_TEST_DENIM";
    let e = env(var, SECRET);
    let base = yaml(var, "var/apex/shadow.journal");
    let denim = denim_yaml(var);
    let refused = |text: String, field: &str| match ShadowConfig::from_yaml_str(&text, &e) {
        Err(ShadowConfigError::Invalid(m)) => assert!(m.contains(field), "{m} should name {field}"),
        other => panic!("{field}: expected a refusal, got {:?}", other.map(|c| c.armed.block_time_ms)),
    };
    refused(denim.replace("feed:\n  pending_logs: false\n", ""), "feed.pending_logs");
    refused(denim.replace("armed:\n", "flashblocks:\n  stream: wss://x/ws\n  ledger: var/f.jsonl\narmed:\n"), "flashblocks");
    refused(denim.replace("  max_head_lag_ms: 1000\n", ""), "armed.max_head_lag_ms");
    refused(denim.replace("max_head_lag_ms: 1000", "max_head_lag_ms: 5001"), "armed.max_head_lag_ms");
    refused(base.replace("armed:\n", "feed:\n  pending_logs: false\narmed:\n"), "feed.pending_logs");
    refused(base.replace("  block_time_ms: 2000\n", "  block_time_ms: 2000\n  max_head_lag_ms: 1000\n"), "armed.max_head_lag_ms");
    refused(base.replace("block_time_ms: 2000", "block_time_ms: 1000"), "armed.block_time_ms");
    let reads = |v: u64| base.replace("  l1_every_blocks: 30\n", &format!("  l1_every_blocks: 30\n  head_reads_every_ms: {v}\n"));
    refused(reads(999), "policy.head_reads_every_ms");
    refused(reads(10_001), "policy.head_reads_every_ms");
    for v in [0, 1_000, 10_000] {
        assert_eq!(ShadowConfig::from_yaml_str(&reads(v), &e).unwrap().policy.head_reads_every_ms, v);
    }
    assert!(!ShadowConfig::from_yaml_str(&base, &e).unwrap().denim());
    let d = ShadowConfig::from_yaml_str(&denim, &e).unwrap();
    assert!(d.denim());
    assert_eq!((d.armed.block_time_ms, d.armed.max_head_lag_ms), (200, 1_000));
}

/// R41.1: since the fork the base files are the Denim configs: the switch's
/// seven fields at their Denim values, and a bound of 50 blocks.
#[test]
fn the_base_configs_are_the_denim_ones() {
    use serde_yaml::Value;
    let ops = format!("{}/../../ops", env!("CARGO_MANIFEST_DIR"));
    let read = |f: &str| -> Value { serde_yaml::from_str(&std::fs::read_to_string(format!("{ops}/{f}")).unwrap()).unwrap() };
    let feed_off: Value = serde_yaml::from_str("pending_logs: false").unwrap();
    let n = |x: u64| Some(Value::from(x));
    for name in ["canary", "shadow"] {
        let v = read(&format!("{name}.base.yaml"));
        let at = |section: &str, key: &str| v.get(section).and_then(|m| m.get(key)).cloned();
        assert_eq!(
            [
                at("armed", "block_time_ms"),
                v.get("feed").cloned(),
                v.get("flashblocks").cloned(),
                at("policy", "l1_every_blocks"),
                at("policy", "max_evidence_age_blocks"),
                at("policy", "head_reads_every_ms"),
                at("armed", "max_head_lag_ms"),
            ],
            [n(200), Some(feed_off.clone()), None, n(300), n(18_000), n(2_000), n(1_000)],
            "{name}.base.yaml"
        );
    }
    let e = env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key");
    for (file, canary) in [("canary.base.yaml", true), ("shadow.base.yaml", false)] {
        let path = format!("{ops}/{file}");
        let c = if canary { ShadowConfig::load_canary(&path, &e) } else { ShadowConfig::load(&path, &e) }.unwrap_or_else(|err| panic!("{file}: {err}"));
        assert!(c.denim(), "{file}");
        assert_eq!(c.armed.window_s * 1_000 / c.armed.block_time_ms, 50, "{file}: the bound is 50 blocks");
    }
}

/// R36, Denim: flashblocks end, and with them the stream and its ledger.
#[test]
fn without_a_flashblocks_section_no_stream_is_opened() {
    let var = "APEX_SECRET_SHADOW_TEST_DENIM";
    let text = yaml(var, "var/apex/shadow.journal")
        .replace("flashblocks:\n  stream: wss://mainnet.flashblocks.base.org/ws\n  ledger: var/f.jsonl\n", "");
    let c = ShadowConfig::from_yaml_str(&text, &env(var, SECRET)).unwrap();
    assert!(c.flashblocks.is_none());
}

/// R26: the engine's settings are bounded.
#[test]
fn the_armed_settings_are_bounded() {
    let var = "APEX_SECRET_SHADOW_TEST_LIVE";
    let text = yaml(var, "var/apex/shadow.journal").replace("max_arms: 16", "max_arms: 0");
    let err = ShadowConfig::from_yaml_str(&text, &env(var, SECRET)).unwrap_err();
    assert!(err.to_string().contains("max_arms 1-64"), "no senders: {err}");
    let six = yaml(var, "var/apex/shadow.journal").replace("rungs: 3", "rungs: 6");
    assert!(ShadowConfig::from_yaml_str(&six, &env(var, SECRET)).is_ok());
    let seven = yaml(var, "var/apex/shadow.journal").replace("rungs: 3", "rungs: 7");
    let err = ShadowConfig::from_yaml_str(&seven, &env(var, SECRET)).unwrap_err();
    assert!(err.to_string().contains("rungs 1-6"), "{err}");
    assert!(ShadowConfig::from_yaml_str(&yaml(var, "var/apex/shadow.journal"), &env(var, SECRET)).is_ok());
}

const ARMED_LIVE: &str = "  liquidity_floor_bps: 9800
  live:
    keys_file: /etc/apex/armed.keys
    sequencer: https://mainnet-sequencer.base.org
    ledger: var/apex/armed-live.jsonl
    kill_file: var/apex/armed.disable";

/// A canary's configuration in armed-live mode, with `section` as its
/// `armed.live`.
fn armed_live(var: &str, section: &str) -> String {
    format!("{}{}", yaml(var, "var/apex/canary.journal"), canary_section())
        .replace("mode: shadow", "mode: live")
        .replace("  liquidity_floor_bps: 9800", section)
}

/// R36: armed-live sends, so it runs only under `apex canary`, and only with
/// its section.
#[test]
fn live_mode_without_its_section_does_not_boot() {
    let var = "APEX_SECRET_SHADOW_TEST_LIVE";
    let e = env(var, SECRET);
    let c = ShadowConfig::canary_from_yaml_str(&armed_live(var, ARMED_LIVE), &e).expect("armed-live under the canary");
    let live = c.armed.live.expect("its section");
    assert_eq!(live.keys_file, std::path::PathBuf::from("/etc/apex/armed.keys"));
    assert_eq!(live.sequencer, "https://mainnet-sequencer.base.org");
    assert_eq!(live.send_rate_per_s, 0, "P1-4: unset, no limit, as before");
    let rated = ShadowConfig::canary_from_yaml_str(&armed_live(var, &format!("{ARMED_LIVE}\n    send_rate_per_s: 10")), &e).unwrap();
    assert_eq!(rated.armed.live.map(|l| l.send_rate_per_s), Some(10), "P1-4: one limit, for both lanes");

    let err = ShadowConfig::canary_from_yaml_str(&armed_live(var, "  liquidity_floor_bps: 9800"), &e).unwrap_err();
    assert!(err.to_string().contains("armed.live"), "{err}");
    let shadow = yaml(var, "var/apex/shadow.journal").replace("mode: shadow", "mode: live").replace("  liquidity_floor_bps: 9800", ARMED_LIVE);
    let err = ShadowConfig::from_yaml_str(&shadow, &e).unwrap_err();
    assert!(err.to_string().contains("apex canary"), "`apex shadow` never sends: {err}");
}

/// One policy: every cap is `armed:`'s, and `armed.live` says only where
/// things are.
#[test]
fn a_cap_in_the_live_section_is_refused() {
    let var = "APEX_SECRET_SHADOW_TEST_LIVE";
    let section = format!("{ARMED_LIVE}\n    max_priority_wei_per_gas: 1");
    let err = ShadowConfig::canary_from_yaml_str(&armed_live(var, &section), &env(var, SECRET)).unwrap_err();
    assert!(matches!(err, ShadowConfigError::Parse(_)), "{err}");
}

#[test]
fn a_money_cap_of_zero_or_out_of_range_is_refused() {
    let var = "APEX_SECRET_SHADOW_TEST_LIVE";
    let e = env(var, SECRET);
    let with = |field: &str, value: &str| {
        armed_live(var, &format!("{ARMED_LIVE}\n  {field}: {value}"))
    };
    for field in ["daily_loss_budget_wei", "max_priority_wei_per_gas", "max_size_wei", "l1_fee_bound_wei", "sender_reserve_wei"] {
        let err = ShadowConfig::canary_from_yaml_str(&with(field, "0"), &e).unwrap_err();
        assert!(err.to_string().contains(field), "{field} 0: {err}");
    }
    let err = ShadowConfig::canary_from_yaml_str(&with("daily_loss_budget_wei", "1000000000000000000"), &e).unwrap_err();
    assert!(err.to_string().contains("daily_loss_budget_wei"), "a whole ETH a day: {err}");
    // R57.2 raised the sized lane's own ceiling, not armed's.
    let err = ShadowConfig::canary_from_yaml_str(&with("daily_loss_budget_wei", "100000000000000001"), &e).unwrap_err();
    assert!(err.to_string().contains("daily_loss_budget_wei"), "a wei over 0.1 ETH: {err}");
    let c = ShadowConfig::canary_from_yaml_str(&with("daily_loss_budget_wei", "20000000000000000"), &e).unwrap();
    assert_eq!(c.armed.daily_loss_budget_wei, 20_000_000_000_000_000);
}

/// An unset placeholder refuses to start, naming the variable — and only
/// `APEX_SECRET_*` names resolve at all.
#[test]
fn an_unresolved_or_unsecret_placeholder_refuses() {
    let unset = env("APEX_SECRET_SHADOW_TEST_OTHER", SECRET);
    let err = ShadowConfig::from_yaml_str(&yaml("APEX_SECRET_SHADOW_TEST_UNSET", "shadow.journal"), &unset).unwrap_err();
    assert!(matches!(&err, ShadowConfigError::Unresolved(_)), "{err}");
    assert!(err.to_string().contains("APEX_SECRET_SHADOW_TEST_UNSET"), "{err}");

    let unsecret = env("SHADOW_TEST_NOT_SECRET", "set");
    let err = ShadowConfig::from_yaml_str(&yaml("SHADOW_TEST_NOT_SECRET", "shadow.journal"), &unsecret).unwrap_err();
    assert!(matches!(err, ShadowConfigError::Unresolved(_)));
}

/// **A parse error never quotes a secret.** A key interpolated into a field of
/// the wrong type is exactly what `serde_yaml` quotes.
#[test]
fn a_parse_error_is_scrubbed_of_every_secret() {
    let var = "APEX_SECRET_SHADOW_TEST_B";
    let text = yaml(var, "shadow.journal").replace("chain_id: 8453", &format!("chain_id: x${{{var}}}"));
    let err = ShadowConfig::from_yaml_str(&text, &env(var, SECRET)).unwrap_err();
    assert!(matches!(&err, ShadowConfigError::Parse(_)), "{err}");
    let shown = err.to_string();
    assert!(!shown.contains(SECRET), "{shown}");
    assert!(shown.contains("***"), "the value was not scrubbed but elided: {shown}");
}

/// Fail closed: an unknown field, another chain, a key outside the secret
/// namespace, a journal not named as a shadow's, a period of zero.
#[test]
fn what_the_run_will_not_do_is_refused() {
    let var = "APEX_SECRET_SHADOW_TEST_C";
    let ok = yaml(var, "var/apex/shadow.journal");
    let refused = |text: String| ShadowConfig::from_yaml_str(&text, &env(var, SECRET)).unwrap_err();
    assert!(ShadowConfig::from_yaml_str(&ok, &env(var, SECRET)).is_ok());

    assert!(matches!(refused(ok.replace("  report_every_s: 300", "  report_every_s: 300\n  reprot_every_s: 1")), ShadowConfigError::Parse(_)));
    for (from, to) in [
        ("chain_id: 8453", "chain_id: 1"),
        ("key_env: APEX_SECRET_SHADOW_TEST_TRADER", "key_env: PRIVATE_KEY"),
        ("journal: var/apex/shadow.journal", "journal: var/apex/tickets.journal"),
        ("report_every_s: 300", "report_every_s: 0"),
        ("full_reload_every_s: 900", "full_reload_every_s: 0"),
        ("l1_every_blocks: 30", "l1_every_blocks: 0"),
        ("boot_sample_s: 60", "boot_sample_s: 0"),
        ("sample_every_s: 900", "sample_every_s: 0"),
        ("sample_for_s: 20", "sample_for_s: 0"),
    ] {
        assert!(matches!(refused(ok.replace(from, to)), ShadowConfigError::Invalid(_)), "{to}");
    }
    assert!(matches!(refused(ok.replace(&format!(r#"["https://rpc.example/v1/${{{var}}}"]"#), "[]")), ShadowConfigError::Invalid(_)));
}

fn canary_section() -> &'static str {
    r#"
canary:
  ledger: var/apex/canary.jsonl
  stop_file: var/apex/canary.stop
  profit_recipient: "0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3"
  loss_cap_wei: 1000000000000000
  max_consecutive_reverts: 5
  max_consecutive_refusals: 2
  max_landed: 100
  receipt_poll_ms: 250
  settle_timeout_ms: 10000
"#
}

/// **R28: each command refuses the other's configuration.** The shadow refuses
/// a canary section (it must stay unable to send); the canary refuses a file
/// without one, and a shadow's journal, which recovery would close as never sent.
#[test]
fn each_command_refuses_the_others_configuration() {
    let var = "APEX_SECRET_SHADOW_TEST_CANARY";
    let shadow = yaml(var, "var/apex/shadow.journal");
    let canary = format!("{}{}", yaml(var, "var/apex/canary.journal"), canary_section());
    let e = env(var, SECRET);
    assert!(ShadowConfig::from_yaml_str(&shadow, &e).is_ok());
    assert!(ShadowConfig::from_yaml_str(&canary.replace("canary.journal", "shadow.journal"), &e).is_err(), "a shadow with a canary section");
    assert!(ShadowConfig::canary_from_yaml_str(&shadow.replace("shadow.journal", "canary.journal"), &e).is_err(), "a canary without one");
    assert!(ShadowConfig::canary_from_yaml_str(&format!("{shadow}{}", canary_section()), &e).is_err(), "a canary on a shadow journal");
    let c = ShadowConfig::canary_from_yaml_str(&canary, &e).expect("a canary config");
    let k = c.canary.expect("the section");
    assert_eq!(k.loss_cap_wei, 1_000_000_000_000_000);
    assert_eq!(k.max_consecutive_reverts, 5);
}

/// Review focus 4: the canary's tripwire fires only beyond its own sends.
#[test]
fn the_canary_tripwire_fires_only_beyond_our_sends() {
    use apex_runtime::shadow::nonce_beyond_ours;
    assert!(!nonce_beyond_ours(10, 10, 0));
    assert!(!nonce_beyond_ours(10, 10, 1), "the view lags our send: not a theft");
    assert!(!nonce_beyond_ours(10, 11, 1));
    assert!(nonce_beyond_ours(10, 12, 1));
}

/// R36: armed-live's files are where the service can read them and where a
/// new revision's archive of `var/apex` does not move them. A boot without
/// the live ledger would forget the day's spend and every pending nonce.
#[test]
fn the_armed_live_files_live_outside_the_archived_run_directory() {
    let path = format!("{}/../../ops/canary.base.yaml", env!("CARGO_MANIFEST_DIR"));
    let c = ShadowConfig::load_canary(&path, &env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key")).unwrap();
    let live = c.armed.live.expect("armed.live");
    for p in [c.armed.targets.expect("targets"), c.armed.moves.expect("moves"), live.keys_file, live.ledger, live.kill_file] {
        assert!(p.starts_with("var/armed"), "{} must be under var/armed (the unit's ReadWritePaths, outside var/apex)", p.display());
    }
    let unit = std::fs::read_to_string(format!("{}/../../ops/host/apex-targets.service", env!("CARGO_MANIFEST_DIR"))).unwrap();
    assert!(unit.contains("--out /opt/apex/var/armed/targets.json"), "the census writes where the canary reads");
    assert!(unit.contains("--live-ledger /opt/apex/var/armed/armed-live.jsonl"));
}

/// R28: the shipped canary configuration, as the host will run it.
#[test]
fn the_shipped_canary_config_parses() {
    let path = format!("{}/../../ops/canary.base.yaml", env!("CARGO_MANIFEST_DIR"));
    let c = ShadowConfig::load_canary(&path, &env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key")).unwrap();
    let k = c.canary.as_ref().expect("a canary section");
    assert_eq!(k.loss_cap_wei, 1_000_000_000_000_000);
    assert_eq!((k.max_consecutive_reverts, k.max_consecutive_refusals, k.max_landed), (5, 2, 100));
    assert_eq!((k.receipt_poll_ms, k.settle_timeout_ms), (250, 10_000));
    assert_eq!(k.profit_recipient, address!("69D54e5fC0b9325D7250f0D0A11690327A3dd8A3"));
    // R32.1 (operator, 2026-10-21): sends go to Base's sequencer, BlockPI when
    // the sequencer has not taken them.
    assert_eq!(k.send_url.as_deref(), Some("https://mainnet-sequencer.base.org"));
    assert_eq!(c.signer.gas_reserve_wei, 100_000_000_000_000);
    assert_eq!(c.policy.max_cost_confidence_bps, 1_000, "a live run keeps the default");
    // R31: the tip is bid against the rivals measured on our gaps, and the
    // shipped measurement loads.
    assert_eq!(c.policy.rival_bids, std::path::PathBuf::from("ops/rival-bids.base.json"));
    let bids = apex_runtime::econ::RivalBids::load(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(&c.policy.rival_bids))
        .expect("the shipped rival bids load");
    assert!(bids.len() >= 100, "{} rival bids", bids.len());
    assert!(c.journal.to_str().unwrap().contains("canary"));
    // R37: armed-live, every cap here. The pilot (the roadmap of 2026-12-21,
    // step 5): R39 stops sending (`armed.mode: shadow`, its executor and caps
    // kept) and the sized lane sends alone.
    let a = &c.armed;
    assert_eq!(a.mode, apex_runtime::shadow::config::ArmedMode::Shadow, "the pilot: R39 is off");
    assert_eq!(c.live_lane(), Some(apex_runtime::shadow::config::Lane::Sized), "the pilot: the sized lane sends alone");
    assert_eq!(a.bid_model, apex_runtime::armed::bid::BidModel::BestBid, "R38: best_bid sends until the operator switches");
    assert_eq!(a.targets.as_deref(), Some(std::path::Path::new("var/armed/targets.json")));
    assert_eq!((a.daily_loss_budget_wei, a.max_priority_wei_per_gas), (10_000_000_000_000_000, 20_000_000_000));
    assert_eq!((a.max_size_wei, a.l1_fee_bound_wei, a.sender_reserve_wei), (5_000_000_000_000_000_000, 1_000_000_000_000, 200_000_000_000_000));
    let live = a.live.as_ref().expect("armed.live");
    assert_eq!(live.sequencer, "https://mainnet-sequencer.base.org");
    // P1-4: under the 13 a second the sequencer answered with 429, for both
    // lanes, their windows spread by slot.
    assert_eq!(live.send_rate_per_s, 10);
    // R43: the sized lane is its spike senders alone, with its own day's
    // budget. The pilot: it sends alone, from a key file holding exactly its
    // three funded spike keys (the boot wants one key a slot, lane_keys).
    assert_eq!(live.keys_file, std::path::PathBuf::from("var/armed/armed-pilot.keys"));
    let sz = a.sized.as_ref().expect("armed.sized");
    assert_eq!(sz.mode, apex_runtime::shadow::config::ArmedMode::Live);
    // The pilot: every pending arm holds its whole gas limit at its fee, and
    // P0-5's bootstrap lets each tier group use all its senders until 30 live
    // fires stand behind it (MIN_RATE_FIRES).
    assert_eq!(sz.reserve, apex_runtime::armed::sized::Reserve::WorstCase);
    assert_eq!(sz.calibration.as_ref().map(|c| c.bootstrap_fires), Some(apex_runtime::armed::calibration::MIN_RATE_FIRES));
    // Plan step 9's first tranche (the operator, 2026-11-29): three senders,
    // funded under 1 ETH; R63: for a route on two hooked pools at 125 gwei.
    assert_eq!(sz.max_senders, 3);
    assert_eq!(sz.tiers.iter().map(|t| t.senders).sum::<usize>(), sz.max_senders, "the spike tiers hold every sender");
    assert_eq!(sz.live_ledger.as_deref(), Some(std::path::Path::new("var/armed/armed-live-sized.jsonl")));
    // R57.1 (the operator, 2026-11-29): 45% of the net a fire is expected to
    // open; the tranche's one tier under 125 gwei (R63), on a 1.0 ETH day's
    // budget.
    assert_eq!(sz.daily_loss_budget_wei, Some(1_000_000_000_000_000_000));
    let tiers: Vec<_> = sz.spike_tiers(a).iter().map(|t| (t.least_net_wei, t.bid_share_bps, t.cap_wei_per_gas, t.senders)).collect();
    assert_eq!(tiers, [(47_000_000_000_000_000, 4_500, 125_000_000_000, 3)]);
    // R63 (the operator, 2026-11-29): R62's first boot gave two of the three
    // senders USDC/cbBTC on two hooked Slipstream pools, armed at 2,597,500
    // gas (16 steps) and bid at the cap. Live holds a sender's balance to
    // gas limit x (2 x base fee + bid) + l1_fee_bound_wei + sender_reserve_wei;
    // at 150 gwei that is 0.390 ETH, over the tranche's 0.331, and the fire
    // would skip as `balance`. Under the tier's cap it fits, with room for a
    // base fee up to 1 gwei.
    let funded: u128 = {
        let tranche = std::fs::read_to_string(format!("{}/../../ops/armed-senders-tranche.example.json", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let v: serde_json::Value = serde_json::from_str(&tranche).unwrap();
        v["amount_wei"].as_str().unwrap().parse().unwrap()
    };
    assert_eq!(funded, 331_000_000_000_000_000, "the tranche's funding");
    let two_hooked_gas: u128 = 2_597_500;
    for t in sz.spike_tiers(a) {
        let worst = two_hooked_gas * (2 * 1_000_000_000 + t.cap_wei_per_gas) + a.l1_fee_bound_wei + a.sender_reserve_wei;
        assert!(worst <= funded, "a two-hooked-pool arm at {} wei/gas needs {worst} wei, over the {funded} funded", t.cap_wei_per_gas);
    }
    // The pilot's worst case: every sender pending at once on such an arm, at
    // its cap over a 1 gwei base fee, still fits the day's budget, so the
    // reserve never holds back the third sender on that route.
    let pending: u128 = sz.spike_tiers(a).iter().map(|t| t.senders as u128 * two_hooked_gas * (2 * 1_000_000_000 + t.cap_wei_per_gas)).sum();
    assert!(pending <= sz.daily_loss_budget_wei.unwrap(), "{pending} wei pending, over the day's budget");
    // R57.3: the spike tiers walk the executor's sixteen steps.
    assert!(sz.spike_tiers(a).iter().all(|t| t.max_steps == 16));
    // P0-6: no trigger floor is enforced until the evaluator's sweep has
    // chosen one (ARMED.md §5h).
    assert_eq!(sz.trigger_liquidity_floor_bps, None);
    // R51 (the operator, 2026-11-21): the lane shadows LeanExecutor3's
    // revision, which composes a v4 pool's protocol fee; R43's deployed
    // LeanExecutor3 (0xf7E3…17Da) refuses those pools, so the lane no longer
    // names it. R60: the revision also trades native-ETH v4 pools (hop kind
    // 5). R62: the owner deployed the revision (2026-11-29, block
    // 63,697,396, nonce 112): its address, and no pre-deploy runtime_code, in
    // the evaluator's file too.
    assert_eq!(sz.executor3.address, address!("840EcdbD177Ae5F38D7A5d6F26cF1a1C2e08E847"), "the owner's deploy, nonce 112");
    assert_eq!(sz.executor3.code_hash, b256!("0eba3073041537a18b901498fc565feadc09969ef723c6ed5dd25424e05ef995"), "the deployed code's");
    assert_eq!(sz.executor3.runtime_code, None, "deployed: the boot reads the chain's code");
    // P0-1 (the operator, 2026-12-06 and 12-07): the lane is LeanExecutor4's,
    // which the owner deployed at nonce 116: its address and printed hash, and
    // no pre-deploy runtime_code, in the evaluator's file too (ARMED.md §5f).
    let e4 = sz.executor4.as_ref().expect("armed.sized.executor4");
    assert_eq!(e4.address, address!("874CfdbE5487051AA37c260b3b5540BA7928f8b2"), "the owner's deploy, nonce 116");
    assert_eq!(e4.code_hash, b256!("8b25897a700e2cef39a6ce5bd5346347c1755f095864886dc0ff320bb6563be6"), "the deployed code's");
    assert_eq!(e4.runtime_code, None, "deployed: the boot reads the chain's code");
    assert_eq!(sz.lane_executor().0, "armed.sized.executor4");
    // Everything else is the shadow's.
    let shadow = ShadowConfig::load(&path.replace("canary", "shadow"), &env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key")).unwrap();
    assert_eq!((&c.executor, &c.universe), (&shadow.executor, &shadow.universe));
    assert_eq!(shadow.armed.sized.as_ref().map(|s| &s.executor3), Some(&sz.executor3), "the evaluator simulates the same code");
    assert_eq!(shadow.armed.sized.as_ref().and_then(|s| s.executor4.as_ref()), Some(e4), "and LeanExecutor4's");
    assert_eq!(shadow.armed.sized.as_ref().map(|s| s.trigger_liquidity_floor_bps), Some(None), "P0-6: the shadow measures its floors");
    // The pilot (plan step 13, after setExecutors for its senders and their
    // funding): the lane sends to the deployed LeanExecutor4. The rollback,
    // without executor4, is the deployed LeanExecutor3's lane, and may stay
    // live.
    let live = std::fs::read_to_string(&path).unwrap();
    assert!(live.contains("  sized:\n    mode: live\n"), "the pilot: the sized lane is live");
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("canary.yaml");
    std::fs::write(&at, without_executor4(&live)).unwrap();
    let back = ShadowConfig::load_canary(at.to_str().unwrap(), &env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key")).unwrap();
    assert_eq!(back.armed.sized.as_ref().map(|s| s.lane_executor().0), Some("armed.sized.executor3"), "the rollback");
    let went = ShadowConfig::load_canary(&path, &env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key")).unwrap();
    assert_eq!(went.armed.sized.as_ref().map(|s| s.mode), Some(apex_runtime::shadow::config::ArmedMode::Live));
    assert_eq!(went.armed.sized.as_ref().map(|s| s.lane_executor().1.address), Some(e4.address), "it sends to LeanExecutor4");
    // P0-5: live, the lane is held to its calibration: the file the evaluator
    // writes with the shadow's config, of the sends this lane's worker makes.
    let cal = went.armed.sized.as_ref().and_then(|s| s.calibration.clone()).expect("armed.sized.calibration");
    let path_of = |p: &str| std::path::PathBuf::from(p);
    assert_eq!((cal.file.clone(), cal.days, cal.max_age_s, cal.live_ledger.clone()), (path_of("var/apex/armed-sized-calibration.json"), 14, 3_600, None));
    // Plan step 13: the sized lane live alone (R39 off) writes
    // armed.live.ledger, so the evaluator's live_ledger names it in the same
    // change (ARMED.md §5g); otherwise the canary takes the file as no
    // evidence and each group sends from one sender.
    assert_eq!(went.sized_live_ledger(), Some(std::path::Path::new("var/armed/armed-live.jsonl")), "alone: armed.live.ledger");
    assert_eq!(went.evidence_ledger(), went.sized_live_ledger());
    let evaluator = shadow.armed.sized.as_ref().and_then(|s| s.calibration.clone()).expect("the evaluator's armed.sized.calibration");
    assert_eq!(evaluator.file, cal.file, "one file: the evaluator writes it, the canary reads it");
    assert_eq!(shadow.evidence_ledger(), went.evidence_ledger(), "the evaluator reads the pilot's sends");
    assert_eq!(shadow.sized_live_ledger(), None, "the shadow sends nothing");
    // R39 back beside it, the lane writes its own ledger, and the evaluator's
    // live_ledger goes back with it.
    let both = live.replacen("armed:\n  mode: shadow\n", "armed:\n  mode: live\n", 1);
    assert_ne!(both, live);
    std::fs::write(&at, &both).unwrap();
    let beside = ShadowConfig::load_canary(at.to_str().unwrap(), &env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key")).unwrap();
    assert_eq!(beside.sized_live_ledger(), Some(std::path::Path::new("var/armed/armed-live-sized.jsonl")), "both live: its own ledger");
    assert_ne!(shadow.evidence_ledger(), beside.sized_live_ledger(), "the shipped evaluator reads the pilot's ledger");
    let shadow_text = std::fs::read_to_string(path.replace("canary", "shadow")).unwrap();
    let evaluator_line = "      live_ledger: var/armed/armed-live.jsonl\n";
    let shadow_both = shadow_text.replacen(evaluator_line, "      live_ledger: var/armed/armed-live-sized.jsonl\n", 1);
    assert_ne!(shadow_both, shadow_text);
    let shadow_both = ShadowConfig::from_yaml_str(&shadow_both, &env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key")).unwrap();
    assert_eq!(shadow_both.evidence_ledger(), beside.sized_live_ledger(), "changed, it reads the lane's sends");
    let block = "    calibration:\n      file: var/apex/armed-sized-calibration.json\n      bootstrap_fires: 30\n";
    for (text, why) in [
        (live.replacen(block, "", 1), "needs armed.sized.calibration"),
        (live.replacen(block, &format!("{block}      live_ledger: var/armed/armed-live-sized.jsonl\n"), 1), "the ledger the lane's worker writes"),
        (live.replacen(block, "    calibration:\n      file: var/armed/armed-live-sized.jsonl\n", 1), "a file of its own"),
        (live.replacen(block, &format!("{block}      days: 0\n"), 1), "days 1-60"),
        (live.replacen(block, "    calibration:\n      file: var/apex/armed-sized-calibration.json\n      bootstrap_fires: 1001\n", 1), "bootstrap_fires"),
    ] {
        assert_ne!(text, live);
        std::fs::write(&at, &text).unwrap();
        let refused = ShadowConfig::load_canary(at.to_str().unwrap(), &env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key")).unwrap_err();
        assert!(matches!(&refused, ShadowConfigError::Invalid(m) if m.contains(why)), "{why}: {refused:?}");
    }
    let hash_line = "      code_hash: \"0x0eba3073041537a18b901498fc565feadc09969ef723c6ed5dd25424e05ef995\"\n";
    let pre_deploy = live.replacen(hash_line, &format!("{hash_line}      runtime_code: var/armed/LeanExecutor3.runtime.hex\n"), 1);
    assert_ne!(pre_deploy, live);
    std::fs::write(&at, pre_deploy).unwrap();
    let refused = ShadowConfig::load_canary(at.to_str().unwrap(), &env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key")).unwrap_err();
    assert!(matches!(&refused, ShadowConfigError::Invalid(m) if m.contains("runtime_code")), "{refused:?}");
}

/// P0-1: `armed.sized.executor4` makes the lane `LeanExecutor4`'s: the
/// executor its arms are built for and sent to, and the code checked at
/// boot. Unset, the lane is `LeanExecutor3`'s as before. Its address must be
/// its own, and a live lane sends only to a deployed one.
#[test]
fn executor4_makes_the_sized_lane_lean_executor4s() {
    use apex_runtime::shadow::config::{ArmedMode, Lane};
    let e4 = "0x00000000000000000000000000000000000000e4";
    let block = |address: &str| {
        format!("    executor4:\n      address: \"{address}\"\n      code_hash: \"0x00000000000000000000000000000000000000000000000000000000000000c4\"\n")
    };
    let var = "APEX_SECRET_SHADOW_TEST_EXECUTOR4";
    let e = env(var, SECRET);
    let base = denim_yaml(var);
    let with = |section: &str| base.replace("executor:\n  address", &format!("{section}executor:\n  address"));
    let sized = "  sized:\n    mode: shadow\n    ledger: var/s.jsonl\n    verdicts: var/sv.jsonl\n    executor3:\n      address: \"0x00000000000000000000000000000000000000e3\"\n      code_hash: \"0x00000000000000000000000000000000000000000000000000000000000000c3\"\n";
    let c = ShadowConfig::from_yaml_str(&with(&format!("{sized}{}", block(e4))), &e).unwrap();
    let s = c.armed.sized.clone().expect("the section");
    let (name, lane) = s.lane_executor();
    assert_eq!((name, format!("{:#x}", lane.address)), ("armed.sized.executor4", e4.to_string()));
    assert!(s.check_lane_executor_hash(lane.code_hash).is_ok());
    let wrong = s.check_lane_executor_hash(B256::repeat_byte(1)).unwrap_err();
    assert!(wrong.contains("armed.sized.executor4"), "{wrong}");
    let mut flipped = c.clone();
    flipped.armed.sized.as_mut().unwrap().mode = ArmedMode::Live;
    assert_eq!(flipped.live_lane(), Some(Lane::Sized));
    assert_eq!(format!("{:#x}", flipped.armed_executor()), e4, "the live lane sends to LeanExecutor4");
    let three = ShadowConfig::from_yaml_str(&with(sized), &e).unwrap().armed.sized.unwrap();
    assert_eq!((three.executor4.as_ref(), three.lane_executor().0), (None, "armed.sized.executor3"), "unset: LeanExecutor3's lane");

    let refused = |text: String, field: &str| match ShadowConfig::from_yaml_str(&text, &e) {
        Err(ShadowConfigError::Invalid(m)) => assert!(m.contains(field), "{m} should name {field}"),
        other => panic!("{field}: expected a refusal, got {:?}", other.map(|c| c.armed.sized)),
    };
    refused(with(&format!("{sized}{}", block("0x00000000000000000000000000000000000000e3"))), "armed.sized.executor4");
    let shared = format!(
        "  executor2:\n    address: \"{e4}\"\n    code_hash: \"0x00000000000000000000000000000000000000000000000000000000000000c2\"\n{sized}{}",
        block(e4)
    );
    refused(with(&shared), "armed.sized.executor4");

    // The shipped canary, live (the pilot): it loads and sends to the
    // deployed LeanExecutor4; carrying runtime_code beside it, it is refused.
    let path = format!("{}/../../ops/canary.base.yaml", env!("CARGO_MANIFEST_DIR"));
    let live = std::fs::read_to_string(&path).unwrap();
    let hash_line = "      code_hash: \"0x8b25897a700e2cef39a6ce5bd5346347c1755f095864886dc0ff320bb6563be6\"\n";
    assert!(live.contains("  sized:\n    mode: live\n"), "the pilot: the sized lane is live");
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("canary.yaml");
    std::fs::write(&at, &live).unwrap();
    let keys = env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key");
    let went = ShadowConfig::load_canary(at.to_str().unwrap(), &keys).unwrap();
    let sz = went.armed.sized.as_ref().unwrap();
    assert_eq!(format!("{:#x}", sz.lane_executor().1.address), "0x874cfdbe5487051aa37c260b3b5540ba7928f8b2");
    let pre_deploy = live.replacen(hash_line, &format!("{hash_line}      runtime_code: var/armed/LeanExecutor4.runtime.hex\n"), 1);
    assert_ne!(pre_deploy, live);
    std::fs::write(&at, pre_deploy).unwrap();
    let refused = ShadowConfig::load_canary(at.to_str().unwrap(), &keys).unwrap_err();
    assert!(matches!(&refused, ShadowConfigError::Invalid(m) if m.contains("armed.sized.executor4.runtime_code")), "{refused:?}");
}

/// R31: a run that names no rival bids is refused: it would bid nothing.
#[test]
fn a_run_without_rival_bids_is_refused() {
    let var = "APEX_SECRET_SHADOW_TEST_TIP";
    let text = yaml(var, "var/apex/shadow.journal").replace("rival_bids: ops/rival-bids.base.json", "rival_bids: \"\"");
    assert!(matches!(ShadowConfig::from_yaml_str(&text, &env(var, SECRET)), Err(ShadowConfigError::Invalid(_))));
}

/// **The shipped file parses**, names a shadow journal, and keeps its secrets
/// in placeholders.
#[test]
fn the_shipped_config_parses() {
    let path = format!("{}/../../ops/shadow.base.yaml", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("${APEX_SECRET_BLOCKPI_KEY}"));
    let c = ShadowConfig::load(&path, &env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key")).unwrap();
    assert_eq!(c.chain_id, 8453);
    assert_eq!(c.signer.key_env, "APEX_SECRET_TRADER_KEY");
    assert!(c.journal.to_str().unwrap().contains("shadow"));
    // R29: the lean executor, deployed by the owner 2026-10-19; the code hash
    // read back from the chain. The canary's is the same (above).
    assert_eq!(c.executor.address, address!("d25BD9A60113728a2ECb9FdC9392Cde8D906f2c5"));
    assert_eq!(c.executor.code_hash, b256!("b513cb0f22d3bf302747f47a6dfb118b5d5f824bd1794925d481a28a8a46336a"));
    assert_eq!(c.executor.plan_version, apex_exec::lean::LEAN_PLAN_VERSION);
    // Operator decision, 2026-10-06: the shadow refuses only a trade its
    // worst-case gas would leave unprofitable.
    assert_eq!(c.policy.max_cost_confidence_bps, 10_000);
    // R31: the shadow bids as the canary does.
    assert_eq!(c.policy.rival_bids, std::path::PathBuf::from("ops/rival-bids.base.json"));
    // R54: the evaluator holds bids to the validity pool's floor of 11-20..21;
    // P0-3: and the engines and the live worker with it, under its new name.
    assert_eq!(c.armed.validity_floor_wei_per_gas, 200_000_000);
    // R20: the shadow prices the deep pools the census's 500 ppm left out.
    // R30 (operator, 2026-10-20): a $50k floor on the refreshed inventories.
    assert_eq!(
        c.universe,
        UniverseConfig { max_fee_ppm: 3_000, min_depth_usd: 50_000, v4_hooks: Some("ops/v4-hooks.base.json".into()) }
    );
    // R26.3: every rung, up to 200 ticks past the threshold, for spikes.
    assert_eq!(c.armed.rungs, 6);
    // R27.3: the heavy flashblock subscription is sampled hourly. BlockPI
    // charges by the byte, and it was a sixth of the host's traffic.
    assert_eq!((c.capacity.boot_sample_s, c.capacity.sample_every_s, c.capacity.sample_for_s), (60, 3_600, 20));
}

/// **The run sets its own universe filter (R20).** The shadow's config names
/// the fee ceiling and depth floor; the census's 500 ppm stays the default.
#[test]
fn the_universe_filter_is_the_runs_to_set() {
    let var = "APEX_SECRET_SHADOW_TEST_UNI";
    let c = ShadowConfig::from_yaml_str(&yaml(var, "var/apex/shadow.journal"), &env(var, SECRET)).unwrap();
    assert_eq!(c.universe.filter(), UniverseFilter { max_fee_ppm: 3_000, min_depth_usd: 100_000.0 });

    // A ceiling of zero admits no pool: refused, not run empty.
    let text = yaml(var, "var/apex/shadow.journal").replace("max_fee_ppm: 3000", "max_fee_ppm: 0");
    assert!(matches!(ShadowConfig::from_yaml_str(&text, &env(var, SECRET)), Err(ShadowConfigError::Invalid(_))));
}

/// **The shadow sets its own cost-confidence cap; everything else is the
/// default.** The first trade ever to pass Tier 2 in the block being built —
/// ticket 46, 2026-10-06, half a cent expected, still profitable at p99 gas —
/// was refused at the default's 1,000 bps with a width of 1,629. The operator
/// relaxed the cap for the shadow only, to 10,000 bps: a width as large as the
/// whole profit. A live run keeps the default.
#[test]
fn the_shadow_sets_its_own_cost_confidence_cap() {
    let var = "APEX_SECRET_SHADOW_TEST_CAP";
    let c = ShadowConfig::from_yaml_str(&yaml(var, "var/apex/shadow.journal"), &env(var, SECRET)).unwrap();
    let shadow = c.policy.eligibility();
    assert_eq!(shadow, EligibilityPolicy { max_cost_confidence_bps: 10_000, ..EligibilityPolicy::default() });

    let ticket_46 = EligibilityContext {
        expected_net_ev_wei: 1_841_315_099_078,
        robustness_margin_bps: 5_000,
        state_age: DurationNanos(100_000_000),
        simulation_tier: 2,
        execution_path_healthy: true,
        flash_liquidity_available: true,
        route_authorization_valid: true,
        cost_confidence_bps: 1_629,
        probability_of_profit_ppm: 900_000,
    };
    assert_eq!(
        EligibilityGate::evaluate(&ticket_46, &EligibilityPolicy::default()),
        Decision::Reject { clause: Clause::CostEstimateConfidence }
    );
    assert_eq!(EligibilityGate::evaluate(&ticket_46, &shadow), Decision::Admit);
}

// ------------------------------------------------------------------ funnel

/// **Declines are keyed fine enough to answer the run's questions**: a Tier 2
/// failure by its class, a risk refusal by its rule, a last-mile refusal by
/// its check, a chain refusal by its reason.
#[test]
fn a_decline_is_labelled_by_its_reason_and_what_refused_it() {
    let cases = [
        (Decline::SimulationFailed { class: Some(RevertClass::MinOutNotMet) }, "SIM_FAIL/MinOutNotMet"),
        (Decline::SimulationFailed { class: None }, "SIM_FAIL/no_result"),
        (Decline::RiskRefused { rule: "probability_of_profit (§2.1)".into() }, "RISK_FAIL/probability_of_profit (§2.1)"),
        (Decline::Revalidation(LastMileCheck::ExecutorFingerprint), "RISK_FAIL/executor_fingerprint"),
        (
            Decline::ChainRejected(RejectReason::NoSafeGasLimit { needed: GasLimit(777_649), largest_window: 0 }),
            "EARLIEST_FLASHBLOCK_TOO_LATE/NoSafeGasLimit",
        ),
        (Decline::NoProfitableSize, "LOW_EV/NoProfitableSize"),
        (Decline::StaleState { age: apex_types::time::DurationNanos(0) }, "STALE_STATE/StaleState"),
        (Decline::VenueUnverified { detail: "x".into() }, "VENUE_DISABLED/VenueUnverified"),
        (Decline::DispatchGateShut, "RISK_FAIL/DispatchGateShut"),
    ];
    for (d, label) in cases {
        assert_eq!(decline_label(&d), label);
    }
}

#[test]
fn an_outcome_is_labelled_by_what_it_was() {
    let shadow = |in_time| TicketOutcome::ShadowDispatched {
        stage: TicketStatus::Acknowledged,
        at: UnixNanos(1),
        in_time,
        waived: vec![],
    };
    assert_eq!(outcome_label(&shadow(true)), "shadow_dispatched/in_time");
    assert_eq!(outcome_label(&shadow(false)), "shadow_dispatched/late");
    let failed = TicketOutcome::ExplicitFailure {
        code: TerminalFailure::RiskRejected { rule: "r".into() },
        at: UnixNanos(1),
        state: Box::new(fingerprint(1, 1)),
        cause: "c".into(),
    };
    assert_eq!(outcome_label(&failed), "failed/RiskRejected");
}

#[test]
fn the_funnel_counts_every_handled_outcome() {
    let f = Funnel::default();
    f.event();
    f.event();
    f.skipped_unverified();
    f.record(&[
        Handled::Declined(Decline::NoProfitableSize),
        Handled::Declined(Decline::NoProfitableSize),
        Handled::Declined(Decline::SimulationFailed { class: Some(RevertClass::Unknown) }),
        Handled::Suppressed(Suppressed { commitment: B256::ZERO }),
        Handled::Redelivered { chain: ChainId::BASE, at: recorded_stream()[0].at },
    ]);
    let c = f.counts();
    assert_eq!((c.events, c.skipped_unverified, c.suppressed, c.redelivered), (2, 1, 1, 1));
    assert_eq!(c.declined.get("LOW_EV/NoProfitableSize"), Some(&2));
    assert_eq!(c.declined.get("SIM_FAIL/Unknown"), Some(&1));
    assert!(c.closed.is_empty());
}

// ------------------------------------------------------------------ reload queue

const A: Address = address!("00000000000000000000000000000000000000a1");
const B: Address = address!("00000000000000000000000000000000000000b2");

/// **Coalesced**: requests merge into one reload, a full request swallows the
/// pools beside it, and a take leaves nothing behind.
#[test]
fn requests_coalesce_into_one_reload() {
    let q = ReloadQueue::default();
    assert_eq!(q.take(), None);
    q.request([B, A]);
    q.request([A]);
    assert_eq!(q.take(), Some(Work::Pools(vec![A, B])));
    assert_eq!(q.take(), None);

    q.request([A]);
    q.request_full();
    q.request([B]);
    assert_eq!(q.take(), Some(Work::Full));
    assert_eq!(q.take(), None, "the pools beside a full reload are part of it");
}

/// A request made before the reload task waits is not lost.
#[tokio::test]
async fn a_request_before_the_wait_is_not_lost() {
    let q = Arc::new(ReloadQueue::default());
    q.request([A]);
    let got = tokio::time::timeout(Duration::from_secs(1), q.next()).await.expect("woken");
    assert_eq!(got, Work::Pools(vec![A]));

    let waiter = {
        let q = Arc::clone(&q);
        tokio::spawn(async move { q.next().await })
    };
    tokio::task::yield_now().await;
    q.request_full();
    assert_eq!(tokio::time::timeout(Duration::from_secs(1), waiter).await.unwrap().unwrap(), Work::Full);
}

/// R56.1: a failed reload is asked for again after a wait of half a second,
/// doubling to ten. On 2026-11-28 the canary's boot asked again at every head,
/// about twice a second, for two minutes, and each try met publicnode's 429s.
#[test]
fn a_failed_reload_waits_half_a_second_doubling_to_ten() {
    let q = ReloadQueue::default();
    let waits: Vec<Duration> = (0..7).map(|_| q.failed(Work::Full)).collect();
    let ms = |n| Duration::from_millis(n);
    assert_eq!(waits, [ms(500), ms(1_000), ms(2_000), ms(4_000), ms(8_000), ms(10_000), ms(10_000)]);
}

/// The failed work is asked for again, and what is asked for meanwhile goes
/// with it.
#[test]
fn a_failed_reload_keeps_its_work_and_new_requests_join_it() {
    let q = ReloadQueue::default();
    q.failed(Work::Pools(vec![B]));
    q.request([A]);
    assert_eq!(q.take(), Some(Work::Pools(vec![A, B])));

    q.failed(Work::Full);
    q.request([A]);
    assert_eq!(q.take(), Some(Work::Full));
}

/// Nothing is taken until the wait has passed.
#[tokio::test(start_paused = true)]
async fn the_next_reload_waits_out_the_gap() {
    let q = ReloadQueue::default();
    let t0 = tokio::time::Instant::now();
    assert_eq!(q.failed(Work::Pools(vec![A])), Duration::from_millis(500));
    assert!(tokio::time::timeout(Duration::from_millis(499), q.next()).await.is_err(), "taken inside the wait");
    assert_eq!(q.next().await, Work::Pools(vec![A]));
    assert_eq!(t0.elapsed(), Duration::from_millis(500));
}

/// A reload that succeeds ends the wait, and the next failure waits half a
/// second again.
#[tokio::test(start_paused = true)]
async fn a_reload_that_succeeds_starts_the_waits_over() {
    let q = ReloadQueue::default();
    for _ in 0..3 {
        q.failed(Work::Full);
    }
    q.succeeded();
    let t0 = tokio::time::Instant::now();
    assert_eq!(q.next().await, Work::Full);
    assert_eq!(t0.elapsed(), Duration::ZERO, "no wait after a success");
    assert_eq!(q.failed(Work::Full), Duration::from_millis(500));
}

// ------------------------------------------------------------------ nothing sent

/// **Recovery says what is true of a shadow journal**: nothing was sent, at
/// whatever stage the ticket stopped.
#[test]
fn recovery_closes_a_shadow_ticket_as_never_sent() {
    for status in [TicketStatus::Simulated, TicketStatus::Signed, TicketStatus::Dispatching, TicketStatus::Acknowledged] {
        let t = ticket_at(status);
        match NothingSent::default().resolve(&t).unwrap() {
            TicketOutcome::ExplicitFailure { code: TerminalFailure::Abandoned { at_status }, cause, state, .. } => {
                assert_eq!(at_status, status);
                assert_eq!(cause, NEVER_SENT);
                assert_eq!(*state, t.state_fingerprint);
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn settlement_is_refused_and_counted() {
    let n = NothingSent::default();
    assert!(matches!(n.observe(B256::ZERO).await, Err(Decline::ChainUnavailable { .. })));
    assert!(n.observe(B256::ZERO).await.is_err());
    assert_eq!(n.asked(), 2);
}

// ------------------------------------------------------------------ universe

/// **The pools a WETH cycle can use**, on the venues the executor can reach,
/// and a USDC pair's only where the census targets them (R37): every USDC pair
/// over the floor put stablecoin pools at tick spacing 1 in the book, whose
/// ladders no target needed and whose reads timed out (2026-10-29). A pair
/// holding neither stays out. Filtered by venue **before** pairing: with
/// Uniswap unreachable, PancakeSwap's lone WETH/USDC pool does not make a pair
/// out of Uniswap's two.
#[test]
fn the_universe_is_the_reachable_weth_and_usdc_pairs_with_two_pools() {
    use apex_runtime::live::inventory::Venue;
    let dir = tempfile::tempdir().unwrap();
    let weth = "0x4200000000000000000000000000000000000006";
    let usdc = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
    let other = "0x00000000000000000000000000000000000000c3";
    let other2 = "0x00000000000000000000000000000000000000c4";
    let rec = |pool: &str, t0: &str, t1: &str| {
        serde_json::json!({ "pool": pool, "token0": t0, "token1": t1, "fee": 500, "fee_ppm_onchain": 500, "hub_usd_liquidity": 1e6 }).to_string()
    };
    let p = |n: u8| format!("0x{:040x}", n);
    for (venue, lines) in [
        ("uniswap_v3", vec![rec(&p(1), weth, usdc), rec(&p(2), weth, usdc), rec(&p(3), usdc, other), rec(&p(4), usdc, other), rec(&p(9), other, other2), rec(&p(10), other, other2)]),
        ("aerodrome_slipstream", vec![rec(&p(5), weth, other)]),
        ("pancakeswap_v3", vec![rec(&p(6), weth, other), rec(&p(7), weth, usdc)]),
        ("aerodrome_slipstream_v3", vec![rec(&p(8), weth, other)]),
        ("aerodrome_v2", vec![]),
    ] {
        std::fs::create_dir_all(dir.path().join(venue)).unwrap();
        std::fs::write(dir.path().join(venue).join("pools.jsonl"), lines.join("\n")).unwrap();
    }
    let targeted = |venues: &[Venue], include: &[u8]| {
        let include: std::collections::BTreeSet<Address> = include.iter().map(|n| Address::with_last_byte(*n)).collect();
        let mut got: Vec<u8> = apex_runtime::shadow::universe(dir.path(), venues, UniverseFilter::default(), &include, &apex_runtime::live::v4::HookAllowlist::default())
            .unwrap()
            .iter()
            .map(|s| s.pool.as_slice()[19])
            .collect();
        got.sort();
        got
    };
    let universe = |venues: &[Venue]| targeted(venues, &[]);
    assert_eq!(universe(&[Venue::UniswapV3, Venue::Slipstream]), vec![1, 2], "an untargeted USDC pair stays out");
    assert_eq!(universe(&Venue::ALL), vec![1, 2, 5, 6, 7, 8]);
    assert_eq!(universe(&[Venue::Slipstream, Venue::PancakeV3]), vec![5, 6]);
    assert_eq!(universe(&[Venue::UniswapV3]), vec![1, 2]);
    assert_eq!(targeted(&[Venue::UniswapV3], &[3, 4]), vec![1, 2, 3, 4], "a targeted USDC pair is in");
    assert_eq!(targeted(&[Venue::UniswapV3], &[3]), vec![1, 2], "a pair needs two targeted pools");
    assert_eq!(targeted(&[Venue::UniswapV3], &[9, 10]), vec![1, 2], "targeted, a pair holding neither still stays out");
    // R22: Aerodrome's two Slipstream factories pair with each other.
    assert_eq!(universe(&[Venue::Slipstream, Venue::SlipstreamV3]), vec![5, 8]);
}

/// **The fee ceiling decides which pools pair.** At the census's 500 ppm a
/// 3,000 ppm pool is out and its pair keeps two pools; at 3,000 it is in. A
/// pool under the depth floor is out at any ceiling.
#[test]
fn the_universe_follows_its_filter() {
    use apex_runtime::live::inventory::Venue;
    let dir = tempfile::tempdir().unwrap();
    let weth = "0x4200000000000000000000000000000000000006";
    let usdc = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
    let rec = |pool: u8, fee: u32, depth: f64| {
        serde_json::json!({ "pool": format!("0x{:040x}", pool), "token0": weth, "token1": usdc,
                            "fee": fee, "fee_ppm_onchain": fee, "hub_usd_liquidity": depth }).to_string()
    };
    std::fs::create_dir_all(dir.path().join("uniswap_v3")).unwrap();
    let lines = [rec(1, 500, 5e6), rec(2, 3_000, 60e6), rec(3, 100, 1e5), rec(4, 3_000, 5e4)];
    std::fs::write(dir.path().join("uniswap_v3").join("pools.jsonl"), lines.join("\n")).unwrap();
    for v in ["aerodrome_slipstream", "pancakeswap_v3", "aerodrome_slipstream_v3", "aerodrome_v2"] {
        std::fs::create_dir_all(dir.path().join(v)).unwrap();
        std::fs::write(dir.path().join(v).join("pools.jsonl"), "").unwrap();
    }
    let at = |filter| {
        let mut got: Vec<u8> = apex_runtime::shadow::universe(dir.path(), &[Venue::UniswapV3], filter, &std::collections::BTreeSet::new(), &apex_runtime::live::v4::HookAllowlist::default())
            .unwrap()
            .iter()
            .map(|s| s.pool.as_slice()[19])
            .collect();
        got.sort();
        got
    };
    assert_eq!(at(UniverseFilter::default()), vec![1, 3]);
    assert_eq!(at(UniverseFilter { max_fee_ppm: 3_000, min_depth_usd: 100_000.0 }), vec![1, 2, 3]);
}

// ------------------------------------------------------------------ the plane's misses

fn signer_pool() -> SignerPool {
    let mut version = [0u8; 32];
    version[28..].copy_from_slice(&EXECUTOR_VERSION.to_be_bytes());
    SignerPool::new(
        ExecutorAuth { chain: BASE, executor: EXECUTOR, executor_version: version },
        vec![LaneConfig { id: SignerLaneId(1), address: [0x22; 20], gas_reserve_wei: 1 }],
    )
}

/// **Drained, not cloned**: the report takes the ledger and the plane starts
/// the next period empty. Unbooted, so the gate is shut and every candidate is
/// declined with a miss filed.
#[tokio::test]
async fn the_miss_ledger_is_drained() {
    let c = candidate(1, 47_079_437, 320_000_000_000);
    let plane = Plane::new(Ports {
        registry: Arc::new(TicketRegistry::new(Box::new(InMemoryJournal::new()), Box::new(ManualClock::at(1)))),
        pool: Arc::new(signer_pool()),
        gate: Arc::new(DispatchGate::shut()),
        dispatch: DispatchLane::Shadow(Arc::new(NullDispatcher::new())),
        chain: Arc::new(FakeChain::landing()),
        search: Arc::new(FixedSearch::new(vec![c.clone()])),
        econ: Arc::new(PassThroughEconomics(c)),
        sim: Arc::new(AlwaysSucceeds),
        risk: Arc::new(AlwaysAdmits),
        commitments: Arc::new(FixtureCommitments),
        calls: Arc::new(FixtureCalls),
        signer: Arc::new(EchoSigner),
        live: Arc::new(FixedReadings(readings())),
        settlement: Arc::new(NothingSent::default()),
    });
    let stream = recorded_stream();
    let handled = plane.on_event(&stream[0]).await;
    assert!(matches!(&handled[..], [Handled::Declined(Decline::DispatchGateShut)]), "{handled:?}");
    assert_eq!(plane.misses().len(), 1);

    assert_eq!(plane.drain_misses().len(), 1);
    assert!(plane.misses().is_empty(), "drained, not copied");
    plane.on_event(&stream[1]).await;
    assert_eq!(plane.drain_misses().len(), 1, "the next period's alone");
}

/// R29: Morpho Blue is the lender itself, so there is nothing to configure. A
/// configuration still naming R27's ERC-3156 wrapper is refused, not quietly
/// read as if the wrapper were still in use.
#[test]
fn a_lenders_section_is_refused() {
    let var = "APEX_SECRET_SHADOW_TEST_LENDER";
    assert!(ShadowConfig::from_yaml_str(&yaml(var, "var/apex/shadow.journal"), &env(var, SECRET)).is_ok());
    let text = yaml(var, "var/apex/shadow.journal")
        + "lenders:\n  morpho:\n    address: \"0x00000000000000000000000000000000000000ee\"\n    code_hash: \"0x1111111111111111111111111111111111111111111111111111111111111111\"\n";
    assert!(ShadowConfig::from_yaml_str(&text, &env(var, SECRET)).is_err(), "an unknown section");
}

/// R29: the canary trades only once the executor pays its profit to the
/// configured recipient. The lean executor has one recipient and no fee
/// recipient, so the check is one read.
#[test]
fn the_canary_refuses_to_start_unless_profit_goes_to_its_recipient() {
    use apex_runtime::shadow::recipient_check;
    let owner = address!("69D54e5fC0b9325D7250f0D0A11690327A3dd8A3");
    assert!(recipient_check(Some(owner), owner).is_ok());
    for read in [None, Some(address!("CB436Ba3acb945b3fc8EE6345857262584356595"))] {
        let err = recipient_check(read, owner).unwrap_err().to_string();
        assert!(err.contains("recipient"), "{err}");
    }
}

// ------------------------------------------------------------- R37: executor2

/// LeanExecutor2 runs only on its configured code: at boot its code, read
/// from the chain or, before the deploy, from `runtime_code`, must hash to
/// `code_hash`. An address without code is refused by name.
#[test]
fn executor2_runs_only_on_its_configured_code() {
    use apex_runtime::shadow::config::{check_executor2_hash, Executor2Config};
    let code = [0x60u8, 0x80, 0x60, 0x40];
    let e = Executor2Config { address: Address::repeat_byte(0xe2), code_hash: alloy_primitives::keccak256(code), runtime_code: None };
    assert_eq!(check_executor2_hash(&e, alloy_primitives::keccak256(code)), Ok(()));
    let other = check_executor2_hash(&e, alloy_primitives::keccak256([0x60u8])).unwrap_err();
    assert!(other.contains("code_hash"), "{other}");
    let empty = Executor2Config { code_hash: alloy_primitives::keccak256([]), ..e };
    assert!(check_executor2_hash(&empty, alloy_primitives::keccak256([])).unwrap_err().contains("no code"));
}

/// The shipped canary carries the deployed LeanExecutor2 (ARMED.md §3c): no
/// pre-deploy `runtime_code`, so R39 may send to it; one that still carried
/// `runtime_code` is refused. The pilot (the roadmap of 2026-12-21) ships
/// R39 off; `mode: live` is its way back.
#[test]
fn a_live_run_sends_to_the_deployed_executor2() {
    use apex_runtime::shadow::config::ArmedMode;
    let path = format!("{}/../../ops/canary.base.yaml", env!("CARGO_MANIFEST_DIR"));
    let env = env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key");
    let c = ShadowConfig::load_canary(&path, &env).unwrap();
    assert_eq!(c.armed.mode, ArmedMode::Shadow, "the pilot: R39 is off");
    let e = c.armed.executor2.as_ref().expect("armed.executor2");
    assert_eq!(e.address, address!("443A997cF27Dac4BB32e007d4168492abC77ad6e"), "the owner's deploy, nonce 89");
    assert_eq!(e.runtime_code, None, "deployed: the boot reads the chain's code");
    assert_eq!(e.code_hash, alloy_primitives::b256!("b67e7dd210e440dae114d36ca40d13d65fd2150a26a71dc53c86a3af83b39c7e"), "the deployed code's");
    assert_eq!(c.armed.max_size_usdc, 12_000_000_000);
    assert_eq!(c.armed_executor(), address!("874CfdbE5487051AA37c260b3b5540BA7928f8b2"), "the pilot: armed-live sends to LeanExecutor4");
    let shadow = ShadowConfig::load(&format!("{}/../../ops/shadow.base.yaml", env!("CARGO_MANIFEST_DIR")), &env).unwrap();
    assert_eq!(shadow.armed.executor2.as_ref(), Some(e), "the shadow config simulates the same executor");

    let shipped = std::fs::read_to_string(&path).unwrap();
    let text = shipped.replacen("armed:\n  mode: shadow\n", "armed:\n  mode: live\n", 1);
    assert_ne!(text, shipped);
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("canary.yaml");
    std::fs::write(&at, &text).unwrap();
    let back = ShadowConfig::load_canary(at.to_str().unwrap(), &env).unwrap();
    assert_eq!((back.armed.mode, back.armed_executor()), (ArmedMode::Live, e.address), "R39 back: live sends to it");
    let hash_line = "    code_hash: \"0xb67e7dd210e440dae114d36ca40d13d65fd2150a26a71dc53c86a3af83b39c7e\"\n";
    let pre_deploy = text.replacen(hash_line, &format!("{hash_line}    runtime_code: var/armed/LeanExecutor2.runtime.hex\n"), 1);
    assert_ne!(pre_deploy, text);
    std::fs::write(&at, pre_deploy).unwrap();
    let refused = ShadowConfig::load_canary(at.to_str().unwrap(), &env).unwrap_err();
    assert!(matches!(&refused, ShadowConfigError::Invalid(m) if m.contains("runtime_code")), "{refused:?}");
    let v1_only: String = text.lines().take_while(|l| !l.trim_start().starts_with("# R37: LeanExecutor2")).map(|l| format!("{l}\n")).collect::<String>()
        + &text.lines().skip_while(|l| !l.starts_with("  max_size_usdc:")).map(|l| format!("{l}\n")).collect::<String>();
    std::fs::write(&at, v1_only).unwrap();
    let v1 = ShadowConfig::load_canary(at.to_str().unwrap(), &env).unwrap();
    assert_eq!((v1.armed.executor2.as_ref(), v1.armed_executor()), (None, v1.executor.address), "no LeanExecutor2: v1");
}

/// R38: `armed.bid_model` names the rule whose bid is sent; absent, R36's
/// `best_bid`. Another name is refused.
#[test]
fn the_bid_model_is_best_bid_unless_named() {
    use apex_runtime::armed::bid::BidModel;
    let path = format!("{}/../../ops/canary.base.yaml", env!("CARGO_MANIFEST_DIR"));
    let env = env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key");
    let text = std::fs::read_to_string(&path).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("canary.yaml");
    for (model, want) in [("best_share", Some(BidModel::BestShare)), ("best_bid", Some(BidModel::BestBid)), ("fixed_tip", None)] {
        let named = text.replacen("armed:\n  mode: shadow\n", &format!("armed:\n  mode: shadow\n  bid_model: {model}\n"), 1);
        assert_ne!(named, text);
        std::fs::write(&at, named).unwrap();
        let got = ShadowConfig::load_canary(at.to_str().unwrap(), &env).map(|c| c.armed.bid_model);
        assert_eq!(got.ok(), want, "{model}");
    }
}

/// R41: the capacity sampler is a flashblock model's: it runs before Denim
/// and not under it, where the parked reactive lane refuses every submission.
#[test]
fn the_capacity_sampler_runs_only_before_denim() {
    let ops = format!("{}/../../ops", env!("CARGO_MANIFEST_DIR"));
    let e = env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key");
    assert!(!apex_runtime::shadow::samples_capacity(&ShadowConfig::load_canary(&format!("{ops}/canary.base.yaml"), &e).unwrap()));
    assert!(!apex_runtime::shadow::samples_capacity(&ShadowConfig::load(&format!("{ops}/shadow.base.yaml"), &e).unwrap()));
    // R41.1 retired the 2 s files; the 2 s regime is the inline one.
    let var = "APEX_SECRET_SHADOW_TEST_DENIM";
    let two_s = ShadowConfig::from_yaml_str(&yaml(var, "var/apex/shadow.journal"), &env(var, SECRET)).unwrap();
    assert!(apex_runtime::shadow::samples_capacity(&two_s));
    let denim = ShadowConfig::from_yaml_str(&denim_yaml(var), &env(var, SECRET)).unwrap();
    assert!(!apex_runtime::shadow::samples_capacity(&denim));
}

/// R40.1: the sized lane's section loads with the plan's defaults, and its
/// checks refuse what would send twice, reuse R39's executor, or leave a range.
#[test]
fn the_sized_section_loads_and_its_checks_hold() {
    let var = "APEX_SECRET_SHADOW_TEST_SIZED";
    let e = env(var, SECRET);
    let base = denim_yaml(var);
    let with = |section: &str| base.replace("executor:\n  address", &format!("{section}executor:\n  address"));
    let sized = "  sized:\n    mode: shadow\n    ledger: var/s.jsonl\n    verdicts: var/sv.jsonl\n    executor3:\n      address: \"0x00000000000000000000000000000000000000e3\"\n      code_hash: \"0x00000000000000000000000000000000000000000000000000000000000000c3\"\n";
    let c = ShadowConfig::from_yaml_str(&with(sized), &e).unwrap();
    let s = c.armed.sized.expect("the section");
    assert_eq!((s.max_senders, s.band_cap_bps, s.window_s, s.tier2_multiple), (16, 20, 10, 10));
    assert_eq!((s.min_net_wei, s.max_steps, s.p_no_trade_ppm, s.p_revert_ppm, s.send_rate_per_s), (1, 8, 20_000, 0, 0));
    assert_eq!(s.trigger_liquidity_floor_bps, None, "P0-6: unset, the trigger floor is measured, not enforced");
    assert!(ShadowConfig::from_yaml_str(&base, &e).unwrap().armed.sized.is_none(), "absent, nothing changes");
    let floored = ShadowConfig::from_yaml_str(&with(&format!("{sized}    trigger_liquidity_floor_bps: 9000\n")), &e).unwrap();
    assert_eq!(floored.armed.sized.and_then(|s| s.trigger_liquidity_floor_bps), Some(9_000));

    let refused = |text: String, field: &str| match ShadowConfig::from_yaml_str(&text, &e) {
        Err(ShadowConfigError::Invalid(m)) => assert!(m.contains(field), "{m} should name {field}"),
        other => panic!("{field}: expected a refusal, got {:?}", other.map(|c| c.armed.sized)),
    };
    refused(with(&format!("{sized}    band_cap_bps: 21\n")), "armed.sized");
    refused(with(&format!("{sized}    max_steps: 17\n")), "armed.sized");
    refused(with(&format!("{sized}    max_steps: 0\n")), "armed.sized");
    refused(with(&format!("{sized}    max_senders: 65\n")), "armed.sized");
    refused(with(&format!("{sized}    tier2_multiple: 1\n")), "armed.sized");
    refused(with(&format!("{sized}    p_no_trade_ppm: 1000001\n")), "armed.sized");
    for bad in ["0", "10001"] {
        refused(with(&format!("{sized}    trigger_liquidity_floor_bps: {bad}\n")), "armed.sized.trigger_liquidity_floor_bps: 1-10000");
    }
    // P1-4: the limit is armed.live's, one for both lanes, so this key takes
    // no value but 0, and its refusal names the one that counts.
    refused(with(&format!("{sized}    send_rate_per_s: 10\n")), "armed.sized.send_rate_per_s: 0; the limit is armed.live.send_rate_per_s");
    let both = with(&sized.replace("mode: shadow", "mode: live")).replace("  mode: shadow\n  ledger: var/a.jsonl", "  mode: live\n  ledger: var/a.jsonl");
    refused(both, "both live");
    refused(with(&sized.replace("mode: shadow", "mode: live")), "never `apex shadow`");
    let shared = format!(
        "  executor2:\n    address: \"0x00000000000000000000000000000000000000e3\"\n    code_hash: \"0x00000000000000000000000000000000000000000000000000000000000000c2\"\n{sized}"
    );
    refused(with(&shared), "armed.executor2's address");
}

/// P0-5: `armed.sized.calibration` loads with its defaults, holds its ranges,
/// is a file of its own, and names the ledger its evidence is read from.
#[test]
fn the_calibration_section_loads_and_its_checks_hold() {
    use apex_runtime::armed::calibration::TierGroup;
    let var = "APEX_SECRET_SHADOW_TEST_CALIBRATION";
    let e = env(var, SECRET);
    let base = denim_yaml(var);
    let with = |section: &str| base.replace("executor:\n  address", &format!("{section}executor:\n  address"));
    let sized = "  sized:\n    mode: shadow\n    ledger: var/s.jsonl\n    verdicts: var/sv.jsonl\n    executor3:\n      address: \"0x00000000000000000000000000000000000000e3\"\n      code_hash: \"0x00000000000000000000000000000000000000000000000000000000000000c3\"\n";
    let block = "    calibration:\n      file: var/c.json\n      live_ledger: var/live-sized.jsonl\n";
    let c = ShadowConfig::from_yaml_str(&with(&format!("{sized}{block}")), &e).unwrap();
    let cal = c.armed.sized.as_ref().and_then(|s| s.calibration.clone()).expect("the section");
    assert_eq!((cal.days, cal.max_age_s), (14, 3_600), "fourteen days of evidence, an hour's age");
    assert_eq!(c.evidence_ledger(), Some(std::path::Path::new("var/live-sized.jsonl")), "named: the evaluator's");
    assert_eq!(c.sized_live_ledger(), None);
    let none = ShadowConfig::from_yaml_str(&with(sized), &e).unwrap();
    assert_eq!((none.evidence_ledger(), none.armed.sized.as_ref().unwrap().calibration.as_ref()), (None, None), "absent, nothing changes");

    let refused = |text: String, field: &str| match ShadowConfig::from_yaml_str(&text, &e) {
        Err(ShadowConfigError::Invalid(m)) => assert!(m.contains(field), "{m} should name {field}"),
        other => panic!("{field}: expected a refusal, got {:?}", other.map(|c| c.armed.sized)),
    };
    for bad in ["      days: 0\n", "      days: 61\n", "      max_age_s: 299\n", "      max_age_s: 86401\n"] {
        refused(with(&format!("{sized}{block}{bad}")), "armed.sized.calibration: days 1-60, max_age_s 300-86400");
    }
    refused(with(&format!("{sized}    calibration:\n      file: var/sv.jsonl\n")), "a file of its own");
    refused(with(&format!("{sized}    calibration:\n      file: var/live-sized.jsonl\n      live_ledger: var/live-sized.jsonl\n")), "a file of its own");
    assert!(ShadowConfig::from_yaml_str(&with(&format!("{sized}    calibration:\n      fil: var/c.json\n")), &e).is_err(), "unknown fields");

    // Each tier group's senders: the ordinary tiers' share first, then each
    // spike tier's; a group with none is left out.
    let mut s = c.armed.sized.clone().unwrap();
    assert_eq!(s.group_senders(), [(TierGroup::Ordinary, 16)]);
    let tier = |senders: usize| apex_runtime::shadow::config::SpikeTierConfig {
        least_net_wei: 1,
        bid_share_bps: 1,
        max_priority_wei_per_gas: 1,
        senders,
        max_size_wei: None,
        max_size_usdc: None,
        max_steps: None,
    };
    s.tiers = vec![tier(6), tier(2)];
    assert_eq!(s.group_senders(), [(TierGroup::Ordinary, 8), (TierGroup::Spike(0), 6), (TierGroup::Spike(1), 2)]);
    s.max_senders = 8;
    assert_eq!(s.group_senders(), [(TierGroup::Spike(0), 6), (TierGroup::Spike(1), 2)], "the spike tiers alone");
}

/// R43: both shipped configs name publicnode after the keyed provider, for
/// reads and for the feed: probed from the host on 2026-11-13, the one public
/// endpoint that serves every read the run makes and stamped Denim heads. The
/// keyed endpoint stays first: the canary's own sends go to `rpc.http[0]`
/// and never to a public endpoint.
#[test]
fn the_shipped_configs_fall_back_to_publicnode_after_the_keyed_provider() {
    let ops = format!("{}/../../ops", env!("CARGO_MANIFEST_DIR"));
    let e = env("APEX_SECRET_BLOCKPI_KEY", "test-only-not-a-key");
    let configs = [
        ShadowConfig::load_canary(&format!("{ops}/canary.base.yaml"), &e).unwrap(),
        ShadowConfig::load(&format!("{ops}/shadow.base.yaml"), &e).unwrap(),
    ];
    for c in configs {
        let http: Vec<&str> = c.rpc_http.iter().map(|u| u.expose().as_str()).collect();
        assert_eq!(http, vec!["https://base.blockpi.network/v1/rpc/test-only-not-a-key", "https://base-rpc.publicnode.com"]);
        assert_eq!(c.rpc_ws.expose(), "wss://base.blockpi.network/v1/ws/test-only-not-a-key", "the keyed feed first");
        assert_eq!(c.rpc_ws_fallbacks.iter().map(|u| u.expose().as_str()).collect::<Vec<_>>(), vec!["wss://base-rpc.publicnode.com"]);
    }
}

/// R43: `rpc.ws` is one endpoint or a list: the first is the feed's, the
/// rest its fallbacks, in order. One endpoint is the file as it was.
#[test]
fn the_feed_takes_one_endpoint_or_a_list() {
    let var = "APEX_SECRET_SHADOW_TEST_WS";
    let e = env(var, SECRET);
    let base = yaml(var, "var/apex/shadow.journal");
    let one = ShadowConfig::from_yaml_str(&base, &e).unwrap();
    assert!(one.rpc_ws.expose().starts_with("wss://rpc.example/ws/"));
    assert!(one.rpc_ws_fallbacks.is_empty());
    let line = format!("  ws: wss://rpc.example/ws/${{{var}}}\n");
    assert!(base.contains(&line));
    let list = base.replace(&line, &format!("  ws:\n    - wss://rpc.example/ws/${{{var}}}\n    - wss://second.example/ws\n    - wss://third.example/ws\n"));
    let c = ShadowConfig::from_yaml_str(&list, &e).unwrap();
    assert_eq!(c.rpc_ws.expose(), one.rpc_ws.expose(), "the first is the feed's own");
    assert_eq!(c.rpc_ws_fallbacks.iter().map(|u| u.expose().as_str()).collect::<Vec<_>>(), vec!["wss://second.example/ws", "wss://third.example/ws"]);
    assert_ne!(c.version, one.version, "another file, another version");
    for bad in ["  ws: []\n", "  ws:\n    - \"\"\n    - wss://second.example/ws\n"] {
        match ShadowConfig::from_yaml_str(&base.replace(&line, bad), &e) {
            Err(ShadowConfigError::Invalid(m)) => assert!(m.contains("rpc.ws"), "{m}"),
            other => panic!("expected a refusal, got {:?}", other.map(|c| c.rpc_ws_fallbacks.len())),
        }
    }
}

/// R43: the spike tiers load with `armed`'s size caps where they name none,
/// the reservation defaults to the worst case, and the checks refuse a tier
/// outside the caps' ceilings, out of order, or holding senders the lane
/// does not have.
#[test]
fn the_spike_tiers_load_and_their_checks_hold() {
    use apex_runtime::armed::sized::Reserve;
    let var = "APEX_SECRET_SHADOW_TEST_SPIKE";
    let e = env(var, SECRET);
    let base = denim_yaml(var);
    let with = |section: &str| base.replace("executor:\n  address", &format!("{section}executor:\n  address"));
    let sized = "  sized:\n    mode: shadow\n    ledger: var/s.jsonl\n    verdicts: var/sv.jsonl\n    executor3:\n      address: \"0x00000000000000000000000000000000000000e3\"\n      code_hash: \"0x00000000000000000000000000000000000000000000000000000000000000c3\"\n";
    let tier = |least: &str, share: u32, cap: &str, senders: usize, more: &str| {
        format!("      - least_net_wei: {least}\n        bid_share_bps: {share}\n        max_priority_wei_per_gas: {cap}\n        senders: {senders}\n{more}")
    };
    let hundred = tier("47000000000000000", 2_500, "25000000000", 6, "        max_size_wei: 50000000000000000000\n        max_steps: 16\n");
    let thousand = tier("470000000000000000", 2_000, "200000000000", 2, "");
    let two = format!("{sized}    reserve: no_trade\n    tiers:\n{hundred}{thousand}");
    let c = ShadowConfig::from_yaml_str(&with(&two), &e).unwrap();
    let s = c.armed.sized.as_ref().expect("the section");
    assert_eq!(s.reserve, Reserve::NoTrade);
    let tiers = s.spike_tiers(&c.armed);
    assert_eq!(tiers.len(), 2);
    assert_eq!((tiers[0].least_net_wei, tiers[0].bid_share_bps, tiers[0].cap_wei_per_gas, tiers[0].senders), (47_000_000_000_000_000, 2_500, 25_000_000_000, 6));
    assert_eq!(tiers[0].max_size_wei, 50 * 10u128.pow(18), "its own size cap");
    assert_eq!((tiers[1].max_size_wei, tiers[1].max_size_usdc), (c.armed.max_size_wei, c.armed.max_size_usdc), "armed's where it names none");
    // R57.3: a tier walks its own steps, the lane's where it names none.
    assert_eq!((tiers[0].max_steps, tiers[1].max_steps), (16, s.max_steps));
    assert_eq!(s.max_steps, 8);
    let plain = ShadowConfig::from_yaml_str(&with(sized), &e).unwrap().armed.sized.unwrap();
    assert!(plain.tiers.is_empty(), "absent, R40.1's lane");
    assert_eq!(plain.reserve, Reserve::WorstCase);

    let refused = |tiers: String, field: &str| match ShadowConfig::from_yaml_str(&with(&format!("{sized}    tiers:\n{tiers}")), &e) {
        Err(ShadowConfigError::Invalid(m)) => assert!(m.contains(field), "{m} should name {field}"),
        other => panic!("{field}: expected a refusal, got {:?}", other.map(|c| c.armed.sized)),
    };
    refused(tier("0", 2_500, "25000000000", 6, ""), "least_net_wei > 0");
    refused(tier("47000000000000000", 0, "25000000000", 6, ""), "bid_share_bps");
    refused(tier("47000000000000000", 5_001, "25000000000", 6, ""), "bid_share_bps");
    refused(tier("47000000000000000", 2_500, "25000000000", 0, ""), "senders >= 1");
    refused(tier("47000000000000000", 2_500, "1000000000001", 6, ""), "max_priority_wei_per_gas");
    refused(tier("47000000000000000", 2_500, "0", 6, ""), "max_priority_wei_per_gas");
    refused(tier("47000000000000000", 2_500, "25000000000", 6, "        max_size_wei: 100000000000000000001\n"), "max_size_wei");
    refused(tier("47000000000000000", 2_500, "25000000000", 6, "        max_size_usdc: 100000000001\n"), "max_size_usdc");
    refused(tier("47000000000000000", 2_500, "25000000000", 6, "        max_steps: 17\n"), "max_steps 1-16");
    refused(tier("47000000000000000", 2_500, "25000000000", 6, "        max_steps: 0\n"), "max_steps 1-16");
    refused(format!("{thousand}{hundred}"), "above the one before");
    refused(format!("{hundred}{}", tier("470000000000000000", 2_000, "24999999999", 2, "")), "its cap is no lower");
    refused(format!("{hundred}{}", tier("470000000000000000", 2_000, "200000000000", 11, "")), "hold 17 senders");
    let four: String = (1..=4).map(|i| tier(&format!("{i}000"), 100, "1000", 1, "")).collect();
    refused(four, "at most 3");
    let unknown = tier("47000000000000000", 2_500, "25000000000", 6, "        size: 1\n");
    assert!(
        matches!(ShadowConfig::from_yaml_str(&with(&format!("{sized}    tiers:\n{unknown}")), &e), Err(ShadowConfigError::Parse(m)) if m.contains("unknown field `size`")),
        "a misspelt field is not ignored"
    );
}

/// R43: both lanes send only when the sized lane sends its spike tiers
/// alone: every one of its senders a tier's, and a write-ahead ledger of its
/// own. R39's worker is then the first, on the first keys; the sized lane's
/// has the rest, its own executor and its own day's budget.
#[test]
fn both_lanes_send_only_with_the_sized_lane_on_its_spike_tiers_alone() {
    use apex_runtime::shadow::config::Lane;
    let var = "APEX_SECRET_SHADOW_TEST_BOTH";
    let e = env(var, SECRET);
    let base = armed_live(var, ARMED_LIVE);
    let with = |section: &str| base.replace("executor:\n  address", &format!("{section}executor:\n  address"));
    let sized = |more: &str| {
        format!("  sized:\n    mode: live\n    max_senders: 8\n    ledger: var/s.jsonl\n    verdicts: var/sv.jsonl\n    calibration:\n      file: var/apex/armed-sized-calibration.json\n    executor3:\n      address: \"0x00000000000000000000000000000000000000e3\"\n      code_hash: \"0x00000000000000000000000000000000000000000000000000000000000000c3\"\n{more}")
    };
    let tier = |least: &str, cap: &str, senders: usize| {
        format!("      - least_net_wei: {least}\n        bid_share_bps: 2500\n        max_priority_wei_per_gas: {cap}\n        senders: {senders}\n")
    };
    let tiers = |first: usize| format!("    tiers:\n{}{}", tier("47000000000000000", "25000000000", first), tier("470000000000000000", "200000000000", 2));
    let ledger = "    live_ledger: var/apex/armed-live-sized.jsonl\n";
    let good = format!("{ledger}    daily_loss_budget_wei: 50000000000000000\n{}", tiers(6));
    let c = ShadowConfig::canary_from_yaml_str(&with(&sized(&good)), &e).expect("both lanes live");
    assert_eq!(c.live_lane(), Some(Lane::Fixed), "R39's worker is the first");
    assert_ne!(format!("{:#x}", c.armed_executor()), "0x00000000000000000000000000000000000000e3", "and sends to its own executor");
    assert_eq!(c.live_senders(), c.armed.max_arms);
    let beside = c.sized_beside().expect("the sized lane sends beside it");
    assert_eq!(beside.max_senders, 8);
    assert_eq!(beside.live_ledger.as_deref(), Some(std::path::Path::new("var/apex/armed-live-sized.jsonl")));
    assert_eq!(c.sized_budget_wei(), 50_000_000_000_000_000, "its own day's budget");
    let unset = ShadowConfig::canary_from_yaml_str(&with(&sized(&format!("{ledger}{}", tiers(6)))), &e).unwrap();
    assert_eq!(unset.sized_budget_wei(), unset.armed.daily_loss_budget_wei, "armed's when it names none");

    let refused = |more: String, field: &str| match ShadowConfig::canary_from_yaml_str(&with(&sized(&more)), &e) {
        Err(ShadowConfigError::Invalid(m)) => assert!(m.contains(field), "{m} should name {field}"),
        other => panic!("{field}: expected a refusal, got {:?}", other.map(|c| c.armed.sized)),
    };
    refused(tiers(6), "both live");
    refused(format!("{ledger}{}", tiers(5)), "both live");
    refused(ledger.to_string(), "both live");
    refused(format!("    live_ledger: var/apex/armed-live.jsonl\n{}", tiers(6)), "armed.live.ledger");
    // R57.2: the lane's own ceiling, 1.5 ETH a day since plan step 9 (the
    // operator chose a 1.0 ETH budget for 24 senders' pending arms); armed's
    // stays 0.1.
    let most = ShadowConfig::canary_from_yaml_str(&with(&sized(&format!("{ledger}    daily_loss_budget_wei: 1500000000000000000\n{}", tiers(6)))), &e)
        .expect("1.5 ETH: the lane's own ceiling");
    assert_eq!(most.sized_budget_wei(), 1_500_000_000_000_000_000);
    refused(format!("{ledger}    daily_loss_budget_wei: 1500000000000000001\n{}", tiers(6)), "armed.sized.daily_loss_budget_wei");
    refused(format!("{ledger}    daily_loss_budget_wei: 0\n{}", tiers(6)), "armed.sized.daily_loss_budget_wei");

    // One lane live: nothing sends beside it.
    let alone = ShadowConfig::canary_from_yaml_str(&with(&sized(&good).replace("mode: live", "mode: shadow")), &e).unwrap();
    assert!(alone.sized_beside().is_none());
    assert_eq!(alone.live_lane(), Some(Lane::Fixed));
}

/// R40.1: one lane sends. With the sized lane absent or in shadow, R39's
/// sends as before; flipped live, the sized lane's does, to its executor,
/// with its own count of senders.
#[test]
fn the_live_lane_sends_to_its_own_executor() {
    use apex_runtime::shadow::config::Lane;
    let var = "APEX_SECRET_SHADOW_TEST_LANE";
    let e = env(var, SECRET);
    let base = denim_yaml(var);
    let with = |section: &str| base.replace("executor:\n  address", &format!("{section}executor:\n  address"));
    let sized = "  sized:\n    mode: shadow\n    max_senders: 32\n    ledger: var/s.jsonl\n    verdicts: var/sv.jsonl\n    executor3:\n      address: \"0x00000000000000000000000000000000000000e3\"\n      code_hash: \"0x00000000000000000000000000000000000000000000000000000000000000c3\"\n";
    let c = ShadowConfig::from_yaml_str(&with(sized), &e).unwrap();
    assert_eq!(c.live_lane(), None, "both in shadow");
    assert_eq!(c.armed_executor(), c.executor.address, "R39's executor while the sized lane shadows");
    assert_eq!(c.live_senders(), c.armed.max_arms);
    // Flipped: the config check wants the canary for a live lane, which this
    // shadow file lacks, so the lane rules are checked on the parsed value.
    let mut flipped = c.clone();
    if let Some(s) = flipped.armed.sized.as_mut() {
        s.mode = apex_runtime::shadow::config::ArmedMode::Live;
    }
    assert_eq!(flipped.live_lane(), Some(Lane::Sized));
    assert_eq!(format!("{:#x}", flipped.armed_executor()), "0x00000000000000000000000000000000000000e3");
    assert_eq!(flipped.live_senders(), 32);
    let mut fixed = c.clone();
    fixed.armed.mode = apex_runtime::shadow::config::ArmedMode::Live;
    assert_eq!(fixed.live_lane(), Some(Lane::Fixed));
    assert_eq!(fixed.live_senders(), fixed.armed.max_arms);
}

/// R40.1: armed-eval judges each lane into its own verdicts, past its own
/// cursor: R39's file names are unchanged, so its cursor carries on.
#[test]
fn each_lane_is_judged_past_its_own_cursor() {
    use apex_runtime::armed::run::eval_lanes;
    let var = "APEX_SECRET_SHADOW_TEST_EVAL";
    let e = env(var, SECRET);
    let base = denim_yaml(var);
    let r39 = eval_lanes(&ShadowConfig::from_yaml_str(&base, &e).unwrap());
    assert_eq!(r39.len(), 1);
    assert_eq!((r39[0].ledger.to_str(), r39[0].verdicts.to_str(), r39[0].cursor), (Some("var/a.jsonl"), Some("var/v.jsonl"), "armed-eval.cursor"));
    let sized = "  sized:\n    mode: shadow\n    ledger: var/s.jsonl\n    verdicts: var/sv.jsonl\n    executor3:\n      address: \"0x00000000000000000000000000000000000000e3\"\n      code_hash: \"0x00000000000000000000000000000000000000000000000000000000000000c3\"\n";
    let both = eval_lanes(&ShadowConfig::from_yaml_str(&base.replace("executor:\n  address", &format!("{sized}executor:\n  address")), &e).unwrap());
    assert_eq!(both.len(), 2);
    assert_eq!((both[1].ledger.to_str(), both[1].verdicts.to_str(), both[1].cursor), (Some("var/s.jsonl"), Some("var/sv.jsonl"), "armed-eval-sized.cursor"));
    assert_ne!(both[0].cursor, both[1].cursor);
}

/// P0-3: the validity floor's key is `armed.validity_floor_wei_per_gas`; a
/// file written before the rename, with `eval_validity_floor_wei_per_gas`, is
/// read the same, and one naming both is refused rather than guessed at.
#[test]
fn the_validity_floor_is_read_under_either_name() {
    let var = "APEX_SECRET_SHADOW_TEST_FLOOR";
    let with = |line: &str| yaml(var, "var/apex/shadow.journal").replace("  block_time_ms: 2000\n", &format!("  block_time_ms: 2000\n{line}"));
    let floor = |text: String| ShadowConfig::from_yaml_str(&text, &env(var, SECRET)).map(|c| c.armed.validity_floor_wei_per_gas);
    assert_eq!(floor(with("")).unwrap(), 0, "none set: no floor");
    assert_eq!(floor(with("  validity_floor_wei_per_gas: 200000000\n")).unwrap(), 200_000_000);
    assert_eq!(floor(with("  eval_validity_floor_wei_per_gas: 200000000\n")).unwrap(), 200_000_000, "the old name");
    assert!(floor(with("  validity_floor_wei_per_gas: 1\n  eval_validity_floor_wei_per_gas: 2\n")).is_err(), "both names");
}
