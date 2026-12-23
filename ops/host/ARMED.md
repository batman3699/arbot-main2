# Armed-live (Task 8.5 R36)

The armed lane sends its arms as validity transactions: each waits in Base's
builder for its trigger and costs nothing unless it lands. It runs inside
`apex canary`, from 16 senders of its own (one per slot), never the trader.
The design is `docs/superpowers/specs/2026-10-23-armed-lane-v2-design.md`;
the plan, `docs/superpowers/plans/2026-10-23-armed-lane-v2.md`.

Every cap is in `ops/canary.base.yaml`'s `armed:` section, which the engine
and the live worker both read: the daily loss budget (0.01 ETH, realized
losses plus the worst case of everything pending), the tip cap, the size
cap, the L1 fee bound and each sender's reserve. `armed.live:` says only where
things are.

Paths below are the host's. `#` is root on the host, `$` the operator's
machine.

Armed-live's own files are in `/opt/apex/var/armed/`: the senders' keys,
the live ledger, the census's targets and the kill file.
- It is the only place the unit, which runs as `apex` under
  `ProtectSystem=strict`, can both read and write.
- A new revision's archive of `/opt/apex/var/apex` (README §7) leaves it in
  place.

## 1. Before the first live boot, in this order

### a. The senders' keys (the host)

```
# install -d -o apex -g apex -m 0700 /opt/apex/var/armed
# sudo -u apex /opt/apex/bin/apex keys new --count 16 --out /opt/apex/var/armed/armed.keys
```

It prints the 16 addresses and nothing else.
- The file is created 0400, owned by `apex`, and never overwritten: a second
  run refuses.
- `apex canary` refuses a keys file anyone but its owner can read, and one
  whose count is not `armed.max_arms`.
- Back it up the way `/etc/apex/shadow.env` is backed up. Never copy it off
  the host.

### b. `ops/armed-senders.json` (the operator)

Copy `ops/armed-senders.example.json` to `ops/armed-senders.json` and put the
16 printed addresses in `senders`. Addresses only: no key goes in it.
`amount_wei` is what each sender is topped up to (0.002 ETH in the pilot).

### c. The owner's two transactions, then their check

Both are signed by the owner (`0x69D5…8A3`), typed at the prompt. Dry-run each
first; the dry run reads Base through the public endpoint and sends nothing.

```
$ forge clean
$ forge script script/AuthorizeArmedSenders.s.sol --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3
$ forge script script/AuthorizeArmedSenders.s.sol --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 --broadcast --interactive
$ forge script script/FundArmedSenders.s.sol --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3
$ forge script script/FundArmedSenders.s.sol --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 --broadcast --interactive
```

- Ignore the 21 "failed to parse" warnings: they are known and harmless.
- **Authorize** calls `setExecutor(sender, true)` on the lean executor for
  each sender, then checks `executors(sender)` reads true for every one. The
  dry run on 2026-10-25, with the 16 senders made on the host, showed 16
  calls, every sender reading true afterwards.
- **Fund** tops each sender up to `amount_wei`. A sender already at or over
  it is sent nothing, so a second run refills rather than doubles. The owner
  needs 16 × 0.002 = 0.032 ETH, plus gas, on Base. The dry run on
  2026-10-25 showed 16 transfers, 0.032 ETH in all.
  `test/ArmedSenders.t.sol` covers the top-up.
- **Revocation:** set `"allowed": false` and run Authorize again.
  - Armed-live reads `executors(sender)` and the executor's circuit on every
    head, and stops sending from a revoked sender at the next one
    (`skipped.revoked`).
  - A transaction already in the builder can still land in its window (up
    to 10 s), revert at `NotTrader` and pay gas. Touch the kill file first,
    and revoke once the window has passed.

### d. The API probe (the host)

Run it once, with the armed lane in shadow, on a sender armed-live's ledger
has no record of. Its nonce moves, and the boot trips on a sender whose
nonce the ledger did not leave there; the probe refuses a sender the ledger
knows.

```
# bash -c 'set -a; . /etc/apex/shadow.env; set +a; cd /opt/apex && bin/apex validity-probe --config ops/canary.base.yaml --sender 15'
```

As root: `/etc/apex` is root's alone, and root reads the 0400 keys file.
The environment file is sourced into the process, never printed.

It prints one JSON line per case, each ending in `"pass": true` or `false`;
the exit status is 0 only if all nine pass. The cases, in the order they
run (9 straight after 5):

1. A predicate that can never hold expires.
2. One already true lands within two blocks.
3. One held past a same-nonce replacement at the same fees expires. The
   replacement's answer and `base_transactionStatus` are printed.
4. The nonce is sent again after that bound has passed.
5. An arm's eight predicates, all true, land.
6. Five back-to-back bumps of an eighth each expire.
7. `evicted` (P0-3, the audit of 2026-12-01): a never-true transaction at
   1 wei a gas, far under the full pool's floor, its
   `base_transactionStatus` asked every half second until its bound
   (25 blocks). `status` lists each answer it gave, the head it was first
   seen at and the milliseconds after the send.
8. `kept`: the same at twice `armed.validity_floor_wei_per_gas` (at least
   1 gwei), watched the same way: what a held transaction answers.
9. `guard` (P0-1c, 2026-12-06): a plan 4 arm through an Aerodrome pool at
   its most, all true, lands: seven predicates over three addresses, four
   of them whole words with no mask, the fee guard exactly as
   `armed::predicate::aerodrome_fee` builds it (§5f). 5's eight are masked
   words of one address, so before 9 no run had sent a whole word or a
   second address. If 9 fails while 5 passes, Base refuses the guard's
   shape: every plan 4 arm through Aerodrome would be refused at its send.
   Keep `executor4` off until 9 passes. It runs straight after 5, because
   7 and 8 leave a tip far over the default at the nonce.

It costs about three 21,000-gas transactions from sender 15 (2, 5 and 9);
1, 3, 4 and 6 to 8 never land.

Since R39 went live (10-29), its ledger knows every key of `armed.keys`,
sender 15 included. §5k step 3 runs the probe on `armed24.keys` 23 instead,
a key no lane has sent from.

**P0-3: reading 7 against 8.** Nothing in the repo yet says what an evicted
validity transaction's status reads. If 7's answers turn to something 8's
never show (`unknown`, an error) while 8's stay `pending`, that answer is
the eviction signal. If 7 reads `unknown` from its first answer, "unknown"
may also mean "not yet seen", and a sender is freed only after K such
answers in a row. Until a run has said which, the live worker frees no
sender on a status: an evicted arm holds its sender for its window, as
today. The engines and the live worker already send nothing under
`armed.validity_floor_wei_per_gas` (§5i), which stops most evictions
before they happen.

