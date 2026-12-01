# Apex System: competitiveness audit, 2026-12-01

Audited at `7b73563` (R63). The question asked: what exact code changes make
Apex a top-five Base arbitrage bot at $25k net a month.

## 0. Verdict

**No set of changes to the lane as it stands gets to $25k a month.** The
engineering is unusually careful: fail-closed configs, write-ahead ledgers,
mutation-tested invariants, quotes that match simulation to the wei. The
problem is strategy and scale. Sixty-three rounds have polished one narrow lane
aimed at about $1k a week of the market. Meanwhile the winners cover thousands
of pools, at 2–5x less gas per trade, from tens to hundreds of funded EOAs, on
their own nodes.

The repo's own numbers:

| | Figure | Source |
|---|---|---|
| Target | $833/day net | `docs/targets.md` |
| All Base arbitrage, all bots (pre-Denim) | $20.5k/day ($143k a week, 2026-10-01..08) | PLAN.md R23 |
| The share the target needs | about 4% of the whole market, net of tips | derived |
| R39 lane, realised on chain | 437 landings, **0.002083 ETH net** (about $5–7) over about 5 days | `specs/2026-10-30-any-size-armed-lane-design.md:233` |
| Gate A″ projection, then the re-judge | $107.73 in 4 h projected; **$6.31 in 14 h** after re-judging | `ops/host/ARMED.md` §3g–h |
| Win rate, predicted vs realised | **0.28 predicted, 0.04 realised** | `specs/2026-10-29-armed-bid-from-own-fires-design.md:151` |
| Sized lane today | shadow; 3 senders funded 0.331 ETH each, spike moves of 0.047 ETH or more only | `ops/canary.base.yaml:136-188` |
| That lane's own ceiling estimate | about $4.7k a week *winnable rival value*, before the 45% tip, NoTrades and misses | ARMED.md §6h |

The evaluator has overstated live results by about 10x twice. Read every
projection in this repo, including the sized lane's, as an upper bound.

**Scope.** I read the live path line by line:
- the contracts: `LeanExecutor3`, `LeanSizer3`, `LeanPools3` and
  `LeanPlan3Codec`;
- in `apex-runtime`: `armed/sized.rs`, `armed/live.rs`, `armed/predicate.rs`,
  `armed/bid.rs` and `live/gas.rs`;
- the validity submitter, `ops/canary.base.yaml` and the runbooks.

The rest was sampled. `crates/arb-exec-legacy`, 68k of the repo's 120k lines
of Rust, is not a dependency of the `apex` binary.

## 1. Why it loses, ranked by money

1. **Coverage is tiny.**
   - The frontier is two-hop only: `live/frontier.rs:172`, `hops: 2`,
     `GasClass::TwoHopConcentrated`. The contract plan is a fixed `Hop3[2]`
     (`LeanPlan3Codec.sol:28`, `LENGTH = 162`).
   - Start tokens are WETH and USDC only.
   - The universe is about 100 pools: WETH pairs, `max_fee_ppm: 3000`,
     `min_depth_usd: 50000` (`canary.base.yaml:298-299`).
   - The census targets 50 routes.
   - R35 measured the winners firing "on ordinary moves across thousands of
     pools and v4", from 4 to 194 EOAs each.
2. **Gas per trade sets the bid per gas, and we carry 2–5x the winners'.**
   - Base orders by priority fee *per gas*. On the same gap, a rival using
     400k gas can bid 2–5x more per gas than an arm using 1–2M.
   - R35's validity winners ran 190–740k gas.
   - Ours (`live/gas.rs:181-196`, `303-325`):
     - a 110k overhead;
     - a NoTrade read of 40–151k per leg;
     - 15k per walk step;
     - hops of 116k (Uniswap v3), 232–256k (Slipstream) and 327k (hooked
       Slipstream).
   - Spike arm limits are 1.45M–2.6M gas (ARMED.md §6b, R63).
3. **Capital caps the coverage.**
   - A validity transaction needs `balance ≥ gas_limit × (2·base + bid)`
     (`armed/live.rs:688`, `723-727`).
   - At 2.6M gas and 125 gwei that is 0.325 ETH a sender, so 1 ETH buys three
     standing arms.
   - Cutting gas (item 2) is also the capital fix.
