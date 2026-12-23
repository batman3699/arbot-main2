# Apex System: competitiveness audit, 2026-12-01

Audited at `7b73563` (R63). The question asked: what exact code changes make
Apex a top-five Base arbitrage bot at $25k net a month.

Revised 2026-12-03 after a review against the code and the Aerodrome hook's
verified source. Section 5 lists what changed and why.

## 0. Verdict

**No set of changes to the lane as it stands gets to $25k a month.** The
engineering is unusually careful: fail-closed configs, write-ahead ledgers,
mutation-tested invariants, quotes that match simulation to the wei. The
problem is strategy and scale. Sixty-three rounds have polished one narrow lane
aimed at about $1k a week of the market. Meanwhile the winners cover thousands
of pools, at less gas per trade, from tens to hundreds of funded EOAs, on
their own nodes.

The repo's own numbers:

| | Figure | Source |
|---|---|---|
| Target | $833/day net | `docs/targets.md` |
| All Base arbitrage, all bots (pre-Denim) | $20.5k/day ($143k a week, 2026-10-01..08) | PLAN.md R23 |
| The share the target needs | about 4% of the whole market, net of tips | derived |
| R39 lane, realised on chain | 437 landings, **0.002083 ETH net** (about $5–7) over about 5 days | `specs/2026-10-30-any-size-armed-lane-design.md:233` |
| Gate A″ own-bid wins, re-judged (pre-Denim) | 245 wins, $84.28 → **113 wins, $6.31**, the same 14 h | `ops/host/ARMED.md:569` |
| Win rate, predicted vs realised | **0.28 predicted, 0.04 realised** | `specs/2026-10-29-armed-bid-from-own-fires-design.md:151` |
| Sized lane today | shadow; 3 senders funded 0.331 ETH each, spike moves of 0.047 ETH or more only | `ops/canary.base.yaml:136-188` |
| That lane's own ceiling estimate | about $4.7k a week *winnable rival value*, before the 45% tip, NoTrades and misses | ARMED.md §6h |

The evaluator has overstated live results by 7–13x twice (the two rows above).
Read every projection in this repo, including the sized lane's, as an upper
bound.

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
2. **Gas per trade sets the bid per gas, and we use roughly 1.5–2x the
   winners'.**
   - Base orders by priority fee *per gas*. The tier-share bid is 45% of a
     fire's expected net divided by the route's modelled gas *used*
     (`armed/threshold.rs:600`), so gas used caps how hard we can bid.
   - R35's validity winners used 190–740k gas.
   - Ours, as `live/gas.rs` models it (`SIZED` reads, its 110k overhead,
     `LEAN` hops, `:181-196`, `303-325`):
     - a v3/v3 trade, about 420k before walk steps;
     - a v3/hooked-Slipstream trade, about 740k before steps, of which up to
       about 225k is the hook priced as the block's first swap (P0-7);
     - 15k a step plus the pool's own crossing.
   - R39's fixed-size LeanExecutor2 landed at 227–298k (median 234k). The
     on-chain sizing reads and the fixed overhead are most of the gap.
   - The 1.5–2x is a model estimate. Measure it from our receipts against
     the winners' on the same routes.
   - Gas *limits* are a separate cost. Spike arms ask for 1.45M–2.6M
     (ARMED.md §6b, R63), two to four times what they use: sixteen steps,
     plus a quarter for refunds. A limit costs capital (item 3), not bid.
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
   - It hits R39, whose cheap winners bid 1–80 Mwei a gas (ARMED.md:254) and
     which the committed `canary.base.yaml` still runs (`armed.mode: live`),
     and the ordinary tiers. The spike tier bids far above it.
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
   - Cuts part of the measured fixed cost, the trade's 56,663 gas ("the
     transaction, Morpho Blue's loan, the settlement", `LEAN`'s comment). The
     21,000 intrinsic in it stays, so at most about 35k of it goes, plus the
     `balanceOf` pre-check. On v4 routes it also cuts `take`, 39,014.
   - Estimate: −20–45k gas a trade, about −60–85k on v4-first routes.
     Measure it in the fork test before counting on it.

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
   - A stale fee is **not** bounded by the predicates: they watch price
     words, not the factory's fee. If the fee rises after arming, the
     computed out fails the pool's k check and the transaction reverts at the
     full bid.
   - So round the plan's fee up one step, and a fee change then costs a little
     output instead of a revert. Or add the factory's fee word to the
     validity predicates.