**The run on 2026-10-25** (sender 15, from the host) passed all six cases.
The sequencer answered every send in 12–24 ms. Three findings for live:
- *Replacement:* a held transaction is replaced only at higher fees
  (case 3's same-fee replacement: `replacement transaction underpriced`).
  The worker's eighth-higher bumps were all accepted (case 6).
- *After its bound,* a transaction's nonce takes the same fees again
  (case 4). A renewal begins where the engine's window ends, so it normally
  needs no bump.
- *An expired hash* can be sent again with new predicates, and lands when
  they hold (cases 2 and 5 re-sent identical bytes). Armed-live never
  repeats a hash: each renewal carries a fresh deadline.

### e. Gate A′: one day of armed-shadow on the targets

With `armed.mode: shadow` and `armed.targets` set, run at least a day. The
gate passes when all four hold:

- quote and simulation agree on ≥ 95% of fires (`ops/host/remote.sh armed`);
- every armed pool's words matched the book (no "never armed" boot warnings);
- the probe passed;
- BlockPI RU stayed under budget.

### f. Going live

Set `armed.mode: live` in `ops/canary.base.yaml`, deploy it (README §7), and
restart:

```
# systemctl restart apex-canary
# journalctl -u apex-canary --no-pager | grep -E "armed-live sends|armed-live's ledger is read"
```

The boot refuses, naming the cause, when any of these holds:

- the keys file holds a key count other than 16;
- the executor does not list a sender in `executors(address)`;
- the targets are missing, stale or not `ok`;
- `armed.live` is absent.

Switched on 2026-10-29 (UTC), the operator's decision, after gate A″ (§3g),
the owner's deploy (§3a–c) and six of six real-contract simulations agreeing.

Nothing is sent until three things are done:

- every transaction the ledger left pending is settled (landed or expired);
- every sender's nonce is read;
- twenty heads have shown the configured cadence (about 40 s).

## 2. Running

### Reading it

```
$ ops/host/remote.sh live
```

That prints the report's `armed` section. `armed.live` carries:

- **Counts:** `submitted`, `accepted`, `refused`, `silent` (may have been
  sent), `skipped` by reason, `landed`, and `won` (landed and paid).
- **Money:** `gross_wei`, `cost_wei`, `net_today_wei`; `reserved_wei` (the
  worst case of everything pending) against `budget_wei`.
- **State:** `halted`, the measured and configured cadence, and
  `expiry_horizon_blocks` (the furthest pending bound past the last head).
- **`senders`:** each sender's balance, nonce and pending worst case, and
  `days_left` at the last day's spend.

`skipped.balance` means a sender cannot pay its worst case and keep its
reserve: run Fund again. `skipped.rate`, `held`, `held_now` and
`rate_refused` are the send rate's (§5j). `skipped.size` counts arms over `max_size_wei`
(`max_size_usdc` for a USDC arm). Since R39 the engine ranks no rung over its
cap, so this stays at 0: a count means the engine and the worker disagree.
`armed.live_dropped` counts engine passes that found the send queue full.

### Stopping it

- **Soft:** `touch /opt/apex/var/armed/armed.disable`. Nothing new is sent
  while the file exists; pending transactions still settle. Remove the file
  to resume. It is not a halt.
- **By itself:** nothing is sent while the owner's stops were last read more
  than three block times ago, which is what a frozen head feed looks like.
- **Halts** are written to `/opt/apex/var/armed/armed-live.jsonl` and survive
  a restart. `halted` names the reason.
  - *The loss cap:* the day's realized loss reached the budget. It ends at
    the next UTC midnight, and a reset does not clear it.
  - *The tripwire:* a sender's nonce moved with no receipt among our
    transactions, moved by more than one, or a receipt did not read.
    - The nonces it cannot account for are written off at their worst case,
      which counts against the day's budget (`abandoned` in the ledger).
    - It holds until reset, after you have found what moved the nonce. A
      reset takes every idle sender at the chain's nonce from then on:

```
# systemctl stop apex-canary
# sudo -u apex bash -c 'printf "{\"kind\":\"reset\",\"at_ms\":%s}\n" "$(date +%s%3N)" >> /opt/apex/var/armed/armed-live.jsonl'
# systemctl start apex-canary
```

- **Hard, the owner's own, on chain:** the executor's circuit
  (`tripCircuit()`), or the revocation in §1c.
  - Either stops every send from the next head.
  - Touch the kill file first: a transaction already waiting can still land
    in its window, revert and pay gas.
- **Off:** set `armed.mode: shadow` and restart.

### The live ledger

`armed-live.jsonl` is the record of every send, and the boot replays it.

- Never move, truncate or edit it while armed-live is on, except to append a
  reset. Without it, the boot cannot settle what was pending, and a landing
  would go unaccounted against the day's budget.
- It lives in `var/armed`, so README §7's archive of `var/apex` leaves it
  where it is.
- It grows by about 100 MB a day at the full renewal rate. The boot compacts
  it once it passes 10,000 records:
  - every landing, abandonment, halt and reset stays, with every record a
    pending transaction or a nonce view needs;
  - skips and settled renewals go;
  - the original is kept beside it as `armed-live.<ms>.jsonl`;
  - the compaction is used only if it replays to the same state.
- The daily restart therefore keeps it to about a day's worth.

### The daily census

`apex-targets.timer` runs `arb_census.targets` once a day. It writes
`/opt/apex/var/armed/targets.json` and restarts `apex-canary`, so the new
targets load.

A file that is not fit to arm (`ok: false`) goes beside it as
`targets.unfit.json`, never over the last good one. The job then fails, so
the canary is not restarted into a live boot that would refuse it.

- Each restart settles the pending transactions and waits for the cadence
  again: about 40 s without sends.
- The census reads the live ledger for "ours vs the market".
- It reads the flashblock ledgers in `var/apex`. A new revision's archive
  moves those, so until a day passes it falls back to block offsets.
- Targets older than `targets_max_age_s` (2 days) stop a live boot.
- R41.2: winners bid by the gap they take, so each route's bids are banded
  by gap value (under $1, $1-3, $3-10, $10 up). A rung bids against its own
  band's winners, or the route's R36 list where the route has fewer than
  twenty there. The race census reads receipts from $1 only, so the census
  also reads 40 of each selected route's cheaper trigger-block winners a day
  into the day's cache ("read N cheap winners' receipts"). The first run
  backfills the seven days, about 20 minutes over the public endpoints;
  after that it is about 3 minutes a run.
- Why (2026-11-05): with $1 winners alone, the AXIS/USDC route's sample was
  the 10-29 spike's 3.2 gwei bids, so its cheap rungs ranked at about nothing
  and R39 stopped landing. Its cheap winners bid 1-80 Mwei a gas.
- **Where we rank** (the audit's P3, 2026-12-06): from `scripts/data/`,
  `python3 -m arb_census.report --ours <every executor we send to>` adds
  the bots by net over the census window. A bot is the contract its keys
  call, and ours are one row. It prints our rank. A rival behind several
  contracts counts as several, so the rank can read better than it is.

### Denim (since 2026-11-05)

Base's Denim hardfork activated at **2026-11-05 18:00:00 UTC** (timestamp
1793901600, from the `base/base` v1.5.1 client): 200 ms blocks, and no
flashblocks, `pendingLogs` or `pending` tag. R41
(`docs/superpowers/specs/2026-10-31-denim-readiness-design.md`) switched the
host on chain at the fork, with two systemd drop-ins; R41.1 made
`ops/canary.base.yaml` and `ops/shadow.base.yaml` the Denim configs, removed
the drop-ins and retired the switch (README §12). The switch's record is
`/opt/apex/var/apex/denim-switch.jsonl`.

**The regime.** Seven fields set it, and a test holds both files to them:
- `armed.block_time_ms: 200` and `armed.max_head_lag_ms: 1000`;
- `feed.pending_logs: false`, and no `flashblocks:` section;
- `policy.l1_every_blocks: 300` and `policy.max_evidence_age_blocks: 18000`
  (a minute and an hour);
- `policy.head_reads_every_ms: 2000`: the view, the TWAPs, the fees and the
  stops are read at most every 2 s, the 2 s regime's rate in wall time.

Armed-live sends only while the last twenty heads' own `timestampMs` keep
200 ms and the newest is at most 1 s old at the send; a head without
`timestampMs` stops sends. No request names `pending`. W is 10 s, 50 blocks,
inside Base's 60 s bound limit. A config that is half one regime and half the
other is refused at load, naming the field.

A booting process sends nothing until the reopened ledger's pending
transactions are settled, 20 stamped heads show 200 ms, the newest head is at
most 1 s old, the stops are fresh, and there is no kill file or halt; each is
checked again before every send.

**Checking it** (gate M's checks, at any time):
- the last report's `armed.live`: `chain_cadence_ms` 200, `head_lag_ms` under
  1000, `head_skips` counted, `heads_without_ms` 0; `stops_reads` and
  `head_reads.rounds` each rising by about 30 a minute, never more;
- the book is not Rebuilding, logs arrive every minute, no reconnect storm (a
  check by eye; the predicates are what stop a stale book from trading);
- the arms carry a bound of head + 50 and `start_at`, and are accepted;
- `rpc` (HTTP bytes by method) per hour within 1.5x of the 2 s regime's
  (R41's boot, 11-04: about 190 MB/h, 167 MB of it `eth_call`); `feed.bytes_heads`
  about 10x it and no `bytes_pending_logs`, the feed about 0.9x in all;
- `denim-check` against BlockPI for 5 minutes; the verdict is the last line:

```
# systemd-run --uid=apex --wait --pipe -p WorkingDirectory=/opt/apex -p EnvironmentFile=/etc/apex/shadow.env /opt/apex/bin/apex denim-check --config ops/canary.base.yaml --for-s 300 | tail -1
```

**Responses:**
- **refusals naming the bound:** set `armed.window_s: 6` (30 blocks) in
  `ops/canary.base.yaml` and restart;
- **BlockPI frozen or storming:** `touch /opt/apex/var/armed/armed.disable`,
  test the key over HTTP for the error code (402 or 503 is prepaid RU run
  out); then wait, or a second websocket (R41 decision 4);
- **lag p99 over 1000 ms while BlockPI is otherwise healthy:** the guard is
  idling the lane on delivery. Raise `armed.max_head_lag_ms` (up to 5000) only
  if the lag is steady rather than growing;
- **RU rising:** stop `apex-canary` and read the per-method counters.

**There is no going back to 2 s.** The kill file stops sends at once and the
process keeps measuring; stopping `apex-canary` stops the RU.

**Not under Denim:** `apex send-probe` (it reads the nonce at `pending`).
`apex armed-moves-seed` turns hours into blocks at the configured block time,
so a seed must not reach back across the fork; `moves.json` persists across
restarts, so a restart needs no seed.

## 3. R37: the second executor (`LeanExecutor2`)

`LeanExecutor2` adds a start token (WETH or USDC), Uniswap v4 hops, and
PoolManager's flash accounting as a lender. The design is
`docs/superpowers/specs/2026-10-28-v4-usdc-armed-lane-design.md`. It is
deployed once, by the owner. Then every arm uses it, and the current
executor keeps only the halted reactive lane.

Nothing here happens before gate A″ passes and the operator approves the
deploy (the spec's phase 5). The order: the v4 inventory (§3e) and the
pre-deploy shadow (§3f), gate A″ (§3g), the operator's decisions 2–4 (§3h,
made 2026-10-29), then §3a–c.

### a. Deploy (the owner)

Read the owner's nonce once, first. Type the number it prints for `<N>`:

```
$ cast nonce 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 --rpc-url https://mainnet.base.org
$ forge clean
$ forge build script/DeployLeanExecutor2.s.sol
$ forge script script/DeployLeanExecutor2.s.sol --sig "run(address,address,uint64)" 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 0xCB436Ba3acb945b3fc8EE6345857262584356595 <N> --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3
$ (the same, with --broadcast --interactive)
```

- It prints the address and the runtime code hash, which become
  `armed.executor2.address` and `.code_hash`.
- The script refuses another chain. It checks the roles and Morpho's USDC
  approval before anything is broadcast.
- **One copy (since 2026-12-07).** The script deploys from the owner at nonce
  `<N>`, and refuses in simulation unless the owner's nonce is `<N>`:
  - The dry run first prints "LeanExecutor2 deploys to `<address>` at the
    owner's nonce `<N>`". The broadcast lands there or nowhere: set the
    senders file's `executor` (§3b) to it before broadcasting.
  - Once the broadcast is mined, the same command refuses and sends nothing:
    "the owner's nonce is `<N+1>`, not `<N>`: code at `<address>` means this
    deploy went out at nonce `<N>`; do not run it again".
  - On a refusal, `cast code <address>` decides. Code there is this deploy,
    done. None means another of the owner's transactions took `<N>`, perhaps
    one sent between the dry run and the broadcast: read the nonce again and
    dry-run again, to a new address.
  - Type `<N>` by hand. `$(cast nonce …)` inside the command would read the
    next nonce on a re-run, and deploy another copy.
  - `--interactive` takes the owner's key: the script broadcasts from the
    owner, and forge will not sign for it with another.
- Build the script's own files first ("Compiling 18 files"). Under via_ir the
  bytecode depends on what is compiled together:
  - the 18 files give code hash `0xb67e…9c7e`, which the shadow simulated and
    `forge test` ran on;
  - `forge script` straight after `forge clean` compiles 40 files, and a full
    build 83; both give `0x1de1…fd38`.
- Compare the dry run's printed hash with `code_hash` before broadcasting.
  Before the nonce check, each broadcast deployed another copy at the owner's
  next nonce: the two below.
- Done on 2026-10-29 (UTC): `0x443A997cF27Dac4BB32e007d4168492abC77ad6e`,
  owner nonce 89, block 53247811, code hash `0xb67e…9c7e`, 1,947,588 gas.
  Two other copies are unused and hold nothing; on each, the trader is still an
  executor:
  - nonce 88, `0x29b92ef48A001a76b2E649Fe309356ABD8bf66f6`, the 40-file build
    (`0x1de1…`);
  - nonce 90, `0x3F594BafD57aBc31F3db084713867bEb86d751Ed`, `0xb67e…`.

  The trader's revoke on both, with two more unused copies of
  `LeanExecutor3`, is §5k step 4.

### b. Authorize the 16 senders on it (the owner)

Set `executor` in `ops/armed-senders.json` to the new address. Then dry-run
and broadcast `AuthorizeArmedSenders.s.sol` exactly as in §1c, and check that
every sender reads true. The senders are the same 16, so no new keys are
needed. They stay at 0.002 ETH each (decision 2, §3h).

Done on 2026-10-29 (UTC): owner nonces 91–106, all in block 53248030,
739,256 gas, and all 16 senders read true on `0x443A…`. They are still
allowed on the R29 executor `0xd25B…f2c5` too (§3d).

### c. Point the runtime at it (the host)

- In both `ops/canary.base.yaml` and `ops/shadow.base.yaml`:
  - set `armed.executor2.address` and `armed.executor2.code_hash`;
  - remove `armed.executor2.runtime_code`, the pre-deploy simulation's state
    override.
- Deploy those (README §7) and restart.
- The boot checks the code hash. A mismatch arms nothing.

### d. Stopping it

As in §2:
- touch the kill file first;
- trip the circuit or revoke on `LeanExecutor2` itself;
- revoke on the old executor too, if a sender is still allowed there.

### e. The v4 inventory: one backfill, then daily

v4 pools live in `data/base/uniswap_v4/pools.jsonl` (outside git, like every
inventory), one record per pool, folded from PoolManager's `Initialize` logs by
`scripts/data/v4_inventory.py`. Records carry no depth, so a v4 pool loads only
when the census targets it (a targeted pool loads below the floor). The loader
then applies the hook allowlist (`ops/v4-hooks.base.json`), and refuses dynamic
fees. R60: a pool of native ETH (currency0 `address(0)`) loads under WETH's
name, its key marked `native`, so its cycles meet WETH's; only an ETH/WETH pool
is refused. Only the sized lane trades it, on R60's `LeanExecutor3` (§5e);
R39's `LeanExecutor2` has no native hop and builds no arm through one.

R59: a pool with no hook is admitted on PoolManager's code, which its swaps
run. Its key address holds none, and until R59 every hookless pool logged "not
admitted: NoBytecode" at boot and at each full reload. That admission is the
reactive lane's alone, which trades no v4 pool, so nothing was lost but the
warning; the boot's `admitted=` now equals its `pools=`.

R50: a protocol fee is composed into the pool's fee at its read, as v4-core's
`calculateSwapFee` does: the pool's swaps step on `pf + lp − pf·lp/1e6`, so
pricing stays exact. The proof is a V4Quoter fixture on target route #2's pool
(`tests/fixtures/v4_protocol_fee_quotes.json`).
- Only a fee that differs by direction is refused ("asymmetric protocol fee").
  The book holds one fee a pool. All 1,431 pools Uniswap switched on Base from
  2026-11-17 to 11-20 set both directions alike.
- The feed follows `ProtocolFeeUpdated` for the subscribed pools. A change
  reads its pool again, and keeps reading it at each new head until a read at
  or after the change's block holds it. Until then (about one block) the pool
  is priced at its old fee.
- R39's lane trades these pools. `LeanExecutor2` swaps through PoolManager
  against the plan's minimums, which the composed quote sets exactly;
  PoolManager's write of the protocol's share costs about 5,000 more gas than
  the v4 model, well inside the arm's limit (1.25 × the ceiling).
- R43's deployed `LeanExecutor3` (0xf7E3…17Da) refuses them at execution
  (`LeanPools3.load` returned unsupported while slot0's protocol fee was set).
  R51's revision composes the fee there, per direction, and the sized lane
  arms them in shadow on it (§5d).

The one-time backfill is an agent step, as on 2026-10-28:

1. List the v4 pool IDs (the 32-byte `pools` entries) in the census's race
   files, `/opt/apex/var/census/race-*.json.gz`.
2. For each ID, read PoolManager's `Initialize` log through an explorer API:
   Basescan `getLogs`, address `0x498581fF718922c3f8e6A244956aF099B2652b2b`,
   topic0 `0xdd466e674ea557f56295e2d0218a125ea4b4f0f6f3307b95f85e6110838d6438`,
   topic1 the ID. Save the answers to one file.
   Or, for many IDs at once, resolve them through PositionManager's
   `poolKeys` (`--resolve IDS --rpc URL`, below). Each key is kept only when
   it hashes to its ID: `poolKeys` is keyed by the ID's first 25 bytes. Done
   this way on 2026-10-29: the census's 313 most valuable v4 pools of 10-21 to
   10-27, every one resolved. The 225 left out each carried under $0.19 a week.
3. Fold them in, and start the daily cursor at the block the backfill read to:

```
$ cd scripts/data
$ python3 v4_inventory.py --out ../../data/base/uniswap_v4/pools.jsonl --logs /path/to/initialize-logs.json
$ python3 v4_inventory.py --out ../../data/base/uniswap_v4/pools.jsonl --resolve /path/to/pool-ids.txt --rpc https://mainnet.base.org
$ echo <head block> > /opt/apex/var/census/v4-inventory.cursor
```

- The fold is idempotent by pool ID. It refuses a log that is not from
  PoolManager, not an `Initialize`, removed, or whose ID is not its key's hash,
  and it prints the counts.
- After that, `apex-targets.service` scans each day's new pools before the
  census: `--follow --rpc public`, 50 blocks a query over the census's public
  endpoints, never BlockPI's key. A failed scan does not stop the census.
- After the census it runs `scripts/data/target_pools.py`. That adds each
  targeted v2/v3 pool no inventory holds, read from the pool and proven by
  its own factory's `getPool`, with its hub-side depth.
  - On 2026-10-29 the first R37 targets named ten such pools, among them the
    four AXIS/USDC Uniswap v3 pools under the top v4 routes.
  - Two are 1%-fee pools: the universe's 3,000 ppm cap keeps them out.

### f. The pre-deploy shadow (the host)

Until the owner deploys `LeanExecutor2`, the evaluator simulates every fire
against its code, put at a placeholder address by a state override. The
override also sets the trader as an executor, a recipient, and the
executor's two Morpho approvals.

`ops/host/deploy.sh` packages the code as `dist/LeanExecutor2.runtime.hex`
(`forge inspect LeanExecutor2 deployedBytecode`). It refuses unless the code's
keccak equals the revision's `armed.executor2.code_hash`. It also packages the
v4 inventory with the others. On the host, after README §7's unpack:

```
# install -o apex -g apex -m 0644 /root/dist/LeanExecutor2.runtime.hex /opt/apex/var/armed/LeanExecutor2.runtime.hex
```

- `ops/v4-hooks.base.json` ships in the revision. Restart (README §7).
- The boot logs v4 pools loaded. The boot also checks two things:
  - the code file's hash is `code_hash`. On a mismatch, "LeanExecutor2 is not
    the configured code: nothing is armed";
  - every non-WETH/USDC token moves exactly. A token that fails is logged,
    with its pools never armed.
- A live boot refuses `runtime_code`.

### g. Gate A″: three days of v4 and USDC in shadow

Run at least three days. The gate passes when all of these hold:

- quote and simulation agree, to the wei, on ≥ 95% of v4 and USDC fires
  (`ops/host/remote.sh armed`); a USDC fire's gross is USDC units;
- every armed v4 pool's words matched the book (no "never armed" warnings);
- the first AXIS fires' simulated `gasUsed` sits within the arm's expected and
  limit (R37 Task 14 deferred this check to the first real fires);
- the fires that would have won, and their net per day, are counted against
  the actual winners.

**Passed, 2026-10-29, by the operator's decision, on about four hours of
armed-shadow, not three days.** Revision 5e28d54; arms from 04:33 UTC,
verdicts through 08:30 UTC.

- **Fires:** 3,261, all starting in USDC; 3,176 run through the AXIS v4 pool,
  simulated against LeanExecutor2's code before its deploy.
- **Quote and simulation agree to the unit on 97.9%** of v4 fires
  (2,789 / 2,848 at the last full count).
- **Gas:** v4 fires used 0.84× the arm's expected gas at the median, and none
  exceeded its limit. Our venues' USDC fires used 1.07×.
- **Health:** every armed v4 pool's words matched the book: 82 of 82 slots
  armable, no unarmable pool.
- **Would have completed**, at 900‰ of the expected surplus as the bid:
  - in the trigger's own flashblock: 526 won the race, 517 executed, 419 at a
    profit, net $107.73;
  - one flashblock later: 27 won, 24 executed, 18 at a profit, net $4.03.
  - A won fire whose simulation fails would be included and revert: 9 at
    900‰ (a hop short of its minimum).

The operator's decisions 2–4 followed the same day (§3h). Then §3a–c.

### h. The operator's decisions 2–4, 2026-10-29

1. **Decision 2, sender funding: "whatever necessary".** The float stays at
   0.002 ETH a sender, because that is what the shadow shows is necessary:
   - from 04:33 to 08:36 UTC, every arm that would have won at its own bid
     had a worst case of at most 0.00026 ETH;
   - so 0.002 ETH admits all of them, with about 8x to spare;
   - the arms that need more (bids up to 10 gwei on gas limits up to 3.1M,
     worst cases up to 0.0256 ETH) never won;
   - the 186 wins spent 0.00055 ETH in gas and tips between them.

   Refill with `FundArmedSenders.s.sol` when the report's `days_left` runs
   low. Raise the float only if a measured winner needs it: the script's
   `MOST` (0.01 ETH) and the 0.01 ETH loss budget would both have to rise.

2. **Decision 3, the live gate's threshold: none.** Gate A″ was the last
   gate. The owner's deploy (§3a–c) and the pilot under R36's caps come next.

3. **Decision 4, the daily loss budget: "losses are counted as losses".**
   - A win gives back none of the budget a loss spent. The day's loss is each
     losing landing's loss plus each abandoned worst case. `LiveState::admits`
     counts it with everything pending, and reaching the budget halts the
     lane until the next UTC day.
   - A USDC landing's net values the USDC paid, in wei, at the rate its arm
     was costed at (`Arm::start_per_eth`). A USDC win is therefore no loss.
     A landing with no rate on record counts all its gas as lost.
   - The report shows both: `loss_today_wei` (what the budget counts) and
     `net_today_wei`.

What the pilot's own bids would have made: the engine bids
`best_bid` against the route's measured winners (median 0.005 gwei a gas),
not the evaluator's 900‰ of the expected surplus. Over the same four hours,
at its own bid:
- 186 fires would have landed first (178 through v4), all profitable, net
  $82.83;
- 131 of those won by position, the rival landing in a later flashblock, and
  55 by bid;
- that is against 570 wins and $117.29 at 900‰, whose wins include 107 at a
  loss.

**Correction, 2026-10-29 (the first live hour):** most of those wins by
position were not wins.
- A trigger that is its flashblock's last transaction cannot be followed in
  that flashblock. The contest moves to the next one and is decided there by
  priority fee.
  - Live arm 3114's trigger closed flashblock 1. Our 0.005 gwei expired, and
    the rival's 0.053 gwei landed in flashblock 2.
  - The evaluator had called it a win by position.
- Re-judged from 04:33 to 18:56 UTC:
  - 245 own-bid wins ($84.28) become 113 ($6.31);
  - 135 of the 245 ($78.00) were that case.
- The evaluator also read our own live landings as a rival's.
- armed-eval judges both correctly from R37's fix on, and judges each arm's
  own bid (`own`). Figures above this note predate the fix.
- The bid model's measured contest is the subject of the R38 draft,
  `docs/superpowers/specs/2026-10-29-armed-bid-from-own-fires-design.md`.

## 4. R38: the bid against our own fires

The design is `docs/superpowers/specs/2026-10-29-armed-bid-from-own-fires-design.md`
(approved 2026-10-29).

- **The census measures it.** Each day `apex-targets` also writes a `contest`
  section into `targets.json`.
  - Its rows are, for each fire armed-eval judged, the share of the arm's
    surplus a bid had to exceed to win (`arb_census/contest.py`).
  - The fit is three complete UTC days from 2026-10-29 on, and the next day
    is held out.
  - `fit_ok` holds only when calibration and the paired net against
    `best_bid` pass on the held-out day, and `reasons` says why not.
  - It never changes the targets' own `ok`.
- **Every arm carries both bids.**
  - `bid_model` names the rule that sent it;
  - `alt_bid_wei_per_gas` and `alt_p_win` are the other rule's;
  - `model_version` names the sample.
- **armed-eval judges three bids on every fire:** `own`, `alt`, and `base`
  (1 wei). The report's summary has them by day.
- **The switch is `armed.bid_model: best_share`** in `ops/canary.base.yaml`,
  then a deploy and a restart. It is the operator's call, after the gates
  and a full day of `alt`.
  - Without a fit sample (absent, unfit, or under 300 effective rows), the
    arms send `best_bid` and record `best_bid (fallback: <reason>)`.
  - The boot logs the sample: `the arms bid with the census's contest
    sample`, or `no contest sample`.
- **History.** The fit reads `var/apex`: verdicts, arms and flashblock
  ledgers.
  - README §7's archive of `var/apex` moves them.
  - Until four days have passed again, the sample is unfit and the arms send
    `best_bid`.


## 5. R40.1: the sized lane (`LeanExecutor3`)

The plan is `docs/superpowers/plans/2026-11-02-r40-1-any-size-armed-lane.md`.
`LeanExecutor3` sizes each trade itself at execution, and prices its floor at
the transaction's own gas price. Its engine runs beside R39's on the same
feed. One lane sends at a time; the other only records (R43, §6d: both,
when this one sends its spike tiers alone).

### a. Shadow, before the deploy (the host)

Every shipped config carries `armed.sized` in `mode: shadow`, at a
placeholder address with `runtime_code`. `ops/host/deploy.sh` packages
`dist/LeanExecutor3.runtime.hex`, and refuses unless its keccak is the
revision's `armed.sized.executor3.code_hash`. On the host, after README §7's
unpack:

```
# install -o apex -g apex -m 0644 /root/dist/LeanExecutor3.runtime.hex /opt/apex/var/armed/LeanExecutor3.runtime.hex
```

- The boot logs "the sized lane arms beside R39's". On a hash mismatch it
  logs "LeanExecutor3 is not the configured code: the sized lane arms
  nothing", and R39 runs on alone.
- Its arms go to `var/apex/armed-sized-*.jsonl`, never to the worker.
- `apex armed-eval` judges them into `var/apex/armed-sized-verdicts-*.jsonl`,
  past its own cursor, `armed-eval-sized.cursor`. Each verdict's `sized`
  field says what the executor would have done at the fire: `traded`,
  `capped`, `truncated` or `early_exit`, with what the cap and the step
  limit left.

### b. Gate C: one post-Denim UTC day

Pass means no correctness failure: book and chain storage agree; every
simulated fire's `sim.agrees`; the reservations and budget hold; overlapping
arms behave. Early exits, capped and truncated value, and the comparison
with R39 are reported, not gated.

`ops/host/remote.sh armed-sized` prints both lanes' `own` by day (the arms'
own bids, pessimistic and optimistic: `r39_own` and `sized_own`), and the
sized lane's `sized_days`; `apex armed-eval --summary` has it all, R39's at
the top level and the sized lane's under `sized`. For each day, `sized_days`
give the fires by outcome, `beyond_cap_usd` and `beyond_steps_usd` (what the
cap and `maxSteps` left), `ladder_end` (fires the book's ladder ended before
the walk: the mirror short of the chain), and `simulated` against
`sim_agreed`, which must be equal.

### c. Deploy, authorize, flip (the owner, then the host)

1. Read the owner's nonce once (`cast nonce <owner> --rpc-url
   https://mainnet.base.org`). Forge clean, `forge build
   script/DeployLeanExecutor3.s.sol`, a dry run with that number typed in
   (`--sig "run(address,address,uint64)" <owner> <trader> <N>`), then the
   owner broadcasts the same command. The dry run prints the address the
   deploy lands at; a re-run after the broadcast refuses and sends nothing
   (§3a, "One copy"). The printed code hash becomes
   `armed.sized.executor3.code_hash`, the address its `address`, and
   `runtime_code` goes. §6h step 1 has the full command.
2. Authorize the senders in one transaction:
   `forge script script/AuthorizeArmedSenders.s.sol --sig "runBatch()"`, with
   `ops/armed-senders.json`'s `executor` set to the new address.
3. Flip: `armed.sized.mode: live` and `armed.mode: shadow`, then restart.
   The worker now sends to `LeanExecutor3`, with `armed.sized.max_senders`
   keys.

Rollback: the same two fields back, and a restart. `LeanExecutor2` stays
deployed and authorized.

### d. R51: the revision that composes v4 protocol fees (shadow first)

R43's deployed `LeanExecutor3` (0xf7E38331f605a5cBE5062948804e243Ab2dF17Da)
refuses a v4 pool with a protocol fee on. R51 changes one thing in
`LeanPools3.load`: it composes the fee as v4-core's `calculateSwapFee` does,
from the trade's own direction's 12 bits, so the sizer walks the pool at the
fee its swaps step on. The plan format, the storage layout and every other
path are unchanged.

- Proof: `test/lean/LeanPools3.t.sol` holds the composition to the cases the
  book's `live_v4.rs` uses; `LeanExecutor3Run.t.sol` trades a v4 route with a
  protocol fee against a PoolManager double that steps on the composed fee;
  `test/fork/LeanExecutor3ProtocolFeeFork.t.sol` trades target route #2
  (NOCK/USDC, v4 and Aerodrome v2) at Base block 59,821,700, both ways, and the
  pools pay the sizer's quote to the unit. At the LP fee alone the sizer
  overstates what PoolManager pays by 0.1%.
- The runtime's mirror walks these pools at the book's composed fee, and a
  sized plan through one carries PoolManager's write of the protocol's share
  in its swap gas (`PROTOCOL_FEE_WRITE`, 22,100: the slot written from zero,
  the dearer case).
- Both shipped files name the placeholder address with the revision's
  `forge inspect` code (`runtime_code`, hash 0x415f…082d; R60's revision, §5e,
  replaced it), as in §5a; the deploy
  installs `dist/LeanExecutor3.runtime.hex` over the host's copy before the
  restart. A mismatch leaves the sized lane out with a warning; R39 is
  untouched.
- Live refuses `runtime_code`. Going live is §5c with this revision: the owner
  deploys it from a clean build, authorizes the eight spike senders on it in
  one transaction (`AuthorizeArmedSenders --sig "runBatchFrom(string)"
  ops/armed-senders-spike.json`, its `executor` set to the new address), the
  config takes its address and printed hash with `runtime_code` gone, and then
  §6f's flip. R43's `LeanExecutor3` stays deployed; nothing sends to it.

### e. R60: the revision that trades native-ETH v4 pools (shadow first)

On the targets of 2026-11-28, two routes of $1,176 a week ran through Uniswap
v4 pools of native ETH: #17 (ETH/USDC, 0xfead…, against Slipstream's
0x4e39) and #36 (ETH/cbBTC, 0x2fbe…, against Uniswap v3's 0x7aea). The loader
refused them, and no executor could trade them. R60 adds hop kind 5 to
`LeanExecutor3`: a v4 pool whose currency0 is native ETH, which the plan names
WETH. Selling ETH there, the executor unwraps the WETH it pays and settles it
by value; buying it, it takes the ETH and wraps it. Its `receive` takes ETH
only from WETH and PoolManager, and a trade leaves none behind. The plan's
bytes, the lenders, kinds 0 to 4 and the storage layout are unchanged; a kind
5 hop, like kind 3, runs only under PoolManager's loan.

- Proof: `LeanExecutor3Run.t.sol` trades a native route both ways, against a
  token above WETH and one below it, on a WETH9 double that pays through
  `transfer`'s 2,300 gas, and refuses a native hop with no WETH side and ETH
  from anyone else. `test/fork/LeanExecutor3NativeFork.t.sol` trades route
  #36 at Base block 63,570,000 both ways: the executor's size is the sizer's,
  the pools pay its quote to the wei, and the recipient's WETH rises by the
  gross (331,779 and 339,885 gas).
- A native leg's calls cost about an ERC-20 leg's: 10,466 against a sync,
  transfer and settle selling ETH; 30,116 against WETH's 29,289 take buying
  it. A sized plan carries `NATIVE_WRAP`, 5,000, per native leg.
- Both shipped files name the placeholder address with this revision's
  `forge inspect` code (`runtime_code`), as for R51 (§5d), and the deploy
  installs `dist/LeanExecutor3.runtime.hex` before the restart. Going live is
  §5c with this revision: R51's code was never deployed, so the owner's one
  deploy carries both.

### f. P0-1: `LeanExecutor4` (shadow first)

`LeanExecutor4` sizes as `LeanExecutor3` does, to the wei (`LeanSizer4`), and
borrows from no lender: hop 0's pool pays its output first, the route runs in
its callback, and hop 0 is paid from what the route returns. It reads an
Aerodrome v2 pool's fee and a hooked Slipstream pool's first-swap fee from the
plan, and the hook's block cache when the pool has already swapped
(`hookSaving` then comes off its floor). Its plan is version 6, `87 + 49n`
bytes (`crates/apex-exec/src/lean4.rs`). On the Base fork
(`test/fork/LeanExecutor4Fork.t.sol`) an in-range Uniswap/PancakeSwap trade is
259k or 312k gas by its order, and the hooked pair 379k when the hooked pool
has swapped in the block, 502k when ours is its first swap.

The runtime prices a plan 4 arm with its own model (`SIZED4`, `LEAN4`,
`crates/apex-runtime/src/live/gas.rs`): no lender's gas, each pool's swap as
its block's first, and 21,000 for each boundary past the first. A plan 3 arm
keeps `SIZED` and `LEAN`, which priced the same in-range trades 40 to 70% over.
P0-7: an arm whose trigger is a hooked pool is priced `HOOK_SAVING4` (137,693)
less, since it fires behind the trigger's swap in the block and the executor
takes that saving off its floor; its bid per gas rises by as much. Its plan's
`swapGas` and its gas limit stay at the block's first swap's
(`sized.plan4.cached` on the line says which arms expect it).

- **Configure it** with `armed.sized.executor4` (`address`, `code_hash`, and
  `runtime_code` before the deploy). Set, every arm of the lane is plan 4's,
  sent to `executor4`, and the boot checks that code instead of
  `executor3`'s; `executor3` stays required and is not sent to. Unset, nothing
  changes. Its address may be neither `executor3`'s nor `armed.executor2`'s,
  and live refuses its `runtime_code`.
- **Shadow first**, as §5a: the placeholder address and `runtime_code`.
  Both shipped configs named it from 2026-12-06 to the owner's deploy of
  2026-12-07 (below). Since then they name the deployed address with no
  `runtime_code`: the boot checks the chain's code, and `ops/host/deploy.sh`
  packages no runtime code for it. §5k has the operator's steps. While a
  revision carries `runtime_code`, `ops/host/deploy.sh` packages
  `dist/LeanExecutor4.runtime.hex` and refuses unless its keccak is the
  revision's `armed.sized.executor4.code_hash`:

```
# install -o apex -g apex -m 0644 /root/dist/LeanExecutor4.runtime.hex /opt/apex/var/armed/LeanExecutor4.runtime.hex
```

  The boot logs "the sized lane arms beside R39's" with `plan=4`; on a hash
  mismatch, "the sized lane's executor is not the configured code: the sized
  lane arms nothing". `apex armed-eval` simulates each fire against that code
  and reads its `Traded` (no lender's fee: the gross is `out − amountIn`).
- **Deploy and authorize** (the owner). Read the owner's nonce once and type
  the number it prints for `<N>`. Then a clean build of the script alone, the
  dry run, and the same command broadcast:

  ```
  $ cast nonce 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 --rpc-url https://mainnet.base.org
  $ forge clean && forge build script/DeployLeanExecutor4.s.sol
  $ forge script script/DeployLeanExecutor4.s.sol --sig "run(address,address,uint64)" 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 0xCB436Ba3acb945b3fc8EE6345857262584356595 <N> --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3
  $ (the same, with --broadcast --interactive)
  ```

  - The dry run prints "LeanExecutor4 deploys to `<address>` at the owner's
    nonce `<N>`", then the code hash. The hash must be `0x8b25…3be6`, the
    shipped `code_hash`: the script's clean build (28 files) and `forge
    inspect`'s full build give the same code (checked 2026-12-07). Set the
    senders file's `executor` to the address before the broadcast.
  - Once the broadcast is mined, the same command refuses and sends nothing.
    So does the broadcast itself if the owner sends anything after the dry
    run (§5k step 3a's funding, say). §3a's "One copy" says what to do on a
    refusal.
  - The printed hash and address go into `executor4`, and `runtime_code` goes.
    Authorize the lane's senders in one transaction, `AuthorizeArmedSenders
    --sig "runBatchFrom(string)"` with the senders file's `executor` set to the
    new address (`LeanExecutor4` has `setExecutors`).
  - **Deployed 2026-12-07 02:24:50 UTC** (the owner):
    `0x874CfdbE5487051AA37c260b3b5540BA7928f8b2`, tx
    `0x39f22a0f7f50432798be2ed14afe51fbe2f4e9e5fc4f646912409fab0921d71c`,
    block 67,099,575, nonce 116, 5,162,187 gas, 0.0000311 ETH. On chain its
    runtime is 23,293 bytes and hashes to `0x8b25…3be6`, the shipped
    `code_hash`. `owner` and `profitRecipient` are the owner, the trader
    `0xCB43…6595` is an executor, and the circuit is closed. Both shipped
    configs name it, with `runtime_code` gone. Not done: the senders'
    `setExecutors` (none of the lane's senders is funded), so its only
    executor is the trader, which the evaluator simulates from.
- **Switch with the lane stopped and its arms expired**: a pending arm is its
  executor's, and the worker sends only to its configured executor. Stop
  `apex-canary`, wait `armed.sized.window_s` past the last arm, change the
  config, start it.
- **Rollback**: remove `executor4`, restart. `LeanExecutor3` stays deployed
  and authorized.
- **Aerodrome's fee is held, not read** (P0-1c, since 2026-12-06). Plan 4
  carries an Aerodrome v2 pool's fee as the book read it, and the pool
  charges the factory's at execution: a fee raised past the plan's fails its
  k check, and the transaction lands, reverts and pays its gas at its bid.
  Each plan 4 arm through such a pool therefore carries two predicates on
  the factory's words (`armed::predicate::aerodrome_fee`), read with the fee
  each head (`customFee(pool)` beside `getFee`):
  - on the volatile fee (the pool's `customFee` 0): the word stays 0, and
    `volatileFee` (slot 2) at most the plan's fee;
  - on a fee of its own: the word stays between 1 and the plan's fee;
  - on no fee (420): the word stays 420.
  A lower fee still holds; any other change keeps the arm out of the block
  until it is made again, which the next head's read does (the fee words are
  in the renew fingerprint, so a changed one is a new arm, never a renewal of
  the old guard). The words were checked against the factory's getters on
  chain: `customFee(pool)` is the mapping at slot 8, `keccak256(pool . 8)`.
  The arm records the words as start words, so `apex armed-eval` judges the
  guard as holding through the window; it does not see a fee change in the
  window, which the book's head read catches. A pool whose `customFee` does
  not read is not loaded. Plan 3 reads the fee at execution and carries no
  such predicate. Not covered: the factory's pause (`isPaused`, the low byte
  of slot 0), which reverts every Aerodrome swap, under either plan. Base
  has not yet been shown to take the guard's shape (whole words, a third
  address): the probe's case 9 (§1d) sends it. Run it before `executor4`
  goes live.
- A profit that nets in PoolManager (a route that starts on a v4 pool) is
  taken straight to the recipient: its `Transfer` is from PoolManager, which
  the receipt reader counts as paid. In our own transaction only our
  executor's `take` can make it.
- Three hops: §9 (P1-2). Not yet: four (the executor trades them; the
  census targets none). A hooked pool that is not the trigger is priced as
  its block's first swap: it may be. An arm that lands a block after its trigger
  finds its hooked trigger uncached and pays up to 137,693 gas more than it
  bid for; the executor's floor still charges the gas it used. The model's
  check against our own receipts is P0-5's (§5g).

### g. P0-5: the sized lane held to its realised numbers

The audit of 2026-12-01 found the evaluator overstating live results 7 to 13
times, twice. The sized lane's senders, and the `NoTrade` and revert rates its
expected net is charged with, are now held to what the chain did. After each
sized run `apex armed-eval` writes the lane's calibration,
`var/apex/armed-sized-calibration.json` (`armed.sized.calibration.file`);
`apex canary` reads it at boot, and its sized worker every minute
(`crates/apex-runtime/src/armed/calibration.rs`).

- **What it counts**, by tier group and the UTC day of the arm. The ordinary
  tiers, 1 and 2, share the lane's first senders and are one group
  (`ordinary`); each spike tier is its own (`tiers[k]`, which is
  `armed.sized.tiers[k]`).
  - *Judged*: every fire as the evaluator judged the arm's own bid. A win
    lands in the next flashblock with the mirror trading there; a `NoTrade`
    or a revert lands in the trigger's own.
  - *Live*: every fire of an arm the worker sent, and every landing of one. A
    win is a landing that traded (`Traded`, `Capped`, `Truncated`). A send is
    matched to its arm by id, pools, time and block range: arm ids restart
    at each boot.
  - Each fire's `p_win`, floored at `P_WIN_FLOOR`: what the model predicted.
- **The gate** reads the live counts over `days` UTC days (default 14). It
  puts one-sided 90% Clopper–Pearson bounds on the realised win rate and
  holds them against half the mean predicted:

  | gate | when | senders |
  |---|---|---|
  | `no_evidence` | no live fire yet | 1 |
  | `hold` | the bounds straddle half the predicted | 1 |
  | `grow` | the lower bound is at least half | as configured |
  | `stop` | the upper bound is under half | none |

  A file older than `max_age_s` (default 3600, which means the evaluator has
  stopped) allows one sender at most. No file, one that does not read, or one
  whose live evidence is another ledger's allows one. A sender past what its
  group allows skips the arm (reason `calibration` in the live ledger). The
  journal says when a group's allowance changes:
  `the calibration holds this tier group to these senders`,
  `… allows this tier group every sender it is given`, and, as a warning,
  `… stops this tier group`.
- **How long it takes.** At a realised rate equal to the predicted, a group
  grows after about four live wins: 35 fires at a predicted 0.1, 70 at 0.05,
  175 at 0.02. With no win at all, it stops after 45 fires at 0.1, 91 at 0.05
  and 230 at 0.02. Winning a quarter as often as predicted, it stops after
  about 132 fires at 0.1. Until then a group sends from one sender. The gate
  measures; it does not make the lane profitable.
- **The boot** refuses a live sized lane that gives a group more than one
  sender before its evidence has earned them. A group has earned them when
  its gate reads `grow`, or did in the evidence still in the window. The
  refusal names the group:
  ``armed.sized.tiers[0] is given 3 senders, and its realised evidence allows it one: it has no live fire yet. Send from one until `apex armed-eval --calibration` shows it grown (P0-5)``.
  A stopped group does not refuse the boot. The rest of the process keeps
  running: R39's lane, the other groups, and the arms the evaluator goes on
  judging. The worker holds the stopped group to no sender from its first
  send. The boot logs each group's evidence:
  `the sized lane's calibration at boot`.
- **A funded pilot's bootstrap** (`armed.sized.calibration.bootstrap_fires`,
  default 0, at most 1000). A group whose gate reads `no_evidence` or `hold`
  on fewer live fires than this sends from every sender it is configured,
  and the boot does not refuse it. Both the boot's check and the worker's
  read it. `stop` still stops a group inside the bootstrap, and a stale
  file still holds it to one sender. A missing or other-ledger file at the
  worker also still means one. Past the bootstrap, the gate above decides.
  Why: one sender a group, at spike tiers' few fires, leaves most of a funded
  tranche idle for weeks. Set it with `reserve: worst_case`, so the day's
  budget holds every pending arm's whole gas limit. 30 is the rates' own
  `MIN_RATE_FIRES`.
- **The rates the engine charges** are, for each group:
  - with 30 live fires behind them, its live `NoTrade` and revert rates per
    fire;
  - else, with 30 judged fires, the judged rates;
  - else `p_no_trade_ppm` and `p_revert_ppm`.

  The engine reads them at boot
  (`the sized lane charges the rates its calibration measured`), so the daily
  restart picks up new ones. They are per fire, not per landing, because the
  engine charges them on the chance of a fire. A lost contest seldom lands: the
  rival's backrun moves the price back and the predicates fail. A rate over
  landings would overcharge every fire.
- **Reading it**: `ops/host/remote.sh calibration`, or on the host
  `/opt/apex/bin/apex armed-eval --calibration` (`--file PATH` for another
  file).
  - `groups[]`: each group's `live` and `judged` evidence (`fires`, `wins`,
    `realised`, `lower`, `upper`, `predicted`), its `gate` and
    `allowed_senders` (null means as configured), the rates with
    `rates_from` (`live`, `judged` or `prior`), and what its landings netted.
  - `sender_days[]`: each sender's UTC day of landings, what they netted after
    gas, and the worst cases counted spent at nonces of unknown outcome. This
    is the realised P&L, sender by sender.
  - `gas_fit[]`: by plan, venues and outcome, the gas used over the gas the
    model priced (median, p10 and p90 of the newest 256). The pairs come from
    simulations that did what the mirror did, and from receipts. A median far
    from 1 is the model's error on that route: correct
    `crates/apex-runtime/src/live/gas.rs` by hand, since nothing adjusts it.
- **Going live** (§5c's flip; next, plan step 13 in §6h): live needs
  `armed.sized.calibration`. Each group sends from one sender until its gate
  reads `grow`. In the shipped canary's lane that means `max_senders: 1` and
  `tiers[0].senders: 1`. Once `apex armed-eval --calibration` shows the group
  `grow`, raise its senders and restart.
- **The ledger.** The evaluator reads the live sends from the shadow
  configuration's `calibration.live_ledger`. The shipped value,
  `var/armed/armed-live-sized.jsonl`, is the file the canary's sized worker
  writes while both lanes send. With the sized lane live alone (plan step
  13, §6h), its worker writes `armed.live.ledger`
  (`var/armed/armed-live.jsonl`) instead. In that same change, set the shadow
  configuration's `live_ledger: var/armed/armed-live.jsonl`. If you don't,
  the boot and the worker take the file as no evidence and log
  `the calibration's evidence is another ledger's sends`. Every group then
  sends from one sender and never grows. The records do not say which lane
  sent them, so the evaluator cannot pick the ledger for itself. Pointing it
  at `armed-live.jsonl` while R39 sends there could count R39's sends as the
  sized lane's.
- **Keep the evaluator running.** It rewrites the file every run, with or
  without new arms. A stopped timer makes the file stale within the hour,
  and every group then sends from one sender at most. The live ledger
  compacts; the evaluator also reads its newest archive while that is under
  a day old. An evaluator more than a day behind loses the sends a compaction
  dropped, and their arms count as never sent.
- **Reset** after changing the tiers. Evidence is kept by the group's index,
  not by the tier's terms:

```
# systemctl stop apex-armed-eval.timer; while systemctl is-active -q apex-armed-eval.service; do sleep 5; done
# rm /opt/apex/var/apex/armed-sized-calibration.json
# systemctl start apex-armed-eval.timer
```

  Every group then starts again from one sender. The canary picks up the
  gate within a minute, and the rates at its next restart.
- **A stopped group** sends again from one sender once enough of its stop
  has aged out of the window. Deleting the file after a fix makes it send
  again at once.

### h. P0-6: a floor on the trigger pool's liquidity (measured first)

A sized arm's trigger predicate holds the trigger pool to its price alone
(`predicate::trigger`). Base's LPs mint and burn around swaps: 7 to 13% of
the applied swaps (README §9). The executor sizes at execution, so a fire on
a trigger pool thinner than the one the arm was priced on trades less. It
may also exit early (`NoTrade`) and pay its gas at the full bid. A floor
makes the arm wait until the trigger pool holds at least a share of the
liquidity the engine priced the threshold with. It also removes fires, so it
is measured in shadow before anything enforces it.

- **What each arm records.** Each sized arm's ledger line carries
  `trigger_liquidity`: the trigger pool's in-range liquidity word (`address`,
  `slot`), `threshold` (what the engine priced the threshold with) and
  `floor_bps` (the floor enforced, if any). A reserves trigger has none,
  because its predicates bound both reserves already. Neither do R39's
  fixed-size arms.
- **What the evaluator measures.** For each sized fire, `apex armed-eval`
  rebuilds the word at the fire the way it rebuilds the predicates' words.
  It then checks six floors: 50, 75, 90, 95, 98 and 100% of the threshold's
  liquidity (`TRIGGER_FLOORS_BPS`). For each floor the fire falls under, it
  finds where the arm would have fired instead: the first later transaction
  in the window after which every predicate and the floor held, past the
  rival if need be. It quotes that refire as the executor would size it
  there, and nets it at the arm's own bid as if it landed. The verdict
  carries all of this as `trigger_floor`.
- **The summary.** `apex armed-eval --summary` reports
  `sized.trigger_floor` by tier group (`ordinary`, `tiers[k]`), then by
  floor in bps:

  | field | meaning |
  |---|---|
  | `fires` | unshadowed fires with the word rebuilt |
  | `removed` | fires under the floor |
  | `removed_no_trades` | removed fires whose own bid landed and that would have exited early: the `NoTrade`s the floor prevents |
  | `removed_trades` | removed fires whose own bid landed and that would have traded: the wins it gives up |
  | `removed_net_usd_optimistic`, `_pessimistic` | what the removed fires netted where they landed. The floor gives this up; a negative value is what it saves |
  | `refires`, `refire_net_usd_bound` | removed fires that fire again later, and what those refires would net were every one to land. This is an upper bound: their landing is not judged |

  On the host, `ops/host/remote.sh armed-sized` prints it as
  `sized_trigger_floor`.
- **Choosing a floor.** A floor pays where both `removed_net_usd_*` are
  negative: it prevents more `NoTrade` cost than it gives up in trades. Add
  `refire_net_usd_bound` when it is negative, because those refires would
  cost that much too. When it is positive, the refires can win back at most
  that much. Wait for at least 30 removed fires that landed
  (`removed_no_trades` + `removed_trades`), so that one fire does not decide
  it. Then take the floor that saves the most, not the highest one that
  pays: a higher floor removes every fire a lower one does, and the trades
  in between can make it worse. The key holds the whole lane to one floor,
  so judge it on the groups that send, summed: the shipped lane is
  `tiers[0]` alone. The evaluator cannot see the fires that an enforced
  floor removes, so once a floor is enforced, only the floors above it are
  still measured.
- **Enforcing it.** Set `armed.sized.trigger_liquidity_floor_bps: <bps>`
  (1 to 10000) in `ops/canary.base.yaml`, the process that builds the arms.
  Set the same value in `ops/shadow.base.yaml` to keep the two configs
  alike. Then restart. Each new arm then carries the floor as a storage
  predicate on the trigger pool's liquidity word (low 128 bits, `>=`), and
  its line carries `floor_bps`. Neither shipped config sets the key: no floor
  is enforced until the sweep has chosen one.
- **A renewal keeps its floor.** The engine renews an arm whose tier, step,
  other-pool edges and bid are unchanged, and the renewal keeps the arm's
  predicates. A burn that leaves those four unchanged therefore holds an
  enforced arm back until the pool's liquidity recovers or the arm is
  rebuilt. The sweep measures this same behaviour, because the measured
  arms renew the same way. The engine's expected net does not model the
  floor. The `NoTrade` rates that P0-5 measures (§5g) take it in as the
  live fires come.

### i. P0-3: nothing under the validity pool's floor

The audit of 2026-12-01 (P0-3) found the floor applied only in the
evaluator: the live worker still sent bids the full pool evicts unseen,
and each held its sender for its window. Since 2026-12-06 one key,
`armed.validity_floor_wei_per_gas` (it was `eval_validity_floor_wei_per_gas`,
which is still read), holds all three places to it:

- **The evaluator** judges a bid under it as never landing, as R54 did.
- **Both engines** lift a bid under it to it. R39's band then narrows to
  where the floor's tip still pays at both edges. A sized point's threshold
  moves out to where it still pays at the band's adverse edge. Where nothing
  pays, nothing is armed. A lifted arm records `bid_model:
  "validity_floor"`. The spike tiers are anchored on the ordinary points at
  the rules' own bids, so a floor that moves or removes an ordinary point
  moves no spike arm. A cap under the floor arms nothing, and the boot says
  so for each such tier.
- **The live worker** skips as `floor` any arm whose priority, after its
  lane's cap, is still under the floor: an arm made before the floor rose,
  or a cap under it.

Both shipped configs set 0.2 gwei, the floor of 11-20..21. **R39 changes
with it.** Its measured winners bid 1-80 Mwei a gas, so most of its arms
now go unarmed, and the rest bid the floor on the gaps whose net pays it.
Before, those arms were sent, evicted unseen, and held their senders.
Expect R39's `arms` to fall, and the live ledger's `skipped` count with
reason `floor` to stay near zero: the engines lift first. A run of `floor`
skips means an arm made under a lower floor or a cap under it.

**Measuring the floor.** The floor moves with the pool's load, so read
it daily, from the sends that met "txpool is full", not once:

```
apex armed-eval --floor                      # both live ledgers
apex armed-eval --floor --ledger PATH ...    # others
```

For each ledger and UTC day it prints the sends answered, those refused
as full, the highest tip refused as full, the lowest tip accepted, and
the floor: one wei over the highest refused. A day with no full answer
has no floor; it only says the pool was not full at the tips sent.
Raise the key when the floor rises past it; a bid under the real floor
is evicted whatever the key says. Lower it only after a week of days
whose floors all sit under the new value. An answer whose send was
compacted out of the ledger is not counted.

**Not yet built.** Freeing a sender whose arm was evicted waits on the
probe's cases 7 and 8 (§1d), which have not been run.

### j. P1-4: one send rate for both lanes

The audit of 2026-12-01 (P1-4) asks for a send-rate limit before any
sender count past 16. On 2026-11-02..03 the sequencer answered 1,038 of
R39's 179,921 sends with `http 429 Too Many Requests`. In the second before
a 429 there were a median 13 sends, against 3 in an ordinary second (R40.1's
spec, "Facts"). Before P1-4 a 429 was a refusal, and its arm went unsent
for its whole window.

One key, `armed.live.send_rate_per_s`, holds both lanes together to at
most that many sends in any second: both send from one host to one
sequencer. 0, the default, is no limit, as before.
`armed.sized.send_rate_per_s`, R40.1's place for it, takes only 0, and its
refusal names this key. Set, the limit works like this:

- **A send over the rate waits; it is not dropped.** Its slot is held, a
  spike tier's ahead of the rest and otherwise in the order held. It goes
  on the next head or batch the rate has room for (heads come every
  200 ms), checked again as its arm then stands: its window, its calldata,
  the newest base fee.
- **Some held arms never go.** An arm whose window runs out while held, or
  that another arm replaces on its slot, is skipped as `rate`.
- **A 429 holds every send, both lanes, for a second**, and puts the refused
  send back in line. With the key unset a 429 is a refusal, as before.
- **The second slides.** No 1,000 ms ever holds more than the rate. A
  bucket refilling at the rate would let twice the rate through in one
  second.

The report's `armed.live` adds:

- `send_rate_per_s`;
- `held`, the sends the rate has held since boot;
- `held_now`;
- `rate_refused`, the 429s held and sent again.

`skipped.rate` counts the arms that never went.

**The senders' windows are spread.** Both engines once ended every arm of
a pass in one block, a window (50 blocks) later, and renewed them together
for as long as they ran: R39's 16 in the same second every 10 s. At 10 a
second, 6 of the 16 would have waited about a second of each window,
about 4% of the lane's armed time, more than the 0.6-1.0% of sends the
429s cost. So each sender's window now ends on its own phase: slot k of n
on the block 50k/n past a multiple of 50.

- **On its phase**, a sender renews at its window's end for a whole
  window, as before.
- **Off it** (a new arm on a sender that sat idle, a pass after a stall)
  the window is cut back to the phase, never lengthened, so no
  transaction outlasts the sequencer's 15 s validity window.
- **In any second**, at most 2 of R39's 16 renew, at most 7 of 64 sized
  senders, and at most 9 of both lanes together.

The shipped canary sets 10. The limit holds back only what bursts remain:
the first pass after a boot arms every sender at once, and so does the
first pass after a stall. Expect `held` to rise by a few at each boot and
`skipped.rate` to stay near zero. A steady climb in `held` means
something sends in bursts again. A short window is renewed early, so a
boot also adds about one renewal a sender.

### k. 2026-12-06: `LeanExecutor4` in shadow, the probe, four revokes (the operator)

The operator asked for these on 2026-12-06. The session that prepared them
had no route to the host (its AWS credentials were refused) and holds no
owner key, so every step below is the operator's. What it checked on Base
that day:
- **The shipped configs** name `LeanExecutor4` at the placeholder
  `0x…0e3e04` with `runtime_code` (§5f). The code is `forge inspect`'s,
  23,293 bytes, keccak
  `0x8b25897a700e2cef39a6ce5bd5346347c1755f095864886dc0ff320bb6563be6`.
  - It has no immutables, so the inspected code is the code a deploy runs.
  - Its storage layout is `LeanExecutor2`'s and `LeanExecutor3`'s: `owner`,
    `executors` at slot 1, `profitRecipient` at slot 2. The evaluator's
    pre-deploy override (`armed::run::simulate_request`) therefore makes
    the trader an executor of the simulated code, as it did for theirs.
- **Capital.** The eight spike senders (`armed24.keys` 16–23) held 0 ETH at
  nonce 0: §6h's step 4 was never done. R39's 16 held 0.0012–0.0019 ETH
  each, 0.0277 ETH in all, at nonces 29–76. The owner held 0.0018 ETH,
  0.0042 WETH and 6.82 USDC.
- **Two more unused executors.** The owner's nonces 113 and 114 (11-29,
  05:28 and 05:29 UTC), four and five minutes after the deploy of §6h step 1
  (block time 05:24 UTC), deployed two
  more copies of the same `LeanExecutor3`: `0xcadF8A78E87786a4720019B8D6381c56B0eF63D2`
  and `0x3182308084940C49Bc459f683E7c75300e33b958`. Each holds nothing, and
  on each the trader is an executor, as on §3a's two.

