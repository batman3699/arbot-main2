#!/usr/bin/env bash
# One command from the operator's machine: a committed revision onto the
# co-located host, with a saved rollback. It is README §2's transfer and §7's
# install with no archive (ARMED.md §5k step 2), through SSM Run Command.
# Needs AWS CLI v2 signed in: aws login --profile apex-us
#
#   ops/host/ship.sh <rev>                    # package, upload, build, install, restart apex-canary
#   ops/host/ship.sh --restart <unit> <rev>   # restart <unit> instead
#   ops/host/ship.sh --rollback <short>       # put back what the ship from <short> replaced, restart
#   ops/host/ship.sh --dry-run ...            # print the S3 keys and the SSM payload; send nothing
#
# On the host, as root, in one command (executionTimeout 2 h; the build is slow):
#   - fetches the package into /root/dist/<short>/ and refuses unless
#     MANIFEST.sha256 hashes to what deploy.sh printed and sha256sum -c passes;
#   - saves bin/apex, REVISION, ops/, scripts/ and var/armed's runtime hex in
#     /root/rollback-<installed short>/;
#   - unpacks all but ops/ and scripts/, with fresh mtimes so cargo rebuilds
#     what changed, and builds as apex (nice 19, beside the live canary);
#   - then, back to back: ops/ and scripts/, the binary, REVISION and any
#     LeanExecutor*.runtime.hex in the package; restarts the unit and prints its
#     boot lines and the rollback command.
# A restart during the build (the census restarts the canary daily) boots the
# old binary on its own config. A failed build installs nothing. It never
# archives var/apex, and never starts a unit that was stopped.
#
# The host is the running instance tagged Name=apex-shadow. Override with
# APEX_AWS_PROFILE, APEX_AWS_REGION or APEX_HOST_INSTANCE.
set -euo pipefail
export PATH="$HOME/.local/bin:$PATH"
# AWS CLI v2 pages its output through less in a terminal; this prints instead.
export AWS_PAGER=""
profile="${APEX_AWS_PROFILE:-apex-us}"
region="${APEX_AWS_REGION:-us-east-1}"
# Every workspace crate rebuilds, then a fat-LTO link on four cores.
ship_timeout=7200
rollback_timeout=1200

usage() { sed -n '2,27p' "$0" >&2; exit 1; }
die() { echo "ship: $*" >&2; exit 1; }