4. **Arms below the validity pool's floor vanish, unseen.**
   - The pool has been full since 2026-11-13 and evicts the lowest bid
     without a word to the sender. The floor is 0.2 gwei
     (`ops/shadow.base.yaml:152-157`).
   - That floor is applied only in the evaluator (`armed/run.rs:794-796`).
   - The live worker still sends under it, and still counts the sender busy
     for an arm the builder dropped.
5. **A rented RPC is the single point of failure and the budget.**
   - BlockPI ran out of units on 2026-11-08 and the run was down for days. It
     returned 503 from 2026-11-26, and the book froze while both engines armed
     on prices up to 27 minutes old (R52).
   - Its unit budget forced `eval_simulations_per_run: 2`
     (`canary.base.yaml:193`): the correctness check is a 2-in-thousands
     sample.
   - Its 20,000-log cap needed R26.2's range splitter.
   - The winners run their own nodes.
6. **The EV model is uncalibrated where the money is risked.**
   - The NoTrade prior defaults to 2% (`shadow/config.rs:414-415`, `515`) and
     has never been measured for spike tiers.
   - Each spike NoTrade costs 0.013–0.05 ETH at 125 gwei (the config's own
     comment).
   - The tier-share bid at 125 gwei is "unmeasured" (R63's own words).
7. **The strategy R35 measured as profitable was never built.**
   - Spam bots took most of the non-validity value: on-chain searchers sitting
     after the trigger at 1–17 Mwei/gas, with 40–56k-gas no-ops.
   - R35: "0x780a… spends ~$100/day spamming to take ~$1,350", an
     order-of-magnitude return on spend.
   - R35 is pre-Denim, so it has to be re-measured (P2).

## 2. The exact changes, in order

### P0: before funding one more sender

**P0-1. `contracts/lean/LeanExecutor4.sol`: a lean executor for gas, not
generality.** Keep LeanExecutor3's safety model: the trader-only check, the
circuit, the deadline, the floor priced at `tx.gasprice`. Change:

a. **No lender; chain the swap callbacks.**
   - Start with hop 0's `swap`. In `uniswapV3SwapCallback`,
     `pancakeV3SwapCallback` or Aerodrome's `hook(...)`, run the remaining
     hops, then pay hop 0 from their proceeds.
   - Delete:
     - the Balancer and Morpho branches (`LeanExecutor3.sol:253-260`,
       `269-286`);
     - the lender `balanceOf` pre-check (`:244`);
     - the constructor approvals (`:164-165`).
   - For a v4-first route, run the whole route inside one `unlock` and settle
     only the net deltas. Today it takes the full size (`:296`), then syncs,
     transfers and settles each v4 hop (`:358-364`, `:401-405`).
   - Cuts most of the measured fixed cost, the trade's 56,663 gas ("the
     transaction, Morpho Blue's loan, the settlement", `LEAN`'s comment),
     which includes the 21,000 intrinsic. On v4 routes it also cuts `take`,
     39,014.
   - Estimate: −30–70k gas a trade.

b. **N hops (2–4).**
   - Make `Hop3[2]` (`LeanPlan3Codec.sol:28`) length-prefixed.
   - `LeanSizer3` keeps its closed form for two hops.
   - For three or more, ternary-search the input over the exact `quote`
     chain, at most 24 evaluations, with the walk's step limit per hop.

c. **Aerodrome v2.**
   - Drop `getAmountOut` (`LeanExecutor3.sol:338`) and
     `factory().getFee()` (`LeanPools3.sol:88`).
   - Carry the fee in the plan's 3-byte fee field. Compute out from the
     reserves `load` already read.
   - A stale fee fails the pool's own k check: a revert, bounded by the
     predicates.

d. **The hooked Slipstream fee.** `LeanPools3.sol:116` calls `fee()`, which
   runs the hook's TWAP, configuration, discount and tax path.
   - The hooked read half is 150,900 gas against 62,000 for a plain Slipstream
     pool: about 89k spent sizing with a view.
   - Read the hook's stored per-block fee where the trigger already set it, or
     take the fee from the plan.
   - The floor in `_trade` (`:317-319`) still guards every result.
   - Routes with a hooked pool held 91% of the three best routes' $50+
     value (ARMED.md §6h).