**2026-12-07: the owner deployed `LeanExecutor4`** (§5f:
`0x874CfdbE5487051AA37c260b3b5540BA7928f8b2`, nonce 116, block 67,099,575),
before the host had run its shadow. The revision that names it carries its
address with no `runtime_code`, so steps 1 and 2 shrink:
- `ops/host/deploy.sh` packages no `LeanExecutor4.runtime.hex`;
- step 2 has no `install` of it;
- the boot checks the chain's code, and "not the configured code" then
  means the chain's code is not `code_hash`.

Package that revision or a later one, not 18fc242 or ac7ebf6. The other
steps stand.

In this order:

1. **Package and ship** (the operator's machine, README §7), from a clean
   checkout of the revision:

   ```
   $ ops/host/ship.sh --dry-run <rev>   # deploy.sh, the S3 keys and the host's script; nothing is sent
   $ ops/host/ship.sh <rev>             # step 2 on the host; restarts apex-canary only; prints the rollback
   ```

   `deploy.sh` runs first. For a revision that still carries `runtime_code`,
   it packages `dist/LeanExecutor4.runtime.hex`, and refuses unless that
   file's keccak is the hash above. A working tree with other `.sol` files
   can compile to other code under via_ir (§3a): if it refuses there, run it
   from a clean clone.
2. **Install, with no archive** (the host). `ship.sh` does this step and
   never archives. It installs the binary, `REVISION`, `ops/`, `scripts/` and
   any `LeanExecutor4.runtime.hex` in the package, restarts the canary, and
   prints the grep below from the restart on. By hand, after README §2's
   transfer (the `LeanExecutor4.runtime.hex` line only for a revision that
   still carries `runtime_code`; leave it out from 2026-12-07's on):

   ```
   # tar -xzmf /root/dist/apex-*.tar.gz -C /opt && chown -R apex:apex /opt/apex && chown root:root /opt/apex/bin
   # sudo -u apex -H bash -c 'cd /opt/apex && ~/.cargo/bin/cargo build -j 4 --release --locked -p apex-runtime --bin apex'
   # install -o root -g root -m 0755 /opt/apex/target/release/apex /opt/apex/bin/apex
   # install -o root -g root -m 0644 /root/dist/REVISION /opt/apex/REVISION
   # install -o apex -g apex -m 0644 /root/dist/LeanExecutor4.runtime.hex /opt/apex/var/armed/LeanExecutor4.runtime.hex
   # systemctl restart apex-canary
   # journalctl -u apex-canary --no-pager --since -5min | grep -E "sized lane arms beside|not the configured code|armed-live sends|ERROR"
   ```

   - Expect "the sized lane arms beside R39's" with `plan=4` and
     `mode=Shadow`.
   - R39 stays live on `LeanExecutor2`. The sized lane records plan 4 arms
     and sends nothing.
   - "not the configured code" means the file is missing or is another
     build's; from 2026-12-07's revision on, that the chain's code at the
     address is not `code_hash`. The sized lane then arms nothing, and R39
     is untouched.
   - A wrong boot: `ship.sh --rollback <short>`, the line `ship.sh` printed,
     puts back the previous binary, `REVISION`, `ops/`, `scripts/` and
     runtime hex, and restarts the canary.
   - Do not archive `var/apex` here. An archive would:
     - leave the contest sample unfit for four days (§4);
     - put the census on block offsets for a day;
     - clear the reactive canary's stop file (README §7).
3. **The probe** (§1d), on a sender no ledger has seen.
   - R39 has sent from all 16 of `armed.keys`; sender 15 was at nonce 76.
     The probe refuses all of them.
   - Use `armed24.keys` 23, the last of `armed-spike.keys`, which no tranche
     uses.

   a. The operator first checks that `ops/armed-senders-le3.json`'s
      `senders[23]` is `0xa7F06256C5Dd09A61a4Ee55F364bc518347C9838`.
      Then the owner funds it. The probe's sends need 25,000 gas at about
      1 gwei, so 0.0002 ETH is ample:

   ```
   $ cast send 0xa7F06256C5Dd09A61a4Ee55F364bc518347C9838 --value 0.0002ether --rpc-url https://mainnet.base.org --interactive
   ```

   b. The host makes a copy of the canary's config for the probe alone, with
      R39's lane in shadow (the probe refuses a live one) and the 24-key
      file, then runs the probe:

   ```
   # sed -e 's/^  mode: live$/  mode: shadow/' -e 's#keys_file: var/armed/armed.keys #keys_file: var/armed/armed24.keys #' /opt/apex/ops/canary.base.yaml > /root/probe.yaml
   # grep -nE "^  mode:|keys_file:" /root/probe.yaml
   # bash -c 'set -a; . /etc/apex/shadow.env; set +a; cd /opt/apex && bin/apex validity-probe --config /root/probe.yaml --sender 23'
   ```

   - The `grep` shows `mode: shadow` and `armed24.keys`.
   - The running canary keeps its own file, and R39 keeps sending from its
     16.
   - The probe still refuses a sender R39's ledger knows.
   - The live boot compares nonces only for the senders its ledger names
     (`armed::live`'s `begin`). When the sized lane goes live, sender 23
     starts from where the probe left it.
   - A pass is nine lines, each `"pass": true`, and exit 0. Case 9 is
     P0-1c's guard: `executor4` stays out of live until it passes.
   - **2026-12-23: the first run failed 2, 5 and 9.** Each was accepted and
     expired unseen: the probe tipped R36's 0.001 gwei, under the full
     validity pool's 0.2 gwei floor (§5i), so 1, 3, 4 and 6 passed only
     because nothing could land. From the revision after, every case tips
     twice `armed.validity_floor_wei_per_gas` (0.4 gwei), and each bound
     keeps its 2 s-block wall time under Denim (`held` 250 blocks, 50 s).
     The run takes about four minutes and lands three 21,000-gas sends.
   - **Later that day, still 2, 5 and 9**, at 0.4 and at 1.5 gwei, and with
     every hash distinct (each case now sends its own data byte). Each had
     followed an expired send at the same nonce and tip. R39's ledger
     shows the same collapse: 968 landings from about 1.0M sends to 11-08,
     4 from about 1.45M from 11-13. `--fresh` isolates it: a plain
     self-transfer (case 10) moves the nonce past every earlier send, then
     validity transactions each the first at its nonce (11: always true; 12:
     case 9's guard). Run it like the probe, with `--fresh` before
     `--sender`. If 10 lands and 11 does not, Base is not including our
     validity transactions at all.
4. **Revoke the trader on the four unused copies** (the owner): §3a's two
   and the two above.
   - Dry runs on 2026-12-06: from the owner each returned `0x` at 29,278
     gas, and from the trader each reverted `NotOwner()`.

   ```
   $ T=0xCB436Ba3acb945b3fc8EE6345857262584356595
   $ for A in 0x29b92ef48A001a76b2E649Fe309356ABD8bf66f6 0x3F594BafD57aBc31F3db084713867bEb86d751Ed 0xcadF8A78E87786a4720019B8D6381c56B0eF63D2 0x3182308084940C49Bc459f683E7c75300e33b958; do cast send $A "setExecutor(address,bool)" $T false --rpc-url https://mainnet.base.org --interactive; done
   $ for A in 0x29b92ef48A001a76b2E649Fe309356ABD8bf66f6 0x3F594BafD57aBc31F3db084713867bEb86d751Ed 0xcadF8A78E87786a4720019B8D6381c56B0eF63D2 0x3182308084940C49Bc459f683E7c75300e33b958; do cast call $A "executors(address)(bool)" $T --rpc-url https://mainnet.base.org; done
   ```

   - The second loop prints `false` four times.
   - Keep the trader on `LeanExecutor2` (`0x443A…`) and on `LeanExecutor3`
     (`0x840E…`). The evaluator simulates every fire on them from the
     trader's address. Revoked there, every simulation would revert.
5. **A day later, read the shadow.** `ops/host/remote.sh armed-sized`: the
   sized lane's fires against `LeanExecutor4`'s code. `simulated` must equal
   `sim_agreed`. Then add the census's triangles (§9b step 2) and measure
   other start tokens by hand (§10b step 1), one change at a time: the
   canary also carries R39's live lane.
6. **Going live on `LeanExecutor4` is its own decision.** It needs:
   - the owner's deploy (§5f): done 2026-12-07;
   - `setExecutors` for the lane's senders;
   - a funded tranche (none on 2026-12-06);
   - the config's address and printed hash, with `runtime_code` gone: done
     2026-12-07;
   - then the lane's switch (§6h step 5).

### l. The pilot: the sized lane alone on `LeanExecutor4` (the roadmap of 2026-12-21)

The roadmap of 2026-12-21 (step 5), after the independent review of 12-22,
and the operator's go-ahead of 12-23. The shipped canary is the pilot:

- `armed.mode: shadow`. R39 stops sending; `LeanExecutor2`, its caps and
  its trader stay as they are. Under the 0.2 gwei floor (§5i) it armed
  almost nothing that paid.
- `armed.sized.mode: live`. The sized lane sends alone, to `LeanExecutor4`,
  from `armed.live.keys_file`, and writes `armed.live.ledger`.
- `armed.live.keys_file: var/armed/armed-pilot.keys`. The boot wants
  exactly one key a slot (`lane_keys`): the three funded spike keys,
  `armed24.keys` 16-18, which are the first three of `armed-spike.keys`.
- One spike tier, three senders, 125 gwei (§6h, R63), unchanged.
- `reserve: worst_case`. A pending arm holds its whole gas limit at its
  fee. Three arms at 2.6M gas and 125 gwei hold about 0.975 ETH, under the
  day's 1.0 ETH, so the budget bounds every loss the lane can owe at once.
- `calibration.bootstrap_fires: 30` (§5g). The tier group sends from all
  three until 30 live fires, unless its gate reads `stop`.
- `ops/shadow.base.yaml`'s `armed.sized.calibration.live_ledger` is
  `var/armed/armed-live.jsonl`, the ledger the lane writes alone.
  Otherwise the canary would take the evaluator's file as no evidence.

**This revision boots live.** Ship it only after the steps below. Until
then, run main at or after the merge of PR 6 (b77e5ac), which still ships
R39 live and the sized lane in shadow.

1. **The previous revision on the host, and §5k steps 1-4.** Ship main
   (§5k step 1). Run the probe on `armed24.keys` 23 with case 9 passing
   (step 3). Have the owner revoke the trader on the four unused copies
   (step 4).
2. **Authorize on `LeanExecutor4`** (the owner). The probe's sender needs
   no authorization: its sends are self-transfers. Copy
   `ops/armed-senders-le3.json` with `.executor` changed, and authorize
   all 24 in one transaction, as on `LeanExecutor3` (§6h step 3), so the
   ramp needs no second one:

   ```
   $ jq '.executor = "0x874CfdbE5487051AA37c260b3b5540BA7928f8b2"' ops/armed-senders-le3.json > ops/armed-senders-le4.json
   $ jq -r '.executor, (.senders | length), .allowed' ops/armed-senders-le4.json   # 0x874C…f8b2, 24, true
   $ forge script script/AuthorizeArmedSenders.s.sol --sig "runBatchFrom(string)" ops/armed-senders-le4.json --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3
   $ # the same with --broadcast --interactive; it prints each sender `true`
   ```
3. **Fund the three** (the owner). The owner wallet needs about 1 ETH.
   Recompute the amount first from the base fee of the day: each sender
   needs 2,597,500 × (2 × base fee + 125 gwei) + 0.000001 + 0.0002 ETH.
   That is 0.3249 ETH at 0.005 gwei, and 0.331 covers a base fee up to
   1.17 gwei. `ops/armed-senders-t1.json` names the three at 0.331 ETH:

   ```
   $ cast base-fee --rpc-url https://mainnet.base.org
   $ forge script script/FundArmedSenders.s.sol --sig "runFrom(string)" ops/armed-senders-t1.json --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3
   $ # the same with --broadcast --interactive
   ```
4. **The pilot's key file** (the host). It holds the three keys and nothing
   else, mode 0400, for the unit's user. No key is ever printed:

   ```
   # touch /opt/apex/var/armed/armed.disable
   # cd /opt/apex/var/armed && (umask 077; head -n 3 armed-spike.keys > armed-pilot.keys) && chown apex:apex armed-pilot.keys && chmod 0400 armed-pilot.keys
   # grep -c . armed-pilot.keys   # 3
   ```

   The kill file is touched first, so the boot that follows sends nothing
   until it is removed.
5. **Ship this revision** (§5k step 1, `ops/host/ship.sh`, dry run first).
   Then read the boot:

   ```
   # journalctl -u apex-canary --no-pager --since -5min | grep -E "sized lane arms beside|calibration at boot|armed-live sends|not the configured code|ERROR"
   ```

   - "the sized lane arms beside R39's" with `plan=4`, `mode=Live`,
     `senders=3` and `reserve=WorstCase`.
   - "the sized lane's calibration at boot" for `tiers[0]` with 3 senders.
   - "armed-live sends validity transactions through this endpoint" with
     `senders=3` and `LeanExecutor4`'s address.
   - "not the configured code", an `ERROR` or a refused boot:
     `ship.sh --rollback <short>`.
6. **Remove the kill file** and watch the first sends:

   ```
   # rm /opt/apex/var/armed/armed.disable
   # journalctl -u apex-canary -f | grep -E "armed live"
   ```

   - The evaluator's next run (`apex-armed-eval.timer`, every 5 minutes)
     writes the calibration of this ledger. Until it does, the worker sends
     from one sender.

**What decides grow or stop** is fire count, not days: the gate from 30
live fires (§5g). Until then, the day's budget and the tripwire bound the
loss. Each sender's loss is also bounded by what it holds.

**Rollback:** `armed.sized.mode: shadow` and a restart. R39 back:
`armed.mode: live` and `keys_file: var/armed/armed.keys` as well, and
`ops/shadow.base.yaml`'s `live_ledger` back to
`var/armed/armed-live-sized.jsonl` if both lanes then send. A soft stop is
the kill file; the owner can also revoke senders with
`setExecutors(..., false)` or trip the circuit.

## 6. R43: spike tiers on the sized lane

Over 2026-11-03..09, 41 trades of $100 or more held 56% of the value on the
routes this lane trades, and their winners paid a median 15 gwei. No arm
could bid that: a sender held 0.002 ETH, the cap was 20 gwei, and at 20 gwei
the sized lane's gas limit alone is twice the day's budget. A spike tier is
a standing arm for such a move, with its own threshold, bid, senders, size
cap and budget rule. Nothing below takes effect without the yaml.

### a. The keys (`armed.sized`)

```
reserve: no_trade                # what a pending spike arm holds of the budget
daily_loss_budget_wei: ...       # the spike tiers' own; armed's when unset
live_ledger: var/armed/armed-live-sized.jsonl   # only when both lanes send
tiers:
  - least_net_wei: ...           # the move must open this, before any tip
    bid_share_bps: 2500          # tipped: a floor under the model's bid
    max_priority_wei_per_gas: ...
    senders: 6
    max_size_wei: ...            # armed's when unset
    max_size_usdc: ...
```

- A tier's threshold is the smallest move whose net reaches `least_net_wei`.
  Its bid is the larger of the model's and `bid_share_bps` of the net a fire
  there is expected to open, over the trade's gas at the threshold, under the
  tier's own cap. The threshold then moves out until a fire still pays that
  bid with the other pool at the band's adverse edge.
- R57.1: the expected net is read at one, one and a half, two, four and
  eight times the threshold's move. Each point is weighted by the chance,
  from the trigger's move record, that a move which reached the threshold
  ends there. A pool with no record bids from the threshold's own net, as
  before R57.1. On 11-21 all four spike fires lost to same-block rivals
  bidding 102 to 231 gwei; the arms bid 9 to 67, a share of the least net.
- R58: a sized arm (every tier) bounds its other pool only on the side that
  closes the gap, the edge its threshold is priced at, beside the liquidity
  floor. On a reserves pool each reserve is held on that edge's side. A move
  the other way only widens the gap, and the executor sizes at execution.
  R39's fixed-size arms keep both edges.
  - Why: on 2026-11-21 (block 60,217,546) three spike arms on 0x7aea had
    their trigger 36 to 65 bps past its threshold and never fired. Each
    other pool sat 0.8 to 3.2 bps past the band's favourable edge. Rivals
    took $7.9k on those routes.
  - The week's $50+ trades with a spike arm in place, by what the arm did:
    | What the arm did | Rival value |
    |---|---|
    | Trigger reached, band missed | $10.4k |
    | Fired | $5.7k |
    | Trigger never reached | $1.45k |
    | Trade began on the other leg | $1.4k |
  - The rest of the band misses ($2.5k, arm 246) were 0.9 bps past the
    adverse edge with the trigger 25 bps past its threshold. That is still
    open.
- R57.3: a tier may name its own `max_steps`, up to LeanExecutor3's 16, and
  otherwise walks the lane's (8). The shipped tiers walk 16. On 11-21 three
  of the four spike fires stopped at eight steps: $1,970 traded, with $2,438
  beyond the steps and $259 beyond the size caps.
- Senders: the ordinary tiers arm on the first slots, each spike tier on its
  own after them, in the tiers' order. With `max_senders: 16` and tiers of 6
  and 2: slots 0-7, 8-13, 14-15. A tier's senders go to the routes the census
  values most, one arm for each trigger pool, direction and pool across from
  it (R48; R43 held one for each trigger pool and direction). An arm whose
  trigger is the shallower pool of its pair ranks at 0.11 of its route's
  value: it fires only when its own pool moves first, and the deeper pool
  moved first in 89% of the big trades measured. R49: where the census saw
  the route's trades begin outranks depth. targets.json carries each route's
  `trigger_usd` (its $1-or-more arbitrage by the pool its trigger was on,
  first pool first), and a leg ranks at the route's value times that share,
  with the depth rule counting for $100 of it. The targets job reads the
  trigger pools of days cached before R49 from their receipts, once.
- `reserve` is the spike tiers' alone (R43.1). `worst_case` holds the gas
  limit at the arm's fee, as before. `no_trade` holds 140,000 gas at it: what
  an inclusion that does not trade costs. The ordinary tiers always hold
  their worst case, and their pending arms stay inside `armed`'s own budget
  whatever the lane's is. A trade nets its floor after its own gas. A revert is not covered:
  it can cost up to the gas it used at the arm's fee, and the day's loss cap
  stops the lane only afterwards. A sender can never lose more than its
  balance.
- The ceilings are `armed`'s own: 1,000 gwei, 100 WETH, 100,000 USDC, 0.1 ETH
  a day, at most half the net tipped, at most three tiers. R57.2: the lane's
  own day's budget (`armed.sized.daily_loss_budget_wei`) may be up to 0.5
  ETH. At 300 and 500 gwei its eight pending spike arms hold up to about 0.3
  ETH. `armed`'s own budget, R39's, keeps the 0.1 ETH ceiling.

### b. Funding a tier's senders (the owner)

The protocol holds a sender to its gas limit at its fee, whatever it then
uses, and the worker to `armed.sender_reserve_wei` beside it:

```
balance >= arm's gas limit x (2 x base fee + max_priority_wei_per_gas) + l1_fee_bound_wei + sender_reserve_wei
```

R57: an arm's gas limit is its route's own (the arm line's `gas_limit`). It
is the plan's reads, swaps and overhead, then every step the plan allows (8)
at the dearer pool's upward crossing plus the walk's 15k step, and a quarter
more for refunds. That is about:

- 1.03M for Uniswap v3 with Aerodrome v2 or v4;
- 1.06-1.07M for Uniswap v3 with PancakeSwap;
- 1.33-1.35M for a pair with Slipstream;
- 1.56M for a pair with a hooked Slipstream pool.

Before R57 every arm carried 1,000,000, short of eight steps on the last two.

R57.3: the spike tiers walk 16 steps, so their arms' limits are:

- about 1.45M for Uniswap v3 with Aerodrome v2 or v4;
- 1.57M for Uniswap v3 with PancakeSwap;
- 1.97-1.98M for a pair with Slipstream;
- 2.20M for a pair with a hooked pool.

Fund a sender for the dearest route its tier arms on. At R57.2's caps:

| Tier cap | Uniswap v3 with PancakeSwap | Hooked pool |
|---|---|---|
| 300 gwei | about 0.47 ETH a sender | 0.66 ETH |
| 500 gwei | about 0.78 ETH | 1.10 ETH |

A sender short of its arm's figure is skipped as `balance` for that arm, so
a lighter float arms only the cheaper routes. The slots
are positions in the key file; take the addresses from
`ops/armed-senders.json`, in its order.

### c. Shadow first

In `mode: shadow` the tiers arm and record, and nothing is sent. Shadow needs
no keys, so the shipped config can add the spike senders to the ordinary
sixteen (`max_senders: 24`) and leave gate C's lane as it was. Read it with
`ops/host/remote.sh armed-sized`; a spike arm's line carries `sized.tier` 3
or more and `bid_model: tier_share`. The report's `armed.sized_engine` has
the sized engine's arms and its last pass's time, beside R39's `engine`. Each tier's senders should hold arms on
target routes; `beyond_cap_usd` says what the tier's size cap left.

### d. Both lanes live

`armed.mode: live` with `armed.sized.mode: live` boots only when the sized
lane's tiers hold every one of its senders and it names `live_ledger`. Then:

- the key file's first `armed.max_arms` keys are R39's worker, to
  `LeanExecutor2`; the next `armed.sized.max_senders` are the sized lane's own
  worker, to `LeanExecutor3`, with its own ledger and day's budget;
- each worker checks its senders against its own executor at boot, so the
  owner authorizes the spike senders on `LeanExecutor3` first (§5c step 2,
  with only those addresses);
- the key file must hold exactly `max_arms + max_senders` keys;
- the report's `armed.live_sized` is the second worker's section; the kill
  file stops both.

Rollback: `armed.sized.mode: shadow` and a restart. R39's lane is untouched.

### e. The feed's fallbacks (`rpc.ws`)

`rpc.ws` is one endpoint or a list. A session that ends having delivered
nothing moves the feed to the next endpoint; one that was delivering is
reconnected to, and after it the first endpoint is tried first. `rpc.http`
takes a list too; its reads stay on whichever endpoint last answered, so
after an outage they return to the first at the next restart.

The shipped configs name publicnode second in both. Probed from the host on
2026-11-13 (`apex denim-check` on a copy of the config, ten minutes): every
subscription accepted on one session, 3,000 of 3,000 heads, all with
`timestampMs`; head lag p50 73 ms, p99 4,216 ms, so the guard held for 97.9%
of heads against the check's 99%. It keeps the run up through a provider
outage with the lane idle about 2% of the time; it is not a replacement. Of
eight other public endpoints none served the feed: no websocket, refused
subscriptions, throttling, or heads without `timestampMs`.

While the keyed provider is out, the report's `rpc` and the journal's
"rotating" and "websocket session ended" lines name the endpoint in use. The
canary's own sends go to `rpc.http[0]` and the sequencer, never to a
fallback.

**R52: publicnode keeps the heads, not the book.**
- What happened: BlockPI returned 503 from 2026-11-26. On publicnode the
  feed got every head but about 1% of the pools' logs: 10 to 25 events per
  15 minutes against a healthy 2,000.
- The effect: the book moved only at its 30-minute full reload. It still
  reported `Verified`, so both engines armed on prices up to 27 minutes old.
  - R39 sent those arms live.
  - The evaluator judged the sized lane's stale arms as fires with nothing to
    trade (11-27: −$303). On chain their predicates never held.
- Both engines now arm only while the feed applies at least 20 events in the
  last 600 blocks, counted from the first head after boot plus 600 blocks.
  Healthy, it applied 131 to 544 every 600 blocks (11-22..26, every hour);
  frozen, 1 to 3.
- What to watch:
  - The journal says "the feed has stopped applying the pools' events: the
    book is frozen" once, and "arming resumes" when it moves again.
  - The report's `armed.book_live`, `armed.book_events` (the last 600 blocks)
    and `armed.frozen_passes` show the same.
  - A frozen book while BlockPI is out is expected: top BlockPI up.
- R56: a frozen book also reconnects the feed, for a new session.
  - Why: on 2026-11-28 a publicnode session sent every head and no logs
    from 07:22 UTC, and its socket never dropped. The session before it had
    sent the logs for 25 minutes.
  - When: at the head the book is judged frozen. If it stays frozen, again
    after 4, 8 and 16 minutes, then every 30 (the full reload's half hour).
    Each reconnect reloads the whole book. A live book starts the count over.
  - Where: BlockPI first, then the fallback when BlockPI's session delivers
    nothing (R43).
  - What to watch: the journal says "the book is frozen: the capture feed
    reconnects", then "websocket session ended … restart asked for". The
    report's `feed.sessions` counts each session.
  - A reconnect is a new session, not a cure: publicnode may send no logs on
    the next one either.
  - R56.1: a failed reload waits before it is asked for again. The wait is
    half a second, doubling to ten, and starts over once a reload succeeds.
    Before, it was asked for again at the next head, about twice a second. On
    2026-11-28 the boot after R56's deploy drew two minutes of that against
    publicnode's 429s, and every reconnect asks for a full reload. The journal
    says "reload failed; asked for again after a wait" with `retry_in_ms`.
- The evaluator records an arm whose start words missed a write as stale, not
  as a fire. Such a write is one to its pools between a minute and five
  seconds before it was armed. The verdict line carries `stale_start` (that
  write), `fired` false and no `trigger_met`; the run report counts `stale`.
- A burn of nothing (a fee poke: a Burn of no liquidity, then a Collect) is
  not such a write: it moves no word and the feed drops it (R52.1). Before
  R52.1, 149 of the first 209 stale verdicts (2026-11-27) were pokes.

**R54: what a fire costs and whether it is held.**
- A sized fire the mirror sizes to nothing (`sized.outcome` `early_exit …`)
  is charged its route's `NoTrade` gas, not the trade's whole
  `gas_expected`. Each venue pair's gas is in `live::gas::SIZED.read`.
- Every bid judged (`per_f`, `own`, `alt`, `base`) under
  `armed.validity_floor_wei_per_gas` (P0-3's name for R54's
  `eval_validity_floor_wei_per_gas`, §5i) lands nowhere: Base's validity
  pool is full and evicts the lowest bid first, unseen. The exception is a
  fire whose rival was our own landed send.
- `ops/shadow.base.yaml` sets the floor to 0.2 gwei, the floor measured on
  11-20..21. To measure it again, take the live ledgers' "txpool is full"
  rate by tip: the floor is the least tip that never met it.

### f. Switched on: both lanes live (2026-11-18, the operator's decision)

`ops/canary.base.yaml` runs §6d: R39 on `LeanExecutor2` with the key file's
first 16 keys, and the sized lane's two spike tiers alone (6 senders at 20
gwei, 2 at 157 gwei) on the next 8, to `LeanExecutor3` at
`0xf7E38331f605a5cBE5062948804e243Ab2dF17Da`. In order:

1. The host, as root: the eight keys, then one file of all 24, R39's first.
   Neither command overwrites a file.
   ```
   # sudo -u apex /opt/apex/bin/apex keys new --count 8 --out /opt/apex/var/armed/armed-spike.keys
   # (umask 377; cat armed.keys armed-spike.keys > armed24.keys.tmp) && chown apex:apex armed24.keys.tmp && mv armed24.keys.tmp armed24.keys
   ```
   `ops/armed-senders-spike.json` lists the eight addresses for `LeanExecutor3`.
   `-20gwei.json` (the first six, 0.0203 ETH) and `-157gwei.json` (the last
   two, 0.1575 ETH) are their funding.
2. The owner deploys `LeanExecutor3` (§5c step 1). Its code hash must print
   `0xfc90…0767`, the shadow's `code_hash`.
3. The owner authorizes the eight senders:
   `--sig "runBatchFrom(string)" ops/armed-senders-spike.json`.
4. The owner funds them: `FundArmedSenders.s.sol --sig "runFrom(string)"`,
   once for each funding file. The script refuses more than 0.2 ETH a sender.
5. Deploy the revision (README §7) and restart `apex-canary`. The boot logs
   both workers' senders. The report's `armed.live_sized` is the sized lane's.

Rollback: `armed.sized.mode: shadow`, `max_senders: 24` and
`keys_file: var/armed/armed.keys`, then a restart. R39's lane is untouched.
`var/armed/armed.disable` stops both workers.

**In shadow until funded (2026-11-20, the operator's decision).** Step 4 was
not done: at the 11-19 boots the eight senders held 0 ETH, and every sized
arm skipped `balance`. `ops/canary.base.yaml` now has `armed.sized.mode:
shadow` and `keys_file: var/armed/armed.keys`, with `max_senders: 8` kept,
so the shadow arms exactly the spike tiers that would send (§6c's ordinary
sixteen stay off). After the owner funds the eight (step 4), going live
again is `mode: live` and `keys_file: var/armed/armed24.keys`, a deploy and a
restart, as in step 5.

### g. R55: the outage alert

The keyed provider was out from 2026-11-26 08:29 UTC and nothing said so.
Three CloudWatch alarms now email the operator, once when each starts and
once when it clears.

| Alarm | Fires when | What to do |
|---|---|---|
| `apex-canary-down` | no fresh report for 10 minutes, or no heartbeat at all (the host down) | `systemctl status apex-canary`; the journal |
| `apex-book-frozen` | `armed.book_live` false for 10 minutes: nothing arms on either lane | usually BlockPI is out (§6e) |
| `apex-blockpi-failing` | the keyed endpoint did not answer the heartbeat (three tries), in each of two 5-minute periods | top BlockPI up; its OK mail is the top-up taking |

- **The heartbeat (the host).** `apex-outage.timer` runs
  `ops/host/outage-heartbeat.sh` every 2 minutes, as apex.
  - `apex outage-status` reads the canary's newest report line for the
    canary and its book.
  - R55.1: it asks the keyed endpoint (`rpc.http[0]` of
    `ops/canary.base.yaml`, its key from `/etc/apex/shadow.env`) for its
    chain id and a head, up to three tries five seconds apart. The canary's
    own calls cannot say: once BlockPI faults, the canary reads from
    publicnode and asks BlockPI almost nothing (11-28: 3 calls in 5
    minutes). This costs two calls a try, a few hundred a day.
  - The script pushes `APEX/CanaryUp`, `APEX/BookLive` and
    `APEX/KeyedRpcOk` (1 good, 0 bad) with the instance role's credentials.
    A reading that cannot be judged is left out, and its alarm keeps its
    state.
- **The AWS side.** `ops/host/outage-alarms.sh [EMAIL]`, from the
  operator's machine with profile apex-us, makes:
  - the SNS topic `apex-outage`;
  - the role's inline policy `apex-outage-metrics` (PutMetricData to the
    namespace APEX only);
  - the three alarms;
  - with EMAIL, the subscription. AWS mails a link, and nothing is sent
    until it is confirmed.
  - Run it only after the heartbeat is installed: a missing heartbeat is a
    canary down.
- **Installing the heartbeat.** As root, after the deploy that carries it:
  ```
  # install -m 0644 /opt/apex/ops/host/apex-outage.service /opt/apex/ops/host/apex-outage.timer /etc/systemd/system/
  # systemctl daemon-reload && systemctl enable --now apex-outage.timer
  # systemctl start apex-outage.service && journalctl -u apex-outage -n 3
  ```
  The last line printed is the readings, e.g.
  `{"canary_up":true,"book_live":false,"keyed_ok":false}`.
- **Cost.** About US$1.50 a month: three custom metrics, three alarms, and
  about 22,000 PutMetricData calls.

### h. Plan steps 9 and 12: the deploy, 24 senders, a first tranche (the operator, 2026-11-29)

The owner deploys R60's `LeanExecutor3` (R51 and R60 in one), authorizes all
24 senders of `armed24.keys` on it in one transaction, and funds a first
tranche of three. R39 is retired: its 16 senders move to the sized lane.

- **Why three senders at 150 gwei.** The float is under 1 ETH. A sender must
  hold its arm's gas limit times its cap (§6b), and 91% of the next-day $50+
  value the three best routes held (11-07..27, ranked on each day's trailing
  week) was on routes with one hooked pool: 2.2M gas at 16 steps. At 150
  gwei that is 0.3295 ETH a sender with the reserves; funded 0.331 ETH, the
  three hold 0.993 ETH. Three senders covered $8.5k a week, and a 45% bid
  under 150 gwei outbid 55% of the $50+ winners' value on our routes (75%
  at 200, 82% at 300): about $4.7k a week winnable, more than two senders at
  200 gwei ($3.6k) or one at 300 ($2.3k). A route with two hooked pools
  (2.6M) is skipped as `balance`.
- **R63: 125 gwei, not 150 (the operator, 2026-11-29).** R62's first boot
  (06:34 UTC) gave two of the three senders USDC/cbBTC on two hooked
  Slipstream pools (`0x784e…f1ba`, `0x4260…0eac`), one in each direction:
  11 of the first 17 arms, at 2,597,500 gas and bid at the cap; the third
  held WETH/cbBTC (`0xec3c…` hook, `0x7aea…` v3) at 2,195,250 gas, about
  105 gwei. Live holds a sender to gas limit × (2 × base fee + bid) plus the
  reserves: 0.390 ETH at 150 gwei, over 0.331, so two senders would skip
  every fire as `balance`. At 125 gwei it is 0.325 ETH, and all three
  routes fit the same 0.993 ETH. 125 gwei's win share lies between 100's
  38% and 150's 55%, unmeasured. The shipped-canary test holds every spike
  tier's cap to a two-hooked-pool arm within the tranche's funding.
- **Why the budget rose.** A pending spike arm holds a NoTrade's cost; 24
  senders' pending arms hold about 0.9 ETH, so the lane's day's budget is 1.0
  ETH under a ceiling of 1.5 (`SIZED_DAILY_LOSS_CEILING_WEI`). The tranche's
  three never reach it; the float bounds what they can lose before a refill.
- **Bids are the senders' own ETH.** The chain admits a transaction only if
  its sender holds gas limit times fee per gas before it runs; a flash loan
  exists only inside it. A landed trade's floor charges its gas to the trade,
  and its profit goes to the owner, who refills the senders.

In order, the owner (each `forge script` first as a dry run, then with
`--broadcast --interactive`; the owner wallet needs about 1 ETH first):

1. Deploy, from a clean build of the script alone, at the owner's nonce read
   once beforehand: type the number `cast nonce` prints for `<N>` (§3a's "One
   copy" has why, and what a refusal means):
   ```
   cast nonce 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 --rpc-url https://mainnet.base.org
   forge clean && forge build script/DeployLeanExecutor3.s.sol
   forge script script/DeployLeanExecutor3.s.sol --sig "run(address,address,uint64)" \
     0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3 0xCB436Ba3acb945b3fc8EE6345857262584356595 <N> \
     --rpc-url https://mainnet.base.org --sender 0x69D54e5fC0b9325D7250f0D0A11690327A3dd8A3
   ```
   It must print the code hash `0x0eba3073041537a18b901498fc565feadc09969ef723c6ed5dd25424e05ef995`,
   the shipped `code_hash`. The dry run prints the address the broadcast
   lands at, `<N>`'s; both sender files are set to it first. Like every real
   sender list they are the operator's working tree's, not git's
   (`ops/armed-senders.example.json` and `-tranche.example.json` have their
   shape). Once the broadcast is mined, the same command refuses and sends
   nothing.
   **Done 2026-11-29 05:23 UTC:** `0x840EcdbD177Ae5F38D7A5d6F26cF1a1C2e08E847`,
   tx `0x8957ed259e52c7362eda30dc0f05bc68dedb148088cecd2ca93a3d523ea8b96d`,
   block 63,697,396 (nonce 112, 0.000025 ETH). On chain its runtime hashes to
   the code hash above, `owner` and `profitRecipient` are the owner, and the
   trader `0xCB43…6595` is an executor. That was before the nonce check, with
   `--sig "run(address,address)"`: two more broadcasts of the same creation
   code, at 05:28 and 05:29 UTC, deployed the unused copies at nonces 113 and
   114 (§5k).
2. The host's config takes the address, with `runtime_code` gone (a deploy of
   that revision): the shadow then judges the chain's code. R62 is that
   revision; `ops/host/deploy.sh` then packages no `LeanExecutor3.runtime.hex`.
3. Authorize the 24: `forge script script/AuthorizeArmedSenders.s.sol --sig
   "runBatchFrom(string)" ops/armed-senders-le3.json` (same `--rpc-url` and
   `--sender`). That file has no `amount_wei`, so it funds nothing.
4. Fund the tranche: `forge script script/FundArmedSenders.s.sol --sig
   "runFrom(string)" ops/armed-senders-t1.json`: three senders to 0.331 ETH
   (the script refuses more than 0.35 a sender).
5. Going live is plan step 13, its own yes: `armed.mode: shadow` (R39 off),
   `armed.sized.mode: live`, a key file of exactly the three funded keys (the
   first three of `armed-spike.keys`), the kill file removed, and a restart.
   `ops/shadow.base.yaml`'s `armed.sized.calibration.live_ledger` becomes
   `var/armed/armed-live.jsonl`, the ledger a sized lane live alone writes.
   The 2026-12-21 pilot does this on `LeanExecutor4`, with P0-5's bootstrap
   in place of one sender a group (§5l).

Rollback: `armed.sized.mode: shadow` and a restart; the owner can revoke any
sender with `setExecutors(..., false)` or trip the circuit.

## 7. R44: Slipstream's third factory

Aerodrome's third Slipstream factory, `0x9CB220581b91b0C83223012FE69688b92aD07a76`
(641 pools on 2026-11-17), held 45% of Base's arbitrage value in the
2026-11-10 audit, and none of its pools were in the book. They are Slipstream
pools to their caller, so every lean executor trades them as deployed
(`test/fork/LeanExecutor2HookFork.t.sol`, `LeanExecutor3HookFork.t.sol`); what
differs is the fee, which comes from a swap hook:

- the fee is fixed for a block by the pool's first swap of that block, at the
  tick the pool stood at before it: `min(base + |tick − TWAP| × K / 1e6, cap)`,
  the TWAP over ten minutes and **rounded down** (the older factories' module
  truncates);
- a backrun behind a trigger on the pool pays the trigger's fee, not the fee of
  where the trigger left the price; the book keeps it (`triggered`);
- the hook can add a tax that grows with the transaction's priority fee. Its
  parameters are zero today. The boot refuses a pool whose tax module charges
  anything ("mev tax"), and a pool whose hook is not the reviewed
  `DynamicSwapFeeHook` at `0xC0ed888AfE87ed1AcF01D9f19bB850159e3ce434`
  ("swap hook"): the refusals are in the boot's `refused` list.

### a. The switch: the venue's inventory

The venue is off until `data/base/aerodrome_slipstream_hook/pools.jsonl`
exists. Without the file the runtime loads none of its pools, the daily
census targets no route through one, and `target_pools.py` is never asked for
one. With it, **every lane that is running trades the venue**, the live armed
lane included: placing the file on the host is the decision.

Build it from the factory (WETH pools of the census's tokens; nothing scraped):

```
$ BASE_RPC_URL=https://base-rpc.publicnode.com,https://base.drpc.org \
    scripts/data/refresh_weth_pools.py --only aerodrome_slipstream_hook --out /tmp/r44   # review
$ BASE_RPC_URL=... scripts/data/refresh_weth_pools.py --only aerodrome_slipstream_hook --write
```

`ops/host/deploy.sh` packs the file when it is there, and says so when it is
not. USDC pairs and pools under the floor arrive as the census targets them
(`target_pools.py`, daily, once the venue is on).

### b. After switching it on

- The boot line's `pools=` and `admitted=` rise together, and `refused` names
  no hooked pool for "swap hook" or "mev tax".
- Against the chain, from the operator's machine (public endpoints): the
  eight deepest pools load and the book's fee is the fee each pool answers.

  ```
  $ cargo test -j 3 -p apex-runtime --test live_book -- --ignored --nocapture the_third_factorys
  ```

- The first census after it (`apex-targets`, daily) may target its routes;
  `targets.json` then names pools of the factory, and the armed report's arms
  name the venue `SlipstreamHook`.

### c. Switching it off

Remove the file on the host and restart `apex-canary`: the venue loads
nothing, and the next census drops its routes. If the tax module's
parameters are ever set, the boot refuses the venue's pools by itself; what
it cannot see is a parameter set between boots, so a "mev tax" refusal at a
restart is the cue to leave the venue off until the book prices the tax.

## 8. P1-1: the census at 500 routes

The audit of 2026-12-01 (P1-1) asks for 500 census routes, not 50. The
census's routes are all that both armed lanes arm, so this is the
coverage it ranks first. R23 said where that value is (2026-10-08): "in
Uniswap v4 and Aerodrome v2, and in pools on our own venues that the shadow
does not hold". The code is ready. The step waits for the own node.

### a. What is ready (2026-12-06)

- **Both engines keep up at 500 routes.** `tests/armed_capacity_bench.rs`
  measures 500 routes over 222 pools, 1,000 slots, three threads a lane.
  - Ten swapped pools (136 stale slots) are repriced in about 50 ms, in
    each lane.
  - On Base the same day, the 222 busiest pools swapped 3.7 to a block on
    average (p90 8, at most 40, in 1,200 blocks over five hours).
  - A block in which 30 or more of them move leaves R39 a pass behind. Its
    arms already out keep their predicates.
  - The measurement ran on a 2.3 GHz four-core Xeon, not the host.
- **The engines find a route by key**, not by scanning the routes for
  every candidate of every pass.
- **The census passes over a route the runtime would not load.** A route
  through a v4 pool the runtime refuses gives its place to the next. The
  runtime refuses a v4 pool that is missing from the v4 inventory, or that
  has any of these:
  - native ETH as `currency1`, or native ETH against WETH;
  - a dynamic fee;
  - a hook that returns a delta;
  - a hook not in `ops/v4-hooks.base.json`.
- **The census prints two lines, and `targets.json` keeps them** as
  `skipped` and `eligible`:

  ```
  P1-1: <n> routes the runtime would not load passed over ($<usd>): {'<reason>': <n>, ...}
  P1-1: <n> routes hold $<usd> of the $<usd> the census found on <n> eligible routes (<share>)
  ```

  A pool of our other venues that the inventories lack is not passed
  over: `target_pools.py` still reads its record after the census.

### b. Why it waits for the own node

- More routes are more pools in the book.
  - The audit counts about 100 pools today: the WETH pairs over $50k.
  - 500 routes add their pools under the floor and their USDC pairs. That
    is an estimated 200 to 400 more; the boot line below gives the count.
- Every pool is read through `rpc.http[0]`, at boot and at each 30-minute
  full reload.
- Today that is BlockPI, which ran out of units on 2026-11-08 and returned
  503 from 2026-11-26 (the audit, §1 item 5). Tripling the book there
  invites a third outage.
- So the own node goes first, as `rpc.http[0]` and `rpc.ws[0]` (the audit's
  P0-4), with BlockPI and publicnode behind it.

### c. The step (the host, once the node is first)

1. **Read the share at 50 first:**
   `journalctl -u apex-targets --since -2d | grep P1-1`. If 50 routes
   already hold nearly all the eligible value, 500 buys little: stop there
   and say so.
2. **Install this revision's unit**, which passes `--data` and `--v4-hooks`.
   Raise `--top` in steps of a day each: 150, then 300, then 500.

   ```
   # install -m 0644 /opt/apex/ops/host/apex-targets.service /etc/systemd/system/
   # sed -i 's/ --top 50 / --top 150 /' /etc/systemd/system/apex-targets.service
   # systemctl daemon-reload && systemctl start apex-targets
   ```

   Each step's first run reads each new route's cheap winners (40 a day,
   seven days back) over the public endpoints (R41.2). For 50 routes that
   backfill took about 20 minutes. Ten times the routes may take hours,
   against the unit's 6-hour `TimeoutStartSec`, which is why the steps are
   small. Watch the run's length in `systemctl status apex-targets`.
3. **Check, after each step's restart of the canary:**
   - the boot line `the census's targets read`: its `routes`, its `pools`,
     and `missing` at 0 (`target_pools.py` read every pool the inventories
     lacked);
   - the boot line `the arming engine arms the targeted routes' cycles`:
     its `cycles` near `routes`. A route whose pools did not load, or whose
     token does not move exactly, does not arm;
   - the status line `armed pass` (README §9): the share priced at the book
     as it stood stays high, and "left waiting a pass" stays near zero
     outside bursts. If it does not, the pass is saturated: go back a step.
4. **Back out:** set `--top` to the step before, then
   `systemctl daemon-reload && systemctl start apex-targets`. The run
   restarts the canary.

Once 500 has held for a day, commit `--top 500` in
`ops/host/apex-targets.service`.

### d. What P1-1 did not build, and why

- **`min_depth_usd` of $10k for targeted pools: already the case.** A
  targeted pool passes the depth floor and the fee cap (R36, R47). The
  floor governs only the parked reactive lane.
- **Dropping the WETH-pair requirement: nothing to drop for two hops.** A
  two-hop cycle starts in WETH or USDC, so its pair holds one of them, and
  USDC pairs load when targeted (R37). A pair with neither needs three
  hops (P1-2, §9).
- **v4 dynamic-fee pools: 0.2-0.3% of the priced volume. Not built.** The
  basis is two half-hour samples of v4 `Swap` logs, 2026-12-06, priced
  where the pool's key was known.
- **More v4 hooks, admitted on evidence: not built.**
  - Hooks that return deltas carried 2.0% and 68.3% of the priced volume
    in the two samples. A delta changes the amounts by design, so "admit
    once simulated swaps match the quote" never admits one. Each would need
    its own model.
  - Hooks without delta flags, off the allowlist: 0.0-0.2% of the priced
    volume (0.9-3.2% of the swaps, most of them unpriced). Review one by
    hand into `ops/v4-hooks.base.json` when the census's P1-1 line passes
    over value as "hook not allowlisted".
  - Caveats: about 17% of the v4 swaps were on pools whose key the samples
    could not read. Volume is not arbitrage value.
- **New venues (Uniswap v2, SushiSwap v3, PancakeSwap v2, the Aerodrome
  forks): deferred.**
  - R23 (2026-10-01..08, all bots, before Denim) valued Uniswap v2 at
    +$3.1k a week, the factory `0x36077d39…` at +$2.6k, and `cl_ade6` at
    +$2.0k. It names neither SushiSwap v3 nor PancakeSwap v2.
  - Each venue needs an executor hop, a book reader, event decoding,
    predicates, a census venue and a gas model. That is weeks of work for
    a share of those sums.
  - They come after 500 routes and three hops (P1-2).

## 9. P1-2: three-hop routes

The audit (P1-2) asks for triangles through the hubs, pruned by the census's
value rather than by enumeration. Built so: the census names the triangles
that traded, through any tokens, and the sized lane arms them on
`LeanExecutor4`, whose plan 4 searches a route of three or four hops on chain
(`LeanSizerN`, at most 24 evaluations and the spot). Nothing changes until
the operator asks for triangles, and the lane is on `LeanExecutor4` (§5f).

### a. What is built (2026-12-06)

- **The race census records each arbitrage's trade order.** For three
  legs or more, `route` holds the pools in the order they traded, taken
  from the legs' token flows (a flash swap's callback can log them out of
  order). A split, a pool traded twice, or a leg of more than one token
  each way has none (`null`). Only days computed from this revision carry
  it: a cached day is not recomputed.
- **`arb_census.targets --triangles N` (default 0)** adds the N most
  valuable three-hop routes beside the `--top` pairs, ranked by the same
  trigger-block value under the pairs' rules: our venues and v4, WETH or
  USDC as the start and only gain, offset 0, and P1-1's loadable pools. A
  triangle never takes a pair's place. A day cached before trade order was
  recorded ranks no triangle of its own. The file's `triangles` block
  (`top`, `routes`, `usd`, `eligible`, `unordered_days`) and two lines say
  so:

  ```
  P1-2: <n> of them three-hop, holding $<usd> of the $<usd> the census found on <n> eligible triangles
  P1-2: <n> days cached before the census recorded trade order rank no triangle of their own: <days>
  ```

  The cheap winners' receipts (R41.2) and the trigger pools (R49) are read
  for the selected triangles as for the pairs, and `--share-out` compares
  our landed triangles with their market.
- **The runtime builds a triangle only for `LeanExecutor4`.** With
  `armed.sized.executor4` set, each three-pool target becomes a cycle,
  ordered by its tokens (`frontier::build_routes`). The boot logs "the sized
  lane arms the census's longer routes on LeanExecutor4" with `routes` and
  `cycles`, and warns with `missing` for a route whose pools did not all
  load or do not chain. Without `executor4` the file's triangles are
  ignored; R39 arms pairs only, either way.
- **How a triangle arms.** Any of its three pools can trigger it. Its arm
  carries predicates on all three pools: the trigger's as a pair's, and each
  other pool inside its adverse band. The spike tiers split the route's value
  by the census's trigger pool, in trade order. The engine's gap statistics
  key a triangle on its whole cycle.
- **Its gas stays within what a pair's sender is funded for.** A
  triangle's arm walks the most tick crossings (at most its tier's
  `max_steps`) whose gas limit is under `N_HOP_LIMIT`, 2,266,250 gas: the
  dearest plan 4 pair (two hooked Slipstream pools at 16 steps). §6h's
  senders are funded for a 2,597,500-gas plan 3 arm at 125 gwei, so a
  triangle never makes a funded sender skip as `balance`. The cost is the
  steps:
  - 3 on Slipstream with two hooked Slipstream pools;
  - 6 on Uniswap v3, PancakeSwap v3 and Slipstream;
  - 8 on three Aerodrome v2 pools.

  A route with no step under the limit is not armed. A pair keeps its
  tier's steps. The search's gas is modelled (`SEARCH4`,
  `crates/apex-runtime/src/live/gas.rs`); Foundry holds its compute terms
  above the search's measured gas on 71 fixture cases
  (`test/lean/LeanSizerN.t.sol`). A NoTrade costs the three pools' reads and
  one evaluation at the spot.
- **The evaluator judges a triangle's fires** against `LeanExecutor4`'s
  code, as a pair's. `apex armed-replay` sizes pairs only and says so for a
  triangle.
- **The ledgers name three pools.** A triangle's arm line lists three
  `pools` and `venues`, and its live ledger records three `pools`. A binary
  from before this revision cannot open a live ledger holding one. To back
  triangles out, set `--triangles 0` and let the next census run restart the
  canary, or remove `executor4`. Do not roll back past this revision once one
  has been sent.

### b. The steps (the host)

1. **Wait for seven days with trade order.** Each daily run computes one new
   day. Until all seven carry `route`, the triangles rank on fewer days than
   the pairs, and the second P1-2 line names the rest.
2. **Ask for triangles during `LeanExecutor4`'s shadow (§5f)**, so that one
   shadow day judges them with the pairs. There is no shadow beside a live
   lane: `apex-shadow` and `apex-canary` share the trader key, and starting
   one stops the other.

   ```
   # sed -i 's/ --top \([0-9]*\) / --top \1 --triangles 20 /' /etc/systemd/system/apex-targets.service
   # systemctl daemon-reload && systemctl start apex-targets
   ```

3. **Read the day's `apex armed-eval`** for the triangles' arms: their
   verdicts, and their fires against `LeanExecutor4`'s code. Keep them for
   the lane's live switch only if they net positive after gas; otherwise
   set `--triangles 0` first.
4. **If the lane is already live on `LeanExecutor4`**, the census's
   triangles go live with its next run. Start with `--triangles 5` and read
   the next day's `apex armed-eval` and P0-5's calibration (§5g) before
   raising it. The lane's daily budget, P0-5's gate on each tier group, and
   the executor's profit check on chain bound what they can lose.

### c. What to expect, and what P1-2 did not build

- **The value is small and spiky.** From 10-18 to 10-26, before Denim, the
  census found $26.5k of trigger-block three-hop WETH value with v4 in 9
  days, 69% of it one $18.3k trade. On our venues alone, three hops or more,
  it found $15.1k (`docs/superpowers/specs/2026-10-28-v4-usdc-armed-lane-design.md`).
  That is every winner's take, before our share. Ours is likely hundreds of
  dollars a day, not thousands (an estimate). The census's `triangles` block
  will say what the market is after Denim.
- **The steps truncate the search.** At 2 to 7 crossings over three pools, a
  triangle whose best size crosses more is sized short. The executor still
  checks its profit on chain.
- **Four hops: not targeted.** A route of four hooked pools has no step
  under the limit, and the census's six-to-eight-hop BTC routes are out of
  reach anyway.
- **Start tokens: WETH and USDC, unless P1-3 is asked for.** cbBTC, cbETH
  and EURC take part as a triangle's middle tokens wherever the census found
  value. A triangle that starts in one is P1-3's (§10): it takes a place in
  `--other-starts`, not `--triangles`.

## 10. P1-3: any start token

The audit (P1-3) asks for routes that start in any token: with callback
chaining the start token needs no lender, so take the profit in the token the
cycle closes in and convert it off chain. Built so: `LeanExecutor4` borrows
nothing (hop 0's pool pays first), so the census may name a route that starts
in, and gains, any token, and the sized lane arms it on `LeanExecutor4`, paid
in that token. Nothing is armed until the operator asks for such routes and
the lane is on `LeanExecutor4` (§5f).

### a. What is built (2026-12-06)

- **`arb_census.targets --other-starts N` (default 0)** adds the N most
  valuable routes that start in, and gain only, one token other than WETH
  and USDC: pairs, and triangles when `--triangles` asks for them. They fill
  a cut of their own: none takes a WETH or USDC route's place, and a
  triangle in another token counts here, not against `--triangles`. The
  other rules are the pairs': our venues and v4, offset 0, P1-1's loadable
  pools, and a known start-in pool (a day cached before R37 names none: its
  routes in other tokens are skipped, never guessed). The file's
  `other_starts` block (`top`, `routes`, `usd`, `eligible`, and `by_token`:
  each token's routes, value, and how many were selected) and these lines
  say what the census found, the second for the ten most valuable tokens:

  ```
  P1-3: <n> of them start in another token, holding $<usd> of the $<usd> the census found on <n> eligible routes in <n> tokens
  P1-3: <token>: $<usd> on <n> routes, <n> selected
  ```

  With `--other-starts 0` the census does not look at other tokens at all.
  `--share-out` keys a route by its pools and its start token (before P1-3 a
  WETH and a USDC route through the same pools were one row) and names the
  start token of a row that is not WETH's.
- **The runtime builds such a route only for `LeanExecutor4`.** With
  `armed.sized.executor4` set, each one becomes a cycle through its pools
  from its token (`frontier::build_routes`: the frontier enumerates no cycle
  from one). The boot logs "the sized lane arms the census's routes in other
  start tokens on LeanExecutor4" with `routes`, `cycles` and `tokens`; warns
  with `missing` for a route whose pools did not all load or do not chain;
  and warns, per token, "no loaded pool pairs this start token with WETH or
  USDC: its routes are never priced". Without `executor4` they are ignored.
  R39 and plan 3 never take one: their executors start in WETH and USDC
  alone.
- **Its price in wei is the book's.** Each pass the engine reads each such
  token's rate, its units a wei, from the loaded pool pairing it with WETH,
  or with USDC at the book's USDC rate, that the inventory holds deepest
  (`depth_usd`, then the most liquidity in range): a concentrated pool's
  price now, or a volatile Aerodrome pool's reserves. A route whose token has
  no rate is not priced. The rate:
  - converts what the plan's floor charges for gas, with 5% added
    (`RATE_CUSHION_PERCENT`), as for USDC;
  - converts the size caps: `max_size_wei`, and each tier's, at the rate, so
    a route in cbBTC sizes up to the same value in ETH as a WETH route. The
    live worker holds the plan to that cap at the arm's own rate, and sends
    no arm in another token that carries none;
  - values the bid's surplus, the evaluator's fires (`start_per_eth` on the
    arm and the verdict) and a landing's `net_wei`, as decision 4 values
    USDC's.
- **Gas: the recipient's balance written from zero.** The recipient may
  hold none of a new token, and converting its profit off chain may empty it
  again, so a route in another token is priced 17,100 gas more
  (`ZERO_SLOT_PREMIUM`), every time. The executor's floor measures the real
  gas either way.
- **A token that does not move exactly is never armed.** R37's transfer
  check at boot leaves out the pools of a token with a fee on transfer, or a
  failing transfer, start token or not.
- **No plan 4 without a rate.** At rate 0 the executor charges its gas 1:1,
  as wei; a plan from any start token but WETH that carries none is never
  built.
- **The profit stays in that token.** `LeanExecutor4` pays it to its
  `profitRecipient` in the start token. The live report's `paid_by_start`
  sums what landings paid in each such token, in its own units: what the
  recipient holds until the operator converts it. Converting it is not
  built: it is the operator's, off chain.

### b. The steps (the host)

1. **Measure, before anything is armed.** Once the day's `apex-targets` run
   has cached every day, run the census once by hand to a file of its own:
   the canary's targets and its book are untouched.

   ```
   # cd /opt/apex/scripts/data && runuser -u apex -- nice -n 19 python3 -m arb_census.targets --race /opt/apex/var/census --days 7 --top 50 --other-starts 50 --out /opt/apex/var/census/targets-p1-3.json --meta /opt/apex/var/census/meta.json --live-ledger /opt/apex/var/armed/armed-live.jsonl --data /opt/apex/data/base --v4-hooks /opt/apex/ops/v4-hooks.base.json
   ```

   Read the P1-3 lines against the pairs' value (`eligible`). This is every
   winner's take on the trigger block, not ours.
2. **Ask for them during `LeanExecutor4`'s shadow (§5f)**, and only if step
   1 found value worth the risks below, so that one shadow day judges them
   with the WETH and USDC routes:

   ```
   # sed -i 's/ --top \([0-9]*\) / --top \1 --other-starts 10 /' /etc/systemd/system/apex-targets.service
   # systemctl daemon-reload && systemctl start apex-targets
   ```

   Each route adds its pools to the canary's book, read through the first
   endpoint like P1-1's (§8b): keep N small until the own node is first.
3. **Read the day's `apex armed-eval`** for their arms and fires, valued at
   their arms' rates. Keep them for the live switch only if they net
   positive after gas; otherwise set `--other-starts 0` first.
4. **Live: convert the profit.** Read `paid_by_start` in the live report,
   and convert what the recipient holds on a schedule of the operator's
   choosing: until then it carries the token's price risk.

### c. What to expect, and the risks

- **The value is unmeasured here.** R37 left other tokens out with USDT's
  gain value at $6.6k in 9 days before Denim
  (`docs/superpowers/specs/2026-10-28-v4-usdc-armed-lane-design.md`), the
  market's, before our share. The census's `other_starts` block (step 1) is
  the first measurement after Denim. Expect it to be smaller than the WETH
  and USDC routes', and concentrated in a few tokens.
- **The rate is a price read off the book.** A pool's price can move between
  the arm and the fire. Within the 5% cushion, the floor still covers the
  gas; beyond it (a stale or manipulated rate pool), a landed trade can net
  less in ETH than the floor meant. The deepest pool is chosen to make that
  hard; a thin token's deepest pool may still be thin.
- **The profit carries the token's price** until it is converted, and
  converting costs a swap's fee and slippage. A small-cap token's profit can
  lose more on the way out than the trade made. Prefer tokens with deep
  pools against WETH or USDC.
- **Each landing writes a fresh balance slot** when the recipient holds none
  of the token: 17,100 gas more, priced in.