dry=0
unit=apex-canary
target=""
rev_arg=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) dry=1 ;;
    --restart) [[ $# -ge 2 ]] || usage; unit="$2"; shift ;;
    --rollback) [[ $# -ge 2 ]] || usage; target="$2"; shift ;;
    -*) usage ;;
    *) [[ -z "$rev_arg" ]] || usage; rev_arg="$1" ;;
  esac
  shift
done
# Both go into the host's script: a name and a revision, nothing a shell reads.
[[ "$unit" =~ ^[A-Za-z0-9@_.-]{1,40}$ ]] || die "--restart takes a unit name"
if [[ -n "$target" ]]; then
  [[ -z "$rev_arg" ]] || usage
  [[ "$target" =~ ^[0-9a-f]{12}$ ]] || die "--rollback takes the 12-character revision a ship printed"
else
  [[ -n "$rev_arg" ]] || usage
fi

cd "$(dirname "$0")/../.."
if [[ -z "$target" ]]; then
  rev="$(git rev-parse --verify --quiet "${rev_arg}^{commit}")" || die "no commit $rev_arg in this clone (git fetch?)"
  short="${rev:0:12}"
fi
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

aws() { command aws --profile "$profile" --region "$region" "$@"; }
signed_in=1
aws sts get-caller-identity >/dev/null 2>&1 || signed_in=0
[[ $signed_in == 1 || $dry == 1 ]] || die "not signed in to AWS; run: aws login --profile $profile"
if [[ -n "${APEX_HOST_INSTANCE:-}" ]]; then
  instance="$APEX_HOST_INSTANCE"
elif [[ $signed_in == 1 ]]; then
  instance="$(aws ec2 describe-instances \
    --filters Name=tag:Name,Values=apex-shadow Name=instance-state-name,Values=running \
    --query 'Reservations[0].Instances[0].InstanceId' --output text)"
else
  instance="<the running instance tagged apex-shadow>"
fi
if [[ $signed_in == 1 ]]; then
  [[ "$instance" == i-* ]] || die "no running instance tagged apex-shadow in $region"
  ping="$(aws ssm describe-instance-information --filters "Key=InstanceIds,Values=$instance" \
    --query 'InstanceInformationList[0].PingStatus' --output text)"
  if [[ "$ping" != Online ]]; then
    [[ $dry == 1 ]] || die "SSM has $instance as $ping, not Online"
    echo "ship: SSM has $instance as $ping, not Online" >&2
  fi
else
  echo "ship: not signed in to AWS: the account, bucket and instance below are placeholders" >&2
fi

# ---- The host's side: shell text sent as it stands, after a few assignments.

host_common() {
  cat <<'EOF'
set -euo pipefail
exec 2>&1
shopt -s nullglob
umask 022
A=/opt/apex
T0=$(date +%s)
say() { printf 'ship: %s\n' "$*"; }
refuse() { say "REFUSED: $*"; exit 1; }
exec 9>/root/ship.lock
flock -n 9 || refuse "another ship.sh command holds /root/ship.lock"
# Each command's outcome, kept on the host.
record_outcome() {
  local rc=$?
  echo "$(date -u +%Y-%m-%dT%H:%M:%SZ) ${MODE:-?} ${REV:-${TARGET:-}} over ${cur:-?}: exit $rc" >> /root/ship.log || true
}
trap record_outcome EXIT
read_installed() {
  [[ -x "$A/bin/apex" && -f "$A/REVISION" ]] || refuse "no $A/bin/apex or $A/REVISION: a new host is README §4"
  cur="$(tr -d '[:space:]' < "$A/REVISION")"
  [[ $cur =~ ^[0-9a-f]{40}$ ]] || refuse "$A/REVISION holds no revision"
  cur_short=${cur:0:12}
}
check_unit() {
  systemctl cat "$UNIT" >/dev/null 2>&1 || refuse "no unit $UNIT on this host"
}
rollback_cmd() {
  printf 'ops/host/ship.sh --rollback %s' "$1"
  if [[ $UNIT != apex-canary ]]; then printf ' --restart %s' "$UNIT"; fi
}
hexes() {
  local h out=""
  for h in "$1"/LeanExecutor*.runtime.hex; do out+=" ${h##*/}"; done
  printf '%s' "${out:- no runtime hex}"
}
# bin/apex, REVISION, ops/, scripts/ and var/armed's runtime hex: what a ship
# replaces. Never var/apex or var/armed's keys and ledgers.
save_point() {
  local d=$1 h
  rm -rf "$d.part" \
    && install -d -m 0700 "$d.part" \
    && cp -p "$A/bin/apex" "$A/REVISION" "$d.part/" \
    && tar -czf "$d.part/ops-scripts.tar.gz" -C "$A" ops scripts \
    || return 1
  for h in "$A"/var/armed/LeanExecutor*.runtime.hex; do cp -p "$h" "$d.part/" || return 1; done
  rm -rf "$d" && mv "$d.part" "$d"
}
# Puts as much back as it can, and fails if any of it failed. ops/ and
# scripts/ go back over what is there: files a later revision added stay.
restore_point() {
  local d=$1 h bad=0
  if tar -tzf "$d/ops-scripts.tar.gz" >/dev/null; then
    tar -xzf "$d/ops-scripts.tar.gz" -C "$A" || bad=1
  else
    bad=1
  fi
  install -o root -g root -m 0755 "$d/apex" "$A/bin/apex" || bad=1
  install -o root -g root -m 0644 "$d/REVISION" "$A/REVISION" || bad=1
  for h in "$d"/LeanExecutor*.runtime.hex; do
    install -o apex -g apex -m 0644 "$h" "$A/var/armed/" || bad=1
  done
  return $bad
}
unit_drift() {
  local f g drift=""
  for f in "$A"/ops/host/*.service "$A"/ops/host/*.timer; do
    g=/etc/systemd/system/${f##*/}
    if [[ -f $g ]] && ! cmp -s "$f" "$g"; then drift+=" ${f##*/}"; fi
  done
  if [[ -n $drift ]]; then say "installed units unlike this revision's ops/host (a ship installs none):$drift"; fi
}
# A stopped unit stays stopped. Otherwise restart it, wait for the boot's last
# lines (up to 3 minutes), and print the boot's lines that matter.
restart_unit() {
  local state since n0 n1 lines i seen=0
  state="$(systemctl is-active "$UNIT" || true)"
  if [[ $state == inactive ]]; then
    say "$UNIT is stopped: not started; systemctl start $UNIT when it should run"
    return 0
  fi
  since="@$(date +%s)"
  say "restarting $UNIT (it was $state)"
  systemctl restart "$UNIT" || say "systemctl restart $UNIT failed"
  n0="$(systemctl show -p NRestarts --value "$UNIT")"
  for i in $(seq 1 36); do
    sleep 5
    if [[ "$(systemctl is-active "$UNIT" || true)" != active ]]; then break; fi
    lines="$(journalctl -u "$UNIT" --no-pager -o cat --since "$since" 2>/dev/null || true)"
    if grep -q "armed-live's ledger is read" <<<"$lines"; then break; fi
    if grep -q "the canary's ledger is read" <<<"$lines"; then
      seen=$((seen + 1))
      if [[ $seen -ge 6 ]]; then break; fi
    fi
  done
  state="$(systemctl is-active "$UNIT" || true)"
  n1="$(systemctl show -p NRestarts --value "$UNIT")"
  say "$UNIT is $state after $((i * 5)) s: pid $(systemctl show -p MainPID --value "$UNIT"), $((n1 - n0)) automatic restarts since ours"
  echo "--- journalctl -u $UNIT --no-pager --since <the restart> | grep -E \"sized lane arms beside|not the configured code|armed-live sends|ERROR\""
  journalctl -u "$UNIT" --no-pager --since "$since" \
    | grep -E "sized lane arms beside|not the configured code|armed-live sends|ERROR" \
    | sed 's/\x1b\[[0-9;]*m//g' | tail -n 30 | cut -c1-300 || true
  echo "---"
  [[ $state == active && $n1 == "$n0" ]]
}
EOF
}