d. **The hooked Slipstream fee.** `LeanPools3.sol:116` calls `fee()`, which
   runs the hook's TWAP, configuration, discount and tax path.
   - The hooked read half is 150,900 gas against 62,000 for a plain Slipstream
     pool: about 89k spent sizing with a view. **But that holds only when
     ours is the block's first swap on that pool.**
   - The hook stores `blockFee[pool][block.number]` at the block's first swap
     and answers later calls from it (`_getFeeAndStore` and `_getFee` in
     `DynamicSwapFeeHook`, verified source at `0xC0ed…e434`). A backrun
     behind a trigger on the hooked pool, in the same block, reads the cache.
   - So the saving is real when the hooked pool is the *other* leg. Call the
     hook's `blockFee(pool, block.number)` first. When it is zero, take the
     fee from the plan, or pay for the full read.
   - The floor in `_trade` (`:317-319`) still guards every result.
   - Routes with a hooked pool held 91% of the three best routes' $50+
     value (ARMED.md §6h). The same cache matters more for the hop than for
     the read: see P0-7.

e. **A cheap early exit: for the probe lane (P2), not for validity arms.**
   - A validity transaction is included only while its predicates hold, and
     they already pin both pools' prices (`predicate::trigger` and
     `adverse_band`). On an armed transaction a price-only exit would almost
     never fire. Armed NoTrades come from liquidity and size, after the prices
     pass.
   - Build it into the probe contract (P2). Read only the two price words
     (`slot0`, `getReserves`, or one `extsload`). Return `NoTrade(NO_GAP)`
     under a plan-supplied margin, before the bitmap, `liquidity()` and the
     18-bound `Leg` allocation (`LeanPools3.sol:37`). Target: ≤ 25k gas.
   - Armed NoTrades get cheaper through d, P0-6 and P0-7 instead.

f. **Plan decoding.** `run` and every callback decode the plan into memory
   again (`:222`, `:275`, `:285`, `:294`). Pass what the callback needs in
   transient slots, as `T_SIZE` already does.

g. **Gas targets for the fork test:**
   - ≤ 300k for a two-hop v3/v3 trade;
   - ≤ 450k for one hooked leg, measured both first and second in its block;
   - ≤ 25k for the probe's NoTrade (P2).

   Add these as assertions in `test/fork/LeanExecutor4Fork.t.sol`, so a
   regression fails CI.

**P0-2. Re-fit the gas model and the gas limits. Keep the steps.**
- Re-measure `SIZED` and `LEAN` (`live/gas.rs:181-196`, `303-325`) on the new
  executor.
- **Do not cut `max_steps: 16`** (`canary.base.yaml:188`). On 11-21 three of
  the four spike fires stopped at the lane's then eight steps: $1,970 traded,
  $2,438 beyond the steps (`canary.base.yaml:185-187`). The steps are where
  the spike money is.
- Cut the cost of a step instead: `SIZED.step` (15k) plus the pool's
  crossing.
- Replace the limit's flat quarter (`armed/plan.rs:116-124`, `× 5 / 4`) with
  each route's measured ratio of peak to used gas.
- The limit drives a sender's required balance linearly. Expect a cut in the
  tens of percent, not the 2.5x the first draft promised. Measure it.

**P0-3. Enforce the validity floor in the sender, and detect eviction.**
- This matters for R39 and the ordinary tiers (P1-5), not for the spike tier
  at 125 gwei. Until it lands, retire R39 as plan step 13 says
  (ARMED.md §6h).
- In `armed/live.rs::check` (`:686-688`), skip with reason `floor` any attempt
  whose `priority < eval_validity_floor_wei_per_gas`. Rename the key
  `validity_floor_wei_per_gas` and read it from both places.
- **First, probe what eviction looks like.** Nothing in the repo shows what
  `base_transactionStatus` answers for an evicted validity transaction. Send
  one deliberately under the floor and poll it. If "unknown" can also mean
  "not yet seen", free a slot only after K answers in a row.
- Then, in `on_head`, poll `base_transactionStatus` (already modelled in
  `apex-chain/src/base/submit.rs:212`) for each pending hash every N heads.
  - On an eviction, free the sender's slot in the engine (`sized.rs`
    `st.senders`), so the slot re-arms instead of idling for its window.
  - Re-arm on the **same nonce**, so a wrong reading still lands at most one
    of the two.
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
- Add a calibration gate in config validation, on a confidence bound, not a
  count. Spike fires are rare (four on 11-21), so "the last 50 fires" would
  hold a tier in shadow for weeks.
  - Run one sender per tier live.
  - Allow more senders only once the 90% lower bound of its realised win rate
    is at least half the predicted.
  - Stop the tier when the upper bound falls under half.
  - Refuse the boot when a tier asks for more senders than its evidence
    allows, naming the tier.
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