e. **A cheap early exit.**
   - First read only the two price words: `slot0`, `getReserves`, or one
     `extsload`.
   - Return `NoTrade(NO_GAP)` when the margin is under a plan-supplied
     minimum, before the bitmap, `liquidity()` and the 18-bound `Leg`
     allocation (`LeanPools3.sol:37`).
   - Target: a NoTrade of ≤ 25k gas, against 80–190k today.

f. **Plan decoding.** `run` and every callback decode the plan into memory
   again (`:222`, `:275`, `:285`, `:294`). Pass what the callback needs in
   transient slots, as `T_SIZE` already does.

g. **Gas targets for the fork test:**
   - ≤ 300k for a two-hop v3/v3 trade;
   - ≤ 450k for one hooked leg;
   - ≤ 25k for a NoTrade.

   Add these as assertions in `test/fork/LeanExecutor4Fork.t.sol`, so a
   regression fails CI.

**P0-2. Re-fit the gas model and the gas limits.**
- Re-measure `SIZED` and `LEAN` (`live/gas.rs:181-196`, `303-325`) on the new
  executor.
- Cut the spike tier's `max_steps: 16` (`canary.base.yaml:188`) to each
  route's measured p95 steps, and size the arm's gas limit from it
  (`SizedTerms::gas_limit`).
- The limit drives a sender's required balance linearly.
- Expected: limits ≤ 1.0M, so about 2.5x more senders per ETH.

**P0-3. Enforce the validity floor in the sender, and detect eviction.**
- In `armed/live.rs::check` (`:686-688`), skip with reason `floor` any attempt
  whose `priority < eval_validity_floor_wei_per_gas`. Rename the key
  `validity_floor_wei_per_gas` and read it from both places.
- In `on_head`, poll `base_transactionStatus` (already modelled in
  `apex-chain/src/base/submit.rs:212`) for each pending hash every N heads.
  - On "unknown" or "dropped", free the sender's slot in the engine
    (`sized.rs` `st.senders`), so the slot re-arms instead of idling for its
    window.
- Measure the floor daily from the sends that met "txpool is full", not once.

**P0-4. Your own node.**
- Run a Base node (op-reth/base-reth) next to the sequencer region already
  chosen in the host README §3.
- Make it `rpc.http[0]` and `rpc.ws[0]` (`canary.base.yaml:29-45`); keep
  BlockPI and publicnode as fallbacks only.
- Then:
  - set `eval_simulations_per_run` to every fire;
  - drop the 30-minute full reload's byte budget;
  - remove the 20k-log splitting.