host_ship() {
  cat <<'EOF'
MODE=ship
read_installed
check_unit
say "$(hostname): installed $cur; shipping $REV; unit $UNIT"
dir=/root/dist/$SHORT
rm -rf "$dir"
install -d -m 0700 "$dir"
# The URL goes to curl on stdin: no presigned URL in the process list.
for i in "${!FILES[@]}"; do
  printf 'url = "%s"\n' "${URLS[$i]}" \
    | curl -fsS --retry 3 --connect-timeout 10 --max-time 900 --config - -o "$dir/${FILES[$i]}" \
    || refuse "could not fetch ${FILES[$i]} (its presigned URL lasts an hour)"
done
got="$(sha256sum "$dir/MANIFEST.sha256" | cut -d' ' -f1)"
[[ $got == "$MANIFEST_SHA" ]] || refuse "MANIFEST.sha256 hashes to $got, not the $MANIFEST_SHA deploy.sh printed"
(cd "$dir" && sha256sum -c --quiet MANIFEST.sha256) || refuse "sha256sum -c MANIFEST.sha256 failed"
[[ "$(tr -d '[:space:]' < "$dir/REVISION")" == "$REV" ]] || refuse "the package's REVISION is not $REV"
code=$dir/apex-$SHORT.tar.gz
tar -tzf "$code" | awk '!/^apex\//{bad=1} END{exit bad}' || refuse "$code is unreadable or holds paths outside apex/"
# data-base.tar.gz is checked, not unpacked: since README §4 the host's census
# keeps its own inventory.
say "fetched ${#FILES[@]} files into $dir: MANIFEST.sha256 is $got and every file matches it"
free_kb="$(df -Pk /opt | awk 'NR==2{print $4}')"
[[ $free_kb -ge 4194304 ]] || refuse "$((free_kb / 1024)) MiB free under /opt: a build could fill the disk the canary's ledgers are on"
rb=/root/rollback-$cur_short
save_point "$rb" || refuse "could not save the rollback point $rb; nothing is changed"
say "rollback point $rb: bin/apex, REVISION, ops/, scripts/,$(hexes "$rb")"
# All but ops/ and scripts/, which the running binary reads: they wait for the
# build. -m: git archive stamps every file with the commit's time, and cargo
# skips a source older than its last build, even when it changed. The chown
# skips bin/ and REVISION: root's, so the service user never holds the binary.
if ! { tar -xzmf "$code" -C /opt --anchored --exclude=apex/ops --exclude=apex/scripts \
    && find "$A" -mindepth 1 -maxdepth 1 ! -name bin ! -name REVISION -exec chown -R apex:apex {} + \
    && chown apex:apex "$A"; }; then
  say "FAILED: unpacking $SHORT's sources. Nothing is installed and $UNIT was not restarted."
  exit 1
fi
say "unpacked $SHORT under $A, all but ops/ and scripts/"
log=$dir/build.log
t=$(date +%s)
say "building as apex at nice 19 (log $log)"
# The log is root's, in /root/dist: the redirect is meant to stay outside sudo.
# shellcheck disable=SC2024
if ! sudo -u apex -H bash -c 'cd /opt/apex && nice -n 19 ~/.cargo/bin/cargo build -j 4 --release --locked -p apex-runtime --bin apex' > "$log" 2>&1; then
  tail -n 30 "$log" | sed 's/\x1b\[[0-9;]*m//g' | cut -c1-300
  say "FAILED: the build, after $(($(date +%s) - t)) s. Nothing is installed and $UNIT was not restarted: it runs $cur_short on its own ops/ and scripts/."
  exit 1
fi
built="$(stat -c %Y "$A/target/release/apex" 2>/dev/null || echo 0)"
if [[ $built -lt $t ]]; then
  say "FAILED: cargo left target/release/apex older than this build. Nothing is installed."
  exit 1
fi
say "built in $(($(date +%s) - t)) s"
install_new() {
  local h
  tar -xzmf "$code" -C /opt apex/ops apex/scripts \
    && chown -R apex:apex "$A/ops" "$A/scripts" \
    && install -o root -g root -m 0755 "$A/target/release/apex" "$A/bin/apex" \
    && install -o root -g root -m 0644 "$dir/REVISION" "$A/REVISION" \
    || return 1
  for h in "$dir"/LeanExecutor*.runtime.hex; do
    install -o apex -g apex -m 0644 "$h" "$A/var/armed/" || return 1
  done
}
if ! install_new; then
  say "FAILED while installing: putting $cur_short back from $rb"
  if restore_point "$rb"; then
    say "put back; $UNIT was not restarted"
  else
    say "PUTTING BACK FAILED: $(rollback_cmd "$cur_short")"
  fi
  exit 2
fi
say "installed bin/apex (sha256 $(sha256sum "$A/bin/apex" | cut -c1-16)...), REVISION, ops/, scripts/,$(hexes "$dir")"
unit_drift
if restart_unit; then
  say "shipped $SHORT in $(($(date +%s) - T0)) s"
  say "rollback: $(rollback_cmd "$cur_short")"
else
  say "UNHEALTHY after the restart: read the lines above"
  say "rollback: $(rollback_cmd "$cur_short")"
  exit 3
fi
EOF
}