**P0-7. Stop pricing every hooked hop as the block's first swap.**
- `LEAN.slipstream_hook` is 326,700 (`live/gas.rs:308-314`). It is "Uniswap's
  figure plus the first swap's excess: an arm cannot know it will not be
  first". Measured, the hooked pool's first swap of a block is 365,911 and a
  second is 228,218.
- The arm cannot know that; the executor can. When the hooked pool is the
  trigger, and our transaction lands behind the trigger in the same block
  (R35's offset 0), ours is the second swap.
- The cost of not knowing, at 125 gwei:
  - `run()` adds `p.swapGas` at `tx.gasprice` to its floor. It demands
    137,693 × 125 gwei ≈ 0.017 ETH too much, and NoTrades any trade netting
    less than that, at the full bid.
  - Off chain, the same gas, with up to about 89k of read (P0-1d), sits in
    the tier-share bid's divisor (`threshold.rs:600`). The bid per gas is up
    to about 30% lower than the same trade could pay.
- The fix:
  - Carry both figures in the plan.
  - In `run()`, call the hook's `blockFee(pool, block.number)`; use the
    second-swap figure when it is non-zero.
  - Price the arm off chain at the expected figure, weighted by the share of
    our landed hooked hops that were second in their block.
  - Keep the gas limit at the first-swap figure: a limit is a cap.
- Test it in P0-1g's fork test, then check it on our landings' receipts.
- **The same hook can tax priority fees.** Its parameters are zero today, and
  the boot refuses a taxed pool (`live/book.rs:722`). But a parameter set
  between boots goes unseen (ARMED.md §7c), so re-check the tax module's
  multiplier at every full reload.
- The 91% of the best routes' value that sits on hooked pools is there at
  Aerodrome's discretion: one parameter change by the module's owner taxes
  priority-fee backruns on all of them.

**P0-8. Capital and refills, written down.**
- 32–64 senders at 0.325 ETH each is 10.4–20.8 ETH of float in hot keys
  before P0-2's cut. That is the 2.6M-gas arm at 125 gwei. Budget it, and the
  loss bound per key, before P1-4.
- Refills are manual today: the owner runs `FundArmedSenders.s.sol` when the
  report's `days_left` runs low (ARMED.md:531). At 32 senders or more that is
  a daily chore, and a source of outages.
  - Automate the refills from a treasury, with a per-day cap.
  - Sweep profit back the same way.
- Count the node (P0-4) and the host against the target: $833 a day is net of
  them.

### P1: coverage, where the money is

**P1-1. The universe.**
- Load every pool of the venues held, plus Uniswap v2, SushiSwap v3,
  PancakeSwap v2 and the Aerodrome forks the R23 census valued.
- Admit more v4 hooks than the allowlist of one (`ops/v4-hooks.base.json`).
  - Admit on evidence, not on flags alone: a hook without delta flags can
    still revert or change its fee.
  - A hook is admitted once simulated swaps through it match the quote, and
    a deny list is kept.
- v4 pools with the dynamic-fee flag are refused outright
  (`LeanPools3.sol:92`).
  - Census their share of v4 arbitrage value first.
  - A hook that sets its fee with `updateDynamicLPFee` keeps it in
    `Slot0.lpFee`, readable with the same `extsload`.
  - A hook that overrides the fee in `beforeSwap` needs review, like the
    allowlist's.
- Lower `min_depth_usd` to $10k for targeted pools, and drop the WETH-pair
  requirement in the inventory filter.
- Raise the census targets from 50 to 500
  (`scripts/data/arb_census/targets.py`).

**P1-2. Three-hop cycles.**
- `live/frontier.rs::build_starts` enumerates triangles through the hub set:
  WETH, USDC, cbBTC, cbETH, EURC. Let the census add hubs by value.
- The first draft also listed USDbC. It is the bridged USDC, and its
  liquidity has moved to native USDC.
- Prune by the census's value, not by enumeration.
- Needs P0-1b.

**P1-3. Any start token.** With callback chaining (P0-1a) the start token
needs no lender. Take profit in the hub token the cycle closes in, and convert
off-chain.

**P1-4. Senders.**
- After P0-1 and P0-2, scale from 3 to 32–64 senders, with P0-8's capital
  and refills in place.
- First build the send-rate limiter (`send_rate_per_s`). The sequencer
  answered 429 at about 13 sends a second in bursts (any-size spec §R39 on the
  host).
- Spread keys so one 429 does not stall a batch (R53 already sends a batch
  concurrently).

**P1-5. Ordinary tiers on the sized lane.**
- The live lane is spike-only. Turn the ordinary tiers back on with bids at or
  above the validity floor (P0-3).
- R23 found 56% of the value outside spike hours.
- The floor is 0.2 gwei, against a measured median winner of 0.005 gwei
  (ARMED.md:550, before the pool filled). An ordinary fire must now pay at
  least about 0.0001 ETH of tip at 500k gas.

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
   - Target: under 50k gas when nothing pays (P0-1e).
   - **Not sent every block.** At 200 ms blocks that is 432,000 transactions
     a day per lane. At 50k gas, a base fee near 0.0003 gwei and a 1–17 Mwei
     priority, that is 0.03–0.37 ETH a day of execution gas, before L1 data
     fees and before a single win.
   - R35's "$100/day to take ~$1,350" was at 2 s blocks, a tenth of the
     sends.
   - Set the cadence from spam.py's post-Denim winners: their sends a second,
     their gas, their take.
3. The risk is policy, not code. Base can reprice or deprioritise this traffic
   at any hardfork. Size it as one lane among several, never the only one.

### P3: hygiene that pays for itself

- **Take `crates/arb-exec-legacy` out of the workspace.** It is 68k lines the
  binary does not use. The host already builds only `-p apex-runtime --bin
  apex` (README §7), so this saves CI time (`cargo test --workspace`), not
  deploy time.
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
- **Gating on evaluator projections.** It has over-predicted 7–13x twice.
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

## 5. Review, 2026-12-03

The question put to this audit was whether these changes guarantee the
highest profits and a top-five place. **No list of code changes can.**
- Rivals change their bids and their gas.
- The market's size moves with volatility.
- The census behind every value figure here is pre-Denim.
- Base can reprice validity transactions at any hardfork, and Aerodrome can
  tax backruns with one parameter.

What the list can do is remove the reasons Apex loses that sit in its own
code. Section 4's decision point is the honest gate.

Checked against the code at `7b73563` and the hook's verified source, the first
draft had these errors. Each is corrected above.

| Item | First draft | Corrected | Why |
|---|---|---|---|
| §1.2 | we carry 2–5x the winners' gas | roughly 1.5–2x on like routes | compared our *limits* with their *use*; the bid divides by use (`threshold.rs:600`) |
| §0 table | $107.73 (4 h) against $6.31 (14 h) | $84.28 → $6.31, the same 245 wins | two windows and two figures mixed |
| P0-1a | −30–70k gas | −20–45k; −60–85k on v4-first routes | the 21,000 intrinsic stays |
| P0-1c | a stale fee is bounded by the predicates | it is not; round the fee up | predicates watch prices, not fees |
| P0-1d | saves 89k | only when ours is the block's first swap on the pool | the hook caches the block's fee |
| P0-1e | a ≤ 25k NoTrade for arms | for the probe lane only | predicates already pin both prices |
| P0-2 | cut `max_steps` to p95; 2.5x senders per ETH | keep 16 steps; cut the cost of a step | 3 of 4 spike fires on 11-21 ran past 8 steps |
| P0-3 | poll the status, free the slot | probe eviction first; re-arm on the same nonce | the eviction signal is unverified |
| P0-5 | N ≥ 50 fires per tier | a confidence bound on one sender | four spike fires on 11-21 |
| P1-2 | USDbC as a hub | dropped | its liquidity moved to native USDC |
| P2 | sent each block | cadence from post-Denim winners | 432,000 sends a day at 200 ms |
| P3 | the host compiles the whole workspace | it builds only `apex` | README §7 |

New in this revision:
- P0-7: hooked hops priced as the block's first swap, and the MEV-tax risk;
- P0-8: capital and refills;
- P1-1: v4 dynamic-fee pools;
- §1.4: the floor hits R39 and the ordinary tiers, not the spike tier.

### Revised order

1. Start the node (P0-4) now. It takes days to sync and runs alongside the
   rest.
2. P0-7 and P0-1 (a, c, d, f) as one executor, gated by P0-1g's fork test.
3. P0-2, re-fit on the new executor's measurements.
4. P0-5's gate, then P0-6 in shadow.
5. Section 4's decision point: two weeks of realised net per sender-day.
6. P0-3 together with P1-5. Until then, retire R39.
7. P0-8's capital, then the rest of P1.
