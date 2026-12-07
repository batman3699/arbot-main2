#!/usr/bin/env bash
# The co-located shadow, from the operator's machine (Task 8.5 R25). Runs
# read-only commands on the host through SSM Run Command; nothing on the host
# changes. Needs AWS CLI v2 signed in: aws login --profile apex-us
#
#   ops/host/remote.sh               # status: each unit's state, then scripts/shadow-status.sh
#   ops/host/remote.sh log [N]       # the running unit's last N journal lines (default 40)
#   ops/host/remote.sh warnings      # the running unit's WARN and ERROR lines (the last 60)
#   ops/host/remote.sh analyze       # the contest analyzer over the run so far (G1, G2)
#   ops/host/remote.sh armed         # armed-shadow's bid curve so far (R26)
#   ops/host/remote.sh armed-sized   # the sized lane's summary: gate C (R40.1)
#   ops/host/remote.sh live          # the last report's armed section: armed-live (R36)
#   ops/host/remote.sh calibration   # the sized lane's realised evidence, gate and sender-days (P0-5)
#   ops/host/remote.sh floor         # the validity pool's floor by day, from both live ledgers (P0-3)
#
# The host is the running instance tagged Name=apex-shadow. Override with
# APEX_AWS_PROFILE, APEX_AWS_REGION or APEX_HOST_INSTANCE.
set -euo pipefail
export PATH="$HOME/.local/bin:$PATH"
# AWS CLI v2 pages its output through less in a terminal; this prints instead.
export AWS_PAGER=""
profile="${APEX_AWS_PROFILE:-apex-us}"
region="${APEX_AWS_REGION:-us-east-1}"
# Half the host's median round trip to the sequencer (2026-10-12 probe: 15 ms).
delta_ms="${APEX_DELTA_MS:-7.5}"
aws() { command aws --profile "$profile" --region "$region" "$@"; }

if ! aws sts get-caller-identity >/dev/null 2>&1; then
  echo "remote: not signed in to AWS; run: aws login --profile $profile" >&2
  exit 1
fi
instance="${APEX_HOST_INSTANCE:-$(aws ec2 describe-instances \
  --filters Name=tag:Name,Values=apex-shadow Name=instance-state-name,Values=running \
  --query 'Reservations[0].Instances[0].InstanceId' --output text)}"
[[ "$instance" == i-* ]] || { echo "remote: no running instance tagged apex-shadow in $region" >&2; exit 1; }

strip='s/\x1b\[[0-9;]*m//g'
# R28: the canary's unit while it runs, else the shadow's (the two conflict, so
# at most one is active), as scripts/shadow-status.sh picks it. `log` and
# `warnings` read that unit's journal, and say which.
unit='u=apex-shadow; systemctl is-active --quiet apex-canary && u=apex-canary; echo "unit: $u"'
# Both units' states, since when, and how often systemd restarted them.
units='for x in apex-canary apex-shadow; do echo "$x: $(systemctl is-active $x) since $(systemctl show -p StateChangeTimestamp --value $x), $(systemctl show -p NRestarts --value $x) restarts"; done'
case "${1:-status}" in
  status) cmd="$units; cd /opt/apex && scripts/shadow-status.sh 2>&1 | cut -c1-240" ;;
  log) n="${2:-40}"; [[ "$n" =~ ^[0-9]+$ ]] || { echo "remote: log takes a line count" >&2; exit 1; }
       cmd="$unit; journalctl -u \"\$u\" -n $n --no-pager -o cat | sed '$strip' | cut -c1-240" ;;
  warnings) cmd="$unit; journalctl -u \"\$u\" --no-pager -o cat | sed '$strip' | grep -E ' (WARN|ERROR) ' | cut -c1-240 | tail -60" ;;
  analyze) cmd="cd /opt/apex/scripts/data && APEX_SECRET_BLOCKPI_KEY=\"\$(sed -n 's/^APEX_SECRET_BLOCKPI_KEY=//p' /etc/apex/shadow.env)\" python3 race_analysis.py --dir /opt/apex/var/apex --delta-ms $delta_ms --out /root/race_rows.jsonl 2>&1 | tail -60" ;;
  armed) cmd='/opt/apex/bin/apex armed-eval --summary --dir /opt/apex/var/apex 2>&1 | tail -120' ;;
  armed-sized) cmd='/opt/apex/bin/apex armed-eval --summary --dir /opt/apex/var/apex 2>/dev/null | python3 -c "import json,sys; s=json.load(sys.stdin); z=s.get(\"sized\") or {}; print(json.dumps({\"r39_own\": s.get(\"own\"), \"sized_own\": z.get(\"own\"), \"sized_days\": z.get(\"sized_days\"), \"sized_simulated\": z.get(\"simulated\"), \"sized_sim_agreed\": z.get(\"sim_agreed\"), \"sized_trigger_floor\": z.get(\"trigger_floor\")}, indent=1))" | head -400' ;;
  live) cmd='tail -1 /opt/apex/var/apex/shadow.report.jsonl | python3 -c "import json,sys; a=json.load(sys.stdin)[\"armed\"]; a.pop(\"engine\", None); print(json.dumps(a, indent=1))" | head -200' ;;
  calibration) cmd='f=/opt/apex/var/apex/armed-sized-calibration.json; [ -f "$f" ] || { echo "no $f: apex armed-eval writes it after a sized run with armed.sized.calibration set"; exit 0; }; /opt/apex/bin/apex armed-eval --calibration --file "$f" 2>/dev/null | python3 -c "import json,sys; c=json.load(sys.stdin); d={k: c.get(k) for k in (\"age_s\", \"live_ledger\", \"window_days\", \"grown\", \"groups\", \"gas_fit\")}; d[\"sender_days\"]=(c.get(\"sender_days\") or [])[-48:]; print(json.dumps(d, indent=1))" | head -400' ;;
  floor) cmd='cd /opt/apex && bin/apex armed-eval --floor 2>/dev/null | python3 -c "import json,sys; f=json.load(sys.stdin); print(json.dumps({k: (v or [])[-14:] if v is not None else None for k, v in f.items()}, indent=1))" | head -400' ;;
  *) sed -n '2,17p' "$0"; exit 1 ;;
esac

params="$(python3 -c 'import json,sys; print(json.dumps({"commands": [sys.argv[1]], "executionTimeout": ["900"]}))' "$cmd")"
id="$(aws ssm send-command --instance-ids "$instance" --document-name AWS-RunShellScript \
  --comment "apex remote ${1:-status}" --parameters "$params" --query Command.CommandId --output text)"
for _ in $(seq 1 300); do
  state="$(aws ssm get-command-invocation --command-id "$id" --instance-id "$instance" --query Status --output text 2>/dev/null || true)"
  case "$state" in Success|Failed|Cancelled|TimedOut) break ;; esac
  sleep 2
done
echo "[$instance $region: $state]"
aws ssm get-command-invocation --command-id "$id" --instance-id "$instance" \
  --query '[StandardOutputContent,StandardErrorContent]' --output text