host_rollback() {
  cat <<'EOF'
MODE=rollback
read_installed
check_unit
rb=/root/rollback-$TARGET
if [[ ! -f $rb/apex || ! -f $rb/REVISION || ! -f $rb/ops-scripts.tar.gz ]]; then
  points=""
  for p in /root/rollback-*/; do p=${p%/}; points+=" ${p##*/rollback-}"; done
  refuse "no rollback point $rb; this host has:${points:- none}"
fi
saved="$(tr -d '[:space:]' < "$rb/REVISION")"
[[ ${saved:0:12} == "$TARGET" ]] || refuse "$rb/REVISION holds $saved, not $TARGET"
say "$(hostname): installed $cur; rolling back to $saved; unit $UNIT"
if [[ $cur_short != "$TARGET" ]]; then
  save_point "/root/rollback-$cur_short" || refuse "could not save /root/rollback-$cur_short; nothing is changed"
  say "rollback point /root/rollback-$cur_short: what this replaces"
fi
if ! restore_point "$rb"; then
  say "FAILED: $rb did not all go back; $UNIT was not restarted"
  exit 2
fi
say "restored bin/apex, REVISION, ops/, scripts/,$(hexes "$rb") from $rb"
healthy=1
restart_unit || healthy=0
if [[ $cur_short != "$TARGET" ]]; then say "undo: $(rollback_cmd "$cur_short")"; fi
if [[ $healthy == 0 ]]; then
  say "UNHEALTHY after the restart: read the lines above"
  exit 3
fi
say "rolled back to $TARGET in $(($(date +%s) - T0)) s"
EOF
}