- Later: read state in process (an ExEx or a revm over the node's database),
  not over websocket logs.

**P0-5. Gate live on realised numbers, not projections.**
- Replace the `p_no_trade_ppm` default (`shadow/config.rs:515`) with per-tier
  rates measured from the verdicts: landed and NoTraded, over landed.
- Add a calibration gate in config validation:
  - a tier may be `mode: live` only after its last N ≥ 50 fires show realised
    p_win within ±50% of predicted;
  - refuse the boot otherwise, naming the tier.
- Report each sender-day's realised net, not `net_usd_*` projections.

**P0-6. Shadow-test a liquidity bound on the trigger pool.**
- `predicate::trigger` (`armed/predicate.rs:123-129`) holds a CL trigger to
  its price alone.
- Base LPs mint and burn around swaps (7–13% of applied swaps, `ops/host/README.md` §9),
  and a fire against a thinner trigger pool NoTrades at the full bid.
- Add `liquidity ≥ liquidity_floor_bps × point.trigger.state.liquidity`, the
  liquidity at the threshold, as `adverse_band` already does for the other
  pool.
- Shadow first: count the fires it removes against the NoTrades it prevents.

### P1: coverage, where the money is

**P1-1. The universe.**
- Load every pool of the venues held, plus Uniswap v2, SushiSwap v3,
  PancakeSwap v2 and the Aerodrome forks the R23 census valued.
- Admit v4 pools whose hooks have no delta-returning flags, instead of an
  allowlist of one (`ops/v4-hooks.base.json`).
- Lower `min_depth_usd` to $10k for targeted pools, and drop the WETH-pair
  requirement in the inventory filter.
- Raise the census targets from 50 to 500
  (`scripts/data/arb_census/targets.py`).

**P1-2. Three-hop cycles.**
- `live/frontier.rs::build_starts` enumerates triangles through the hub set:
  WETH, USDC, cbBTC, cbETH, USDbC, EURC.
- Prune by the census's value, not by enumeration.
- Needs P0-1b.

**P1-3. Any start token.** With callback chaining (P0-1a) the start token
needs no lender. Take profit in the hub token the cycle closes in, and convert
off-chain.

**P1-4. Senders.**
- After P0-1 and P0-2, scale from 3 to 32–64 senders.
- First build the send-rate limiter (`send_rate_per_s`). The sequencer
  answered 429 at about 13 sends a second in bursts (any-size spec §R39 on the
  host).
- Spread keys so one 429 does not stall a batch (R53 already sends a batch
  concurrently).

**P1-5. Ordinary tiers on the sized lane.**
- The live lane is spike-only. Turn the ordinary tiers back on with bids at or
  above the validity floor (P0-3).
- R23 found 56% of the value outside spike hours.

### P2: build and measure the on-chain searcher lane

R35's numbers are pre-Denim, and 200 ms blocks change spam economics per unit
of time.

1. Write `scripts/data/arb_census/spam.py`. It reruns R35's offset-0
   classification over a post-Denim week:
   - each sender's no-op count and gas;
   - each sender's priority;
   - each sender's take.
2. Build only if spend-to-take is above 3x.
   - The contract: `contracts/probe/ProbeExecutor.sol`, holding a packed list
     of pool pairs.
   - It reads one price word a pool and the margin in LeanSizer3's closed
     form, and trades only above the floor.
   - Target: under 50k gas when nothing pays.
   - Sent each block at a priority below the typical trigger's, from the
     reactive lane's signer pool.
3. The risk is policy, not code. Base can reprice or deprioritise this traffic
   at any hardfork. Size it as one lane among several, never the only one.

### P3: hygiene that pays for itself

- **Take `crates/arb-exec-legacy` out of the workspace.** It is 68k lines the
  binary does not use, and the host compiles the whole workspace on a
  `c7i.xlarge` at every deploy (README §7).
- **Build releases in CI and ship the binary with its hash.** Stop compiling on
  the trading host.
- **Deploy executors through CREATE2 from a pinned build.** Under via_ir the
  code hash depends on the compile set: the R37 deploy left two stray
  `LeanExecutor2` copies on which the trader is still an executor. Revoke the
  trader on `0x29b9…66f6` and `0x3F59…51Ed`.
- **Add a per-bot leaderboard to `arb_census/report.py`.** Each sender
  cluster's daily take and our rank among them. "Top five" then becomes a
  number the census prints each day.

## 3. What to stop

- **Raising spike caps before gas is cut** (125 → 300 → 500 gwei). Each step
  multiplies the capital locked and each NoTrade's cost. At current gas, a
  high cap mostly buys larger losses.
- **Gating on evaluator projections.** It has over-predicted about 10x twice.
  Gate on landed, realised net.
- **One-route fixes.** R44–R63 shipped twenty rounds for a three-sender
  tranche. The returns are in breadth: P0-1, P1-1 and P1-2.

## 4. A realistic outcome

- Nothing here guarantees a top-five place or $25k a month: rivals adapt, and
  the census's market size moves with volatility.
- After P0 (about 3–5 focused weeks, my estimate), the bot is gas-competitive
  on the routes it already holds. Judge it on two weeks of realised net per
  sender-day.
- P1 (another 4–8 weeks) is what makes it a contender in breadth.
- If realised net after P0 is not at least $50–100 a day on the current
  routes, more breadth will not rescue the lane. That is the decision point
  for P2 and for the capital to commit.
