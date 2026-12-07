# The co-located shadow host (Task 8.5 R25)

The shadow, run next to Base's builder instead of from New Zealand, with the
race and flashblock ledgers on (`docs/superpowers/specs/2026-10-11-colocated-shadow-design.md`).
Nothing on this host broadcasts: the shadow's only lane is the null dispatcher.

| File | What |
|---|---|
| `apex-shadow.service` | the systemd unit |
| `provision.sh` | one-time host setup, as root |
| `deploy.sh` | packages a committed revision and the pool inventory (run on the operator's machine) |
| `ship.sh` | an update in one command: `deploy.sh`, the transfer, the build, the install and the restart through SSM, with a saved rollback (§7; run on the operator's machine) |
| `shadow.env.example` | the two secret names `/etc/apex/shadow.env` holds |

Conventions below: `$` lines run on the operator's machine, `#` lines in an SSM
session on the instance after `sudo -i`. No secret is ever typed on a command
line: keys go into root-only files through an editor.

## 1. AWS setup (operator, once)

An instance role for SSM, a security group with **no inbound rules** and
outbound 443/80 only. No SSH key pair. DNS (the VPC resolver) and Amazon Time
Sync (169.254.169.123) are link-local and need no rule.

```
$ export AWS_REGION=us-east-1        # repeat the security group for us-east-2 for the probe
$ aws iam create-role --role-name apex-shadow-ssm --assume-role-policy-document '{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Service":"ec2.amazonaws.com"},"Action":"sts:AssumeRole"}]}'
$ aws iam attach-role-policy --role-name apex-shadow-ssm --policy-arn arn:aws:iam::aws:policy/AmazonSSMManagedInstanceCore
$ aws iam create-instance-profile --instance-profile-name apex-shadow-ssm
$ aws iam add-role-to-instance-profile --instance-profile-name apex-shadow-ssm --role-name apex-shadow-ssm
$ VPC=$(aws ec2 describe-vpcs --filters Name=isDefault,Values=true --query 'Vpcs[0].VpcId' --output text)
$ SG=$(aws ec2 create-security-group --group-name apex-shadow --description "apex shadow: no inbound" --vpc-id $VPC --query GroupId --output text)
$ aws ec2 revoke-security-group-egress --group-id $SG --ip-permissions '[{"IpProtocol":"-1","IpRanges":[{"CidrIp":"0.0.0.0/0"}]}]'
$ aws ec2 authorize-security-group-egress --group-id $SG --ip-permissions '[{"IpProtocol":"tcp","FromPort":443,"ToPort":443,"IpRanges":[{"CidrIp":"0.0.0.0/0"}]},{"IpProtocol":"tcp","FromPort":80,"ToPort":80,"IpRanges":[{"CidrIp":"0.0.0.0/0"}]}]'
```

Launching an instance (`c7i.large` for a probe, `c7i.xlarge` for the host):
Ubuntu 24.04 LTS, IMDSv2 required, an encrypted 50 GB gp3 root volume.

```
$ aws ec2 run-instances --instance-type c7i.xlarge \
    --image-id resolve:ssm:/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id \
    --iam-instance-profile Name=apex-shadow-ssm --security-group-ids $SG \
    --metadata-options HttpTokens=required,HttpEndpoint=enabled \
    --block-device-mappings 'DeviceName=/dev/sda1,Ebs={VolumeSize=50,VolumeType=gp3,Encrypted=true,DeleteOnTermination=true}' \
    --tag-specifications 'ResourceType=instance,Tags=[{Key=Name,Value=apex-shadow}]' \
    --query 'Instances[0].InstanceId' --output text
$ aws ssm start-session --target <instance-id>
```

## 2. Packaging and transfer

The host has no inbound path, so the archives go through a private S3 bucket
and short-lived presigned URLs (the instance role needs no S3 permission).
For an update, `ops/host/ship.sh` (§7) does this transfer and the host's
checks; it needs only the bucket, made once below. The steps below are for a
new host (§4) and for §7's manual fallback.

```
$ ops/host/deploy.sh <revision>          # prints the manifest's sha256: keep it
$ BUCKET=apex-shadow-dist-$(aws sts get-caller-identity --query Account --output text)
$ aws s3 mb s3://$BUCKET                 # once; new buckets block public access
$ aws s3 cp dist/ s3://$BUCKET/$(cut -c1-12 dist/REVISION)/ --recursive
$ for f in $(cd dist && ls); do echo "$f $(aws s3 presign s3://$BUCKET/$(cut -c1-12 dist/REVISION)/$f --expires-in 3600)"; done
```

On the instance, for each printed line (`curl` with the URL in quotes):

```
# mkdir -p /root/dist && cd /root/dist
# curl -fsS -o <file> '<presigned url>'
# sha256sum MANIFEST.sha256              # must equal the value deploy.sh printed
# sha256sum -c MANIFEST.sha256           # every line OK
# tar -xzf apex-*.tar.gz -C /root        # for provision.sh
```

## 3. The region probe (once per candidate: us-east-1, us-east-2)

Run both candidates in the same hour, on `c7i.large` instances.

```
# bash /root/apex/ops/host/provision.sh
# tar -xzf /root/dist/apex-*.tar.gz -C /opt && chown -R apex:apex /opt/apex
# sudo -u apex -H bash -c 'cd /opt/apex && CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 ~/.cargo/bin/cargo build -j 2 --release --locked -p apex-runtime --bin apex'
# install -m 0600 /dev/null /root/probe.env && nano /root/probe.env    # one line: APEX_SECRET_BLOCKPI_KEY=<BLOCKPI_KEY from .env>
# (set -a; . /root/probe.env; set +a; /opt/apex/target/release/apex probe --minutes 60) | tee /root/probe-$(cloud-init query region).json
```

Choose by the spec's §1 rule:

- the lower `arrival_offset_ms.p50` wins;
- within 5 ms of each other, the lower `blockpi_delay_ms.p90` wins;
- δ for the analyzer is half the winner's `sequencer` `p50_ms`.

Reference, from Wellington on 2026-10-12 (5 minutes): arrival offset p50 137 ms,
BlockPI delay p50 22 / p90 95 ms, sequencer round trip 219 ms.

Record both JSON reports, then terminate both probe instances
(`aws ec2 terminate-instances --instance-ids <id>`; the volume goes with them).

## 4. Install (the host, `c7i.xlarge` in the chosen region)

Before the first start, do §6's dry run and check that the laptop shadow is
**not** running: the two would share the trader key.

```
# bash /root/apex/ops/host/provision.sh
# tar -xzf /root/dist/apex-*.tar.gz -C /opt
# tar -xzf /root/dist/data-base.tar.gz -C /opt/apex
# chown -R apex:apex /opt/apex && chown root:root /opt/apex/bin
# sudo -u apex -H bash -c 'cd /opt/apex && ~/.cargo/bin/cargo build -j 4 --release --locked -p apex-runtime --bin apex'
# install -o root -g root -m 0755 /opt/apex/target/release/apex /opt/apex/bin/apex
# install -o root -g root -m 0644 /root/dist/REVISION /opt/apex/REVISION
# install -o root -g root -m 0600 /dev/null /etc/apex/shadow.env && nano /etc/apex/shadow.env   # the two lines of shadow.env.example, with values
# install -m 0644 /opt/apex/ops/host/apex-shadow.service /etc/systemd/system/apex-shadow.service
# systemctl daemon-reload && systemctl enable --now apex-shadow
```

The run's fourteen days start at this first start: note the time
(`systemctl show -p ActiveEnterTimestamp apex-shadow`).

## 5. Checks (after install, and after any change)

```
# systemctl status apex-shadow --no-pager                 # active (running)
# cd /opt/apex && scripts/shadow-status.sh                # after the first report (5 min): flashblocks, race, signer lines
# kill -9 $(systemctl show -p MainPID --value apex-shadow); sleep 15; systemctl is-active apex-shadow   # active: restarted
# reboot                                                   # then, in a new session: systemctl is-active apex-shadow
# stat -c '%a %U:%G' /etc/apex/shadow.env                  # 600 root:root
# ss -ltnp                                                 # nothing listening but the SSM agent's local sockets
# chronyc tracking | grep -E 'Reference ID|System time'    # 169.254.169.123, offset well under 1 ms
```

`systemctl stop apex-shadow` drains (the log's last lines say every worker
stopped) and writes a final report.

## 6. Revocation of the trader key

The trader key `0xCB436Ba3acb945b3fc8EE6345857262584356595` is on this host.
A shadow never sends, so its nonce never moves; if it does, the shadow logs
`the signer's nonce moved` at ERROR on every head, the report carries
`signer.nonce_moved: true`, and `shadow-status.sh` prints
`SIGNER NONCE MOVED`. Then revoke at once.

The owner (`0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3`) calls the
BatchRouter (`0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2`), which owns the
executor clone (`0x8940B565D050974b2b589B70De43bCb753b1F93B`), with
`multicall([clone], [setExecutor(trader, false)])`:

```
$ INNER=$(cast calldata "setExecutor(address,bool)" 0xCB436Ba3acb945b3fc8EE6345857262584356595 false)
$ OUTER=$(cast calldata "multicall(address[],bytes[])" "[0x8940B565D050974b2b589B70De43bCb753b1F93B]" "[$INNER]")
$ echo $OUTER
0x63fb0b960000000000000000000000000000000000000000000000000000000000000040000000000000000000000000000000000000000000000000000000000000008000000000000000000000000000000000000000000000000000000000000000010000000000000000000000008940b565d050974b2b589b70de43bcb753b1f93b0000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000441e1bff3f000000000000000000000000cb436ba3acb945b3fc8ee6345857262584356595000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
```

Dry run before the host starts (`BLOCKPI_KEY` exported from `.env`, so
foundry.toml's `base` endpoint resolves it; never on the command line):

```
$ cast call 0x8940B565D050974b2b589B70De43bCb753b1F93B "executors(address)(bool)" 0xCB436Ba3acb945b3fc8EE6345857262584356595 --rpc-url base   # true
$ cast call --from 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $OUTER --rpc-url base               # 0x
$ cast call --from 0xCB436Ba3acb945b3fc8EE6345857262584356595 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $OUTER --rpc-url base               # reverts NotOwner() (0x30cd7471)
$ cast estimate --from 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $OUTER --rpc-url base
```

All four were run on 2026-10-12: `true`, `0x`, `NotOwner()`, 43,839 gas.

If the tripwire fires, the operator broadcasts with the owner's key, typed at
the prompt:

```
$ cast send 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $OUTER --rpc-url base --interactive
$ cast call 0x8940B565D050974b2b589B70De43bCb753b1F93B "executors(address)(bool)" 0xCB436Ba3acb945b3fc8EE6345857262584356595 --rpc-url base   # false
```

Then stop the host (`systemctl stop apex-shadow`) and treat the instance as
compromised: terminate it. A new trader needs its own `setExecutor(new, true)`
and a new `signer.address` in `ops/shadow.base.yaml`.

## 7. Updating

One command, from the operator's machine, signed in as for `remote.sh`:

```
$ ops/host/ship.sh --dry-run <revision>   # deploy.sh, the S3 keys and the host's script; nothing is sent
$ ops/host/ship.sh <revision>             # restarts apex-canary, and no other unit
$ ops/host/ship.sh --rollback <short>     # the rollback line a ship prints: puts back what it replaced
```

`--restart <unit>` restarts another unit instead, in a ship or a rollback.
Since §10b that is never `apex-shadow`: it conflicts with the canary, and
starting it stops the canary. A ship never starts a stopped unit.

A ship is one SSM command of up to two hours, most of it the build:
- `deploy.sh` runs first. `dist/` then goes to
  `s3://apex-shadow-dist-<account>/<short>/`, each file presigned for an hour.
  The URLs reach the host inside the command, and `curl` reads each from
  stdin: none is on a command line. SSM's command history keeps them, past
  their hour.
- The host fetches the files into `/root/dist/<short>/`. It refuses unless
  `MANIFEST.sha256` hashes to the value `deploy.sh` printed and
  `sha256sum -c` passes.
- It saves `bin/apex`, `REVISION`, `ops/`, `scripts/` and `var/armed`'s
  runtime hex in `/root/rollback-<installed short>/`.
- It unpacks all but `ops/` and `scripts/` over `/opt`, with fresh mtimes.
  It then builds as apex at nice 19, beside the running canary.
  - The fresh mtimes matter: `git archive` stamps every file with the
    commit's time, and cargo skips a source older than its last build, even
    one that changed.
  - A restart during the build boots the old binary on its own `ops/`. The
    census restarts the canary daily, after its 00:20 UTC run.
  - A failed build installs nothing and restarts nothing.
- Then, back to back, it installs `ops/`, `scripts/`, the binary, `REVISION`
  and any `LeanExecutor*.runtime.hex` in the package. A failure there puts
  the saved files back.
- It restarts the unit and waits up to three minutes for the boot's last
  lines. It prints those that matter (ARMED.md §5k's grep, from the restart
  on) and the rollback command.
  - It ends UNHEALTHY if the unit is not active or systemd restarted it.
    Read the lines, then roll back.
- It never touches `var/apex` and installs no unit file. It names any
  installed unit that differs from the revision's `ops/host/`.
- `/root/ship.log` keeps each command's outcome. `/root/ship.lock` lets only
  one command run at a time.

The manual fallback, in an SSM session (`-m`: fresh mtimes, as above):

```
$ ops/host/deploy.sh <revision>     # then §2's transfer and checks
# tar -xzmf /root/dist/apex-*.tar.gz -C /opt && chown -R apex:apex /opt/apex && chown root:root /opt/apex/bin
# sudo -u apex -H bash -c 'cd /opt/apex && ~/.cargo/bin/cargo build -j 4 --release --locked -p apex-runtime --bin apex'
# install -o root -g root -m 0755 /opt/apex/target/release/apex /opt/apex/bin/apex
# install -o root -g root -m 0644 /root/dist/REVISION /opt/apex/REVISION
# systemctl restart apex-canary
```

The same revision restarted is the same run, and so is a new revision on the
same run (ARMED.md §5k). Neither archives `var/apex`: an archive resets the
contest sample, the census day and the reactive canary's stop file. Only a
new run (the shadow's new fourteen-day clock) archives, by hand, with the
unit stopped (`apex-canary` since §10b):
`systemctl stop apex-canary && mv /opt/apex/var/apex /opt/apex/var/run-<n> && install -d -o apex -g apex /opt/apex/var/apex`.
A ship after that leaves the canary stopped. The census's daily restart
does not: it starts a stopped canary.

Then link the last eight complete days' flashblock ledgers back. Hard links
use no space, and the archive keeps its copies.

```
# for f in $(ls /opt/apex/var/run-<n>/flashblocks-*.jsonl | sort | tail -9 | head -8); do ln "$f" /opt/apex/var/apex/; done
```

- The daily census (`apex-targets`) counts a cached race day as current only
  while that day's ledger is in `var/apex`.
- Without them it recomputes every day from block timestamps, and stops at the
  first public endpoint with pruned history (2026-10-29: "pruned history
  unavailable", no targets written).
- The archive day's own ledger stays split: the new run writes from the
  restart on, so that census day misses the hours before it.

The archive also clears the reactive canary's halt and its stop file, both in
`var/apex`. A halted canary sends again at the next start. Unless it should,
touch the stop file before starting:

```
# sudo -u apex touch /opt/apex/var/apex/canary.stop
```

On 2026-10-29 the restart after the R37 archive sent two live reactive
transactions before the stop file was touched. Both reverted, costing about
0.0000018 ETH.

## 8. The contest analysis

On the host, with only the BlockPI key in the analyzer's environment:

```
# cd /opt/apex/scripts/data
# APEX_SECRET_BLOCKPI_KEY="$(sed -n 's/^APEX_SECRET_BLOCKPI_KEY=//p' /etc/apex/shadow.env)" \
    python3 race_analysis.py --dir /opt/apex/var/apex --delta-ms <δ from §3> --out /root/race_rows.jsonl
```

It prints G1 and G2 (`g1_pass`, `g2_pass`), the share of contested gaps we
would have landed ahead of the rival (`ahead_share`), and the rivals' offsets
from the trigger's flashblock.

## 9. Armed-shadow (R26)

The shadow's `armed` worker arms the best routes' gaps pass after pass, the way
validity transactions would wait in Base's builder: built and recorded, never
sent (`var/apex/armed-YYYY-MM-DD.jsonl`). `apex armed-eval` judges each arm
once its window has closed. It asks whether the arm would have fired, whether
it would have won against the rival and at which bid, and what it would have
netted (`var/apex/armed-verdicts-YYYY-MM-DD.jsonl`).

Install the timer (once, after the binary from §4 or §7):

```
# install -m 0644 /opt/apex/ops/host/apex-armed-eval.service /opt/apex/ops/host/apex-armed-eval.timer /etc/systemd/system/
# systemctl daemon-reload && systemctl enable --now apex-armed-eval.timer
```

Checks:

```
# systemctl list-timers apex-armed-eval.timer       # next run within 5 minutes
# journalctl -u apex-armed-eval -n 20 --no-pager     # each run prints {"judged":…,"fired":…,"cursor":…}
$ ops/host/remote.sh armed                           # the bid curve so far
$ ops/host/remote.sh                                 # the "armed" and "moves" lines
```

**Reading the summary.** It is keyed by UTC day, then by bid fraction `f`
in per mille (50 = 5% of the arm's expected surplus bid as priority fee):

- `fires`: arms whose predicates all held at some transaction in their
  window. A higher rung of the same slot firing on the same transaction
  counts once.
- `wins_optimistic` and `wins_pessimistic`: won if we landed in the
  trigger's flashblock, or in the next one.
- `net_usd_*`: what the wins netted after gas at the block's base fee, the
  bid and the L1 fee. Intermediate residue is not counted.
- `included_reverts`: fires that would have landed and reverted; their fee
  is a cost.
- `simulated` and `sim_agreed`: fires checked with `eth_simulateV1`, and how
  many agreed with the exact quote to the wei.
  - The simulation replays the whole fire block so far, then the transaction
    that would execute in that block, a renewal's own after one.
  - Before R26.1 it replayed only the pool-touching transactions, and a
    disagreement meant nothing. Since then, one is a finding: re-run it by
    hand before believing either side.
- `unfired_trigger_unmet` and `unfired_band_missed`: arms that never fired.
  Either the trigger pool never moved far enough, or it did while the other
  pool was outside its band.
  - Mostly unmet: the rungs are further out than the market moves in a
    window.
  - Mostly band missed: the bands are too narrow, or the arms are too old
    for the pools they watch.

**Gate A** (spec §6) needs all of these before the live pilot:
- at least 3 days of armed-shadow and at least 30 fires;
- a positive pessimistic net per day at some `f`;
- the simulation agreeing on at least 95% of checked fires;
- the operator's approval.

The status lines:
- `armed`: arms, renewals, armable slots, unarmable pools (boot layout
  check), the engine's last pass in ms;
- `armed pass` (R27.1): how the engine keeps up, averaged over the run. A slot
  is a cycle with one of its pools as the trigger. A slot whose pool changed
  is not armed until it is repriced, so the share "priced at the book as it
  stood" is the share a sender could take, and "left waiting a pass" is the
  backlog. A pass prices on all but one of the machine's cores for 150 ms,
  changed slots first, and the next follows at once while any slot waits
  (50 ms later when none does). A low share with slots waiting means the
  pass is saturated: fewer slots, fewer rungs or more cores;
- `lenders` (R27): what each flash lender holds of WETH. A trade borrows from
  Balancer while its holding covers the size, and from the Morpho lender above.
  Arms past Balancer's holding are labelled `"lender": "morpho"` in
  `armed-*.jsonl`. "morpho not configured" means `lenders.morpho` is absent from
  the config. "at 83,000 gas over Balancer" is what a Morpho loan is priced at
  while the Morpho lender and the executor each hold some WETH, read at boot;
  122,000 means one of them holds none (the boot log warns), and
  `script/SeedWethDust.s.sol` puts 1 wei back. Send it through an RPC other
  than BlockPI's protected endpoint, which refuses transactions to WETH;
- `moves`: every applied Swap checked against the move model.
  - **Wrong ticks are the model's error and should stay near zero.**
  - Liquidity changes are mints and burns the book had not applied yet. On
    Base's Slipstream and Uniswap pools, liquidity is added and removed
    around swaps, so expect 7–13% (the 2026-10-12 smoke runs).


## 10. The canary (R28)

`apex canary` is the shadow's process with its reactive lane **sending real
transactions** from the trader key, one at a time, under the limits in
`ops/canary.base.yaml`. The armed lane stays in shadow. It writes the same
report, misses, race and flashblock files as the shadow, so `shadow-status.sh`
works unchanged and adds a `canary` line. The spec is
`docs/superpowers/specs/2026-10-15-live-canary-design.md`.

### a. The owner's two transactions, in this order

Both are signed by the owner (`0x69D5…8A3`), typed at the prompt. Dry-run them
first (`BLOCKPI_KEY` exported from `.env` for foundry's `base` endpoint, never
on the command line; or `--rpc-url https://mainnet.base.org`).

1. **Point profit and fees at the owner.** The executor pays both to the
   BatchRouter today, which cannot withdraw them. The canary refuses to start
   until `profitRecipient()` and `feeRecipient()` read the owner.

```
$ PR=$(cast calldata "setProfitRecipient(address)" 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3)
$ FR=$(cast calldata "setFeeRecipient(address)" 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3)
$ OUTER=$(cast calldata "multicall(address[],bytes[])" "[0x8940B565D050974b2b589B70De43bCb753b1F93B,0x8940B565D050974b2b589B70De43bCb753b1F93B]" "[$PR,$FR]")
$ cast call --from 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $OUTER --rpc-url base   # 0x
$ cast call --from 0xCB436Ba3acb945b3fc8EE6345857262584356595 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $OUTER --rpc-url base   # NotOwner() (0x30cd7471)
$ cast estimate --from 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $OUTER --rpc-url base
$ cast send 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $OUTER --rpc-url base --interactive
$ cast call 0x8940B565D050974b2b589B70De43bCb753b1F93B "profitRecipient()(address)" --rpc-url base   # 0x69D5…8A3
$ cast call 0x8940B565D050974b2b589B70De43bCb753b1F93B "feeRecipient()(address)" --rpc-url base      # 0x69D5…8A3
```

2. **Fund the trader with 0.0014 ETH.** The owner keeps ~0.000065 ETH for the
   on-chain kill switch below (~61,000 gas at a few thousandths of a gwei).

```
$ cast send 0xCB436Ba3acb945b3fc8EE6345857262584356595 --value 0.0014ether --rpc-url base --interactive
$ cast balance 0xCB436Ba3acb945b3fc8EE6345857262584356595 --rpc-url base --ether   # 0.0014
```

Dry-run on 2026-10-15 through `https://mainnet.base.org`: the recipient change
`0x` as the owner, `NotOwner()` as the trader, 50,893 gas; the funding 21,000
gas; gas price 0.006 gwei.

### b. From shadow to canary

The shadow's 14-day run ends here: archive it first.

```
# systemctl stop apex-shadow && systemctl disable apex-shadow
# mv /opt/apex/var/apex /opt/apex/var/run-10 && install -d -o apex -g apex /opt/apex/var/apex
# (install the build as in §7)
# install -m 0644 /opt/apex/ops/host/apex-canary.service /etc/systemd/system/apex-canary.service
# systemctl daemon-reload && systemctl enable --now apex-canary
```

`apex-canary.service` reads the same `/etc/apex/shadow.env` (the endpoint key
and the trader key) and conflicts with `apex-shadow.service`: the two share the
trader key and its nonces, and starting one stops the other.

### c. Checks

```
# journalctl -u apex-canary --no-pager | grep -E "canary booted|the canary sends through|the canary's ledger is read"
# cd /opt/apex && scripts/shadow-status.sh          # the `canary` line: sent, landed, reverted, refused, net, lost, open
# tail -3 /opt/apex/var/apex/canary.jsonl           # each send's record, then its outcome
```

- **The first send is also the test of BlockPI's address screen** for a
  trader → executor transaction. A refusal costs nothing and appears as a
  `refused` outcome with the endpoint's message; two in a row halt the canary.
- A boot that says `the executor pays profit to … not canary.profit_recipient`
  means step a.1 has not landed.

### d. Stopping it

- **Soft:** `touch /opt/apex/var/apex/canary.stop`. The risk gate refuses every
  candidate while the file exists; remove it to resume. Not a halt.
- **Halts** (loss cap 0.001 ETH on losing trades, 5 reverts in a row, 2 refused
  sends in a row, an unresolved or unexplained transaction, the nonce tripwire,
  100 landed trades) are written to `canary.jsonl` and survive a restart. The
  status line says `HALTED: <reason>`. After reviewing it:

```
# systemctl stop apex-canary && sudo -u apex /opt/apex/scripts/canary-reset.sh /opt/apex/var/apex/canary.jsonl && systemctl start apex-canary
```

- **Hard, the owner's own, on chain.** Open the executor's circuit, or revoke
  the trader (§6). The live reader reads `isCircuitOpen()` and
  `executors(trader)` every block, so either one stops sends at the next block,
  before any gas is spent:

```
$ TRIP=$(cast calldata "multicall(address[],bytes[])" "[0x8940B565D050974b2b589B70De43bCb753b1F93B]" "[$(cast calldata 'tripCircuit()')]")
$ cast call --from 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $TRIP --rpc-url base   # 0x
$ cast send 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $TRIP --rpc-url base --interactive
$ cast call 0x8940B565D050974b2b589B70De43bCb753b1F93B "isCircuitOpen()(bool)" --rpc-url base   # true
```

  To close it again, the same with `resetCircuit()`. Dry-run on 2026-10-15:
  `0x` as the owner, 60,814 gas.
- **Off:** `systemctl stop apex-canary`.

### e. The profit

It arrives at the owner as WETH. Unwrapping calls WETH, which BlockPI's
protected endpoint refuses (`-32605`), so use another RPC:

```
$ cast send 0x4200000000000000000000000000000000000006 "withdraw(uint256)" <wei> --rpc-url https://mainnet.base.org --interactive
```

## 11. The lean executor (R29)

`contracts/lean/LeanExecutor.sol` calls pools directly and keeps only the
on-chain checks the operator kept (trader-only access, the plan's deadline, the
profit floor, the circuit breaker): ~38% less gas on ticket 664's route
(348,462 against 566,972), more on Uniswap and PancakeSwap routes. The spec is
`docs/superpowers/specs/2026-10-17-lean-executor-design.md`. Its owner is the
owner EOA itself (`0x69D5…8A3`), not a router, so every owner call below goes
to it directly. Every transaction is the owner's, typed at the prompt, and
dry-run first through `https://mainnet.base.org` (never BlockPI's key).

### a. Deploy

```
$ forge script script/DeployLeanExecutor.s.sol --sig "run(address,address)" \
    0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 0xCB436Ba3acb945b3fc8EE6345857262584356595 \
    --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3
$ (the same, with --broadcast --interactives 1)
$ cast keccak $(cast code <executor> --rpc-url https://mainnet.base.org)   # the logged code hash
$ cast call <executor> "executors(address)(bool)" 0xCB436Ba3acb945b3fc8EE6345857262584356595 --rpc-url https://mainnet.base.org   # true
$ cast call <executor> "profitRecipient()(address)" --rpc-url https://mainnet.base.org   # 0x69D5…8A3
```

The script logs `<executor>` and its runtime code hash, which go into the
configuration (c). Dry-run on 2026-10-19 at the owner's nonce 15: the executor
at `0xd25B…f2c5` with runtime code hash `0xb513…336a`, 1,517,232 gas, ~0.000016
ETH at 0.0103 gwei.

### b. Seed the dust

A few units of each of the universe's 13 middle tokens at the executor, 1 wei
of WETH there and 1 wei at the owner, so no trade writes a balance from zero
(17,100 gas a slot). The arguments are in `test/fork/SeedLeanDust.t.sol`'s
`universe()`, which proves every purchase on a fork:

```
$ forge script script/SeedLeanDust.s.sol --sig "run(address,address[],uint8[],address[])" \
    <executor> "[<tokens>]" "[<kinds>]" "[<pools>]" \
    --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3
$ (the same, with --broadcast --interactives 1)
```

Dry-run on 2026-10-19: all 13 seeded, 4,175,670 gas, ~0.0000445 ETH. With the
deploy, ~0.00006 ETH of the owner's ~0.000164.

### c. Switch the canary

In `ops/canary.base.yaml` and `ops/shadow.base.yaml`: `executor.address` the
deployed one, `executor.code_hash` its hash, `executor.plan_version: 3`. Deploy
to the host as §7 and §10.b do. The boot refuses to start unless
`profitRecipient()` reads `canary.profit_recipient`.

### d. Retire the old executor

The old executor stays deployed; the owner revokes the trader on it, through its
router, so the trader key reaches only the lean one:

```
$ REVOKE=$(cast calldata "multicall(address[],bytes[])" "[0x8940B565D050974b2b589B70De43bCb753b1F93B]" "[$(cast calldata 'setExecutor(address,bool)' 0xCB436Ba3acb945b3fc8EE6345857262584356595 false)]")
$ cast call --from 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $REVOKE --rpc-url https://mainnet.base.org   # 0x
$ cast send 0x9ecde68C269EbbaFD44bbB4DfC9D6716B47952C2 $REVOKE --rpc-url https://mainnet.base.org --interactive
$ cast call 0x8940B565D050974b2b589B70De43bCb753b1F93B "executors(address)(bool)" 0xCB436Ba3acb945b3fc8EE6345857262584356595 --rpc-url https://mainnet.base.org   # false
```

The owner can still `sweep` it through the router.

### e. The owner's stops on the lean executor

The live reader reads `isCircuitOpen()` and `executors(trader)` every block, as
it did for the old executor, and every trade checks both on chain:

```
$ cast send <executor> "tripCircuit()" --rpc-url https://mainnet.base.org --interactive    # resetCircuit() to close
$ cast send <executor> "setExecutor(address,bool)" 0xCB436Ba3acb945b3fc8EE6345857262584356595 false --rpc-url https://mainnet.base.org --interactive
```

## 12. Denim (R41, R41.1)

Base runs Denim since 2026-11-05 18:00:00 UTC; the regime and how to check it
are in `ops/host/ARMED.md` "Denim". At the fork R41's switch
(`apex-denim-switch.timer`) wrote two drop-ins,
`/etc/systemd/system/apex-canary.service.d/denim.conf` and
`/etc/systemd/system/apex-armed-eval.service.d/denim.conf`, which pointed the
units at the Denim configs. R41.1 made the base configs the Denim ones and
retired the switch. Its deploy, once, after the tarball is unpacked and the
binary installed (§7), in place of the restart (`rmdir` refuses a directory
that holds another drop-in):

```
# rm /etc/systemd/system/apex-canary.service.d/denim.conf /etc/systemd/system/apex-armed-eval.service.d/denim.conf
# rmdir /etc/systemd/system/apex-canary.service.d /etc/systemd/system/apex-armed-eval.service.d
# systemctl disable apex-denim-switch.timer && rm /etc/systemd/system/apex-denim-switch.service /etc/systemd/system/apex-denim-switch.timer
# rm /opt/apex/ops/canary.denim.yaml /opt/apex/ops/shadow.denim.yaml /opt/apex/ops/host/denim-switch.sh
# systemctl daemon-reload && systemctl restart apex-canary
# systemctl cat apex-canary | grep -E "^# /etc|^ExecStart"       # the unit alone, ops/canary.base.yaml
```

The tarball unpacks over the tree and deletes nothing, hence the `rm` of the
retired files; `deploy.sh` and `provision.sh` never touch `*.service.d/`.

**Do not archive `/opt/apex/var/apex` between now and 11-07** (§7's archive
step): it would take `canary.stop` and the flashblock ledgers the daily census
reads with it. Restart without archiving.