# ---- Sending it.

# Sends $tmp/host.sh and waits for it; prints its output and the rollback.
cmd_id=""
send_and_wait() {
  local comment=$1 timeout=$2 state now started last=0 fails=0 err
  python3 -c 'import json,sys; print(json.dumps({"commands": sys.stdin.read().split("\n"), "executionTimeout": [sys.argv[1]]}))' \
    "$timeout" < "$tmp/host.sh" > "$tmp/params.json"
  # file://: the presigned URLs stay off this machine's command lines.
  cmd_id="$(aws ssm send-command --instance-ids "$instance" --document-name AWS-RunShellScript \
    --comment "$comment" --timeout-seconds 600 --parameters "file://$tmp/params.json" \
    --query Command.CommandId --output text)"
  trap 'echo; echo "ship: stopped waiting; the host goes on. Its result: aws ssm get-command-invocation --command-id $cmd_id --instance-id $instance --profile $profile --region $region" >&2; exit 130' INT
  echo "ship: SSM command $cmd_id on $instance"
  started=$(date +%s)
  while :; do
    sleep 15
    if state="$(aws ssm get-command-invocation --command-id "$cmd_id" --instance-id "$instance" --query Status --output text 2>/dev/null)"; then
      fails=0
    else
      state=unknown
      fails=$((fails + 1))
    fi
    case "$state" in Success|Failed|Cancelled|TimedOut) break ;; esac
    now=$(date +%s)
    if [[ $fails -ge 20 || $((now - started)) -gt $((timeout + 900)) ]]; then
      echo "ship: no result after $((now - started)) s (signed out?); the host goes on. Its result:" >&2
      echo "  aws ssm get-command-invocation --command-id $cmd_id --instance-id $instance --profile $profile --region $region" >&2
      return 2
    fi
    if [[ $((now - last)) -ge 60 ]]; then
      echo "ship: $state, $(((now - started) / 60)) min"
      last=$now
    fi
  done
  echo "[$instance $region: $state]"
  aws ssm get-command-invocation --command-id "$cmd_id" --instance-id "$instance" \
    --query StandardOutputContent --output text | tee "$tmp/out"
  err="$(aws ssm get-command-invocation --command-id "$cmd_id" --instance-id "$instance" \
    --query StandardErrorContent --output text)"
  if [[ -n "$err" && "$err" != None ]]; then printf '%s\n' "$err" >&2; fi
  grep '^ship: rollback: ' "$tmp/out" | tail -1 | sed 's/^ship: //' || true
  [[ "$state" == Success ]]
}

if [[ -n "$target" ]]; then
  {
    echo '#!/bin/bash'
    echo "# ops/host/ship.sh --rollback $target, sent from the operator's machine."
    printf "TARGET='%s'\nUNIT='%s'\n" "$target" "$unit"
    host_common
    host_rollback
  } > "$tmp/host.sh"
  bash -n "$tmp/host.sh" || die "the host's script does not parse"
  if [[ $dry == 1 ]]; then
    echo "ship: dry run: nothing is sent"
    echo "SSM: AWS-RunShellScript on $instance ($region), executionTimeout $rollback_timeout, as root:"
    cat "$tmp/host.sh"
    exit 0
  fi
  send_and_wait "apex ship --rollback $target, restart $unit" "$rollback_timeout"
  exit
fi

# ---- A ship: package, check, upload, presign.

ops/host/deploy.sh "$rev" | tee "$tmp/deploy.out"
manifest_sha="$(sed -n 's/^manifest sha256 (compare on the host): \([0-9a-f]\{64\}\)$/\1/p' "$tmp/deploy.out")"
[[ "$manifest_sha" =~ ^[0-9a-f]{64}$ ]] || die "deploy.sh printed no manifest sha256"
[[ "$(sha256sum dist/MANIFEST.sha256 | cut -d' ' -f1)" == "$manifest_sha" ]] || die "dist/MANIFEST.sha256 changed after deploy.sh printed its hash"
[[ "$(cat dist/REVISION)" == "$rev" ]] || die "dist/REVISION is not $rev"
(cd dist && sha256sum -c --quiet MANIFEST.sha256) || die "dist/ does not match its manifest"
# The manifest's files and the manifest itself; nothing else in dist/.
files=()
while read -r _ name; do
  name="${name#\*}"
  [[ "$name" =~ ^[A-Za-z0-9._-]+$ ]] || die "MANIFEST.sha256 names an unexpected file: $name"
  files+=("$name")
done < dist/MANIFEST.sha256
listed() { local f; for f in "${files[@]}"; do if [[ "$f" == "$1" ]]; then return 0; fi; done; return 1; }
listed "apex-$short.tar.gz" || die "MANIFEST.sha256 lists no apex-$short.tar.gz"
listed REVISION || die "MANIFEST.sha256 lists no REVISION"
files+=(MANIFEST.sha256)

if [[ $signed_in == 1 ]]; then
  account="$(aws sts get-caller-identity --query Account --output text)"
  bucket="apex-shadow-dist-$account"
  if aws s3api head-bucket --bucket "$bucket" >/dev/null 2>&1; then
    bucket_region="$(aws s3api get-bucket-location --bucket "$bucket" --query LocationConstraint --output text)"
    case "$bucket_region" in None|null|"") bucket_region=us-east-1 ;; EU) bucket_region=eu-west-1 ;; esac
  else
    [[ $dry == 1 ]] || die "no bucket $bucket: README §2 makes it, once (aws s3 mb s3://$bucket)"
    echo "ship: no bucket $bucket yet (README §2)" >&2
    bucket_region="$region"
  fi
else
  bucket="apex-shadow-dist-<account id>"
  bucket_region="$region"
fi
s3() { command aws --profile "$profile" --region "$bucket_region" s3 "$@"; }

echo "ship: S3 keys (bucket $bucket, $bucket_region):"
for f in "${files[@]}"; do echo "  s3://$bucket/$short/$f"; done

urls=()
for f in "${files[@]}"; do
  if [[ $dry == 1 ]]; then
    urls+=("https://$bucket.s3.amazonaws.com/$short/$f?<presigned GET, an hour>")
    continue
  fi
  s3 cp "dist/$f" "s3://$bucket/$short/$f" --only-show-errors
  u="$(s3 presign "s3://$bucket/$short/$f" --expires-in 3600)"
  # The URL is quoted in the host's script and in curl's config: none of these.
  case "$u" in https://*) ;; *) die "presign of $f gave no https URL" ;; esac
  case "$u" in *\'*|*\"*|*\\*|*' '*|*'{{'*) die "presign of $f gave a URL with a quote, a space or {{" ;; esac
  urls+=("$u")
done
[[ $dry == 1 ]] || echo "ship: uploaded ${#files[@]} files and presigned each for an hour"

{
  echo '#!/bin/bash'
  echo "# ops/host/ship.sh $short, sent from the operator's machine."
  printf "REV='%s'\nSHORT='%s'\nMANIFEST_SHA='%s'\nUNIT='%s'\n" "$rev" "$short" "$manifest_sha" "$unit"
  printf 'FILES=('
  printf " '%s'" "${files[@]}"
  printf ' )\n'
  echo 'URLS=('
  printf "  '%s'\n" "${urls[@]}"
  echo ')'
  host_common
  host_ship
} > "$tmp/host.sh"
bash -n "$tmp/host.sh" || die "the host's script does not parse"
size="$(wc -c < "$tmp/host.sh" | tr -d ' ')"
[[ $size -le 60000 ]] || die "the host's script is $size bytes, over SSM's document size"

if [[ $dry == 1 ]]; then
  echo "ship: dry run: nothing is uploaded or sent"
  echo "SSM: AWS-RunShellScript on $instance ($region), executionTimeout $ship_timeout, as root:"
  cat "$tmp/host.sh"
  exit 0
fi
send_and_wait "apex ship $short, restart $unit" "$ship_timeout"
