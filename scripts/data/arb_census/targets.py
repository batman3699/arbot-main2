"""Build the Armed Lane v2 daily route-target file (Task 8.5 R36).

Run from ``scripts/data`` so the existing ``arb_census`` package and
``race_analysis`` module are importable::

    python3 -m arb_census.targets \
      --race /opt/apex/var/census --days 7 --top 50 \
      --out /opt/apex/var/apex/targets.json \
      --share-out /opt/apex/var/apex/armed-share.json \
      --var /opt/apex/var/apex \
      --meta /opt/apex/var/census/meta.json \
      --gaps /opt/apex/var/census/r33-gaps.json \
      --live-ledger /opt/apex/var/apex/armed-live.jsonl

The target universe is deliberately strict: two-hop routes over
``race.OURS`` and Uniswap v4 that start in, and gain only, WETH or USDC
(R37), whose arbitrage was taken in its trigger block.
The script never guesses missing route fields. If Task 1's route-aware census
schema is unavailable, it fails rather than silently writing an empty target
set.

P1-1: a route through a v4 pool the runtime would not load (``--data``'s v4
inventory and ``--v4-hooks``, by the runtime's own rules) gives its place to
the next. The file says how many ranked within the cut and why (``skipped``),
and what the census found eligible (``eligible``), so the selected routes'
share of the value can be read before ``--top`` is raised (ops/host/ARMED.md
§8).

P1-2: ``--triangles N`` adds the N most valuable three-hop routes beside the
``--top`` pairs, ranked by the same value, their pools in trade order (the race
census's ``route``). A triangle never takes a pair's place: the pairs are what
the lane trades and has measured, and only LeanExecutor4 arms a triangle. The
default is none. A day cached before the race census recorded trade order
ranks no triangle of its own; the file names those days
(``triangles.unordered_days``).

P1-3: ``--other-starts N`` adds the N most valuable routes that start in, and
gain only, one token other than WETH and USDC (pairs, and triangles with
``--triangles``), beside the WETH and USDC routes and taking none of their
places. Only LeanExecutor4 arms them: it borrows nothing, so any start token
needs no lender. Their profit is paid in that token. The file's
``other_starts`` block says what the census found in each such token.
"""
from __future__ import annotations

import argparse
import gzip
import json
import math
import os
import sys
from collections import defaultdict
from datetime import date, datetime, time, timedelta, timezone
from pathlib import Path
from typing import Any, Callable, Iterable, Mapping, Sequence

from arb_census import contest, race
from arb_census.venues import USDC, WETH

UTC = timezone.utc
CACHE_SCHEMA_VERSION = 1
MIN_ROUTE_BIDS = 20
MAX_U128 = (1 << 128) - 1
# R41.2: winners bid by the gap they take (11-04: under $1 a median 8.8 Mwei a
# gas, 55% of the gap; $1-3 72%; $3-10 34%; $10-100 27%; $100 up 9%), so each
# route's bids are banded by gap value, and a rung bids against its own band.
# The first edge is where the race census reads receipts.
BAND_EDGES_USD = (race.VALUED_USD, 3.0, 10.0)
# R41.2: the cheap winners whose receipts are read, per selected route and day.
SMALL_SAMPLE = 40
# R37: the tokens a route may start in, and gain. P1-3: any one token, for
# the --other-starts cut.
STARTS = frozenset({WETH, USDC})
VENUES = race.OURS | {race.V4}
# P1-2: the most hops a route may have. LeanExecutor4's search arms three
# (four would walk too few steps to be worth a place: apex-runtime's
# N_HOP_LIMIT), and by default the pairs every lane arms.
MAX_HOPS = 3
DEFAULT_MAX_HOPS = 2
# R44: Slipstream's third factory, as the census names it and as a day cached
# before it had a name does. Its routes are targets only while its inventory
# is on the host: without that file the runtime loads none of its pools
# (live::inventory::load), and a route through one would only take a place.
HOOK_VENUES = frozenset({"slipstream_9cb2", "factory:0x9cb220581b91b0c83223012fe69688b92ad07a76"})
HOOK_INVENTORY = Path("aerodrome_slipstream_hook") / "pools.jsonl"


# P1-1: the runtime's admission of a v4 pool (live::inventory::load_v4 and
# live::v4::refusal), applied before the ranking's cut. At --top 500 a route
# through a pool the runtime refuses would only take a place from one it can
# arm. A 20-byte pool of our venues is always loadable: target_pools.py reads
# a record for any pool the inventories lack, after this script runs.
V4_INVENTORY = Path("uniswap_v4") / "pools.jsonl"
V4_DYNAMIC_FEE = 0x800000
# A hook's four delta-returning permission bits, the low bits of its address.
V4_RETURNS_DELTA = 0xF
NATIVE = "0x" + "0" * 40
# Where the canary's config points its hook allowlist (universe.v4_hooks).
DEFAULT_V4_HOOKS = "/opt/apex/ops/v4-hooks.base.json"


def venues_for(data: Path) -> frozenset:
    """The venues a route may trade, given the inventories under `data`."""
    return VENUES | HOOK_VENUES if (data / HOOK_INVENTORY).is_file() else VENUES


def v4_refusal(record: Mapping[str, Any], allowed_hooks: set[str]) -> str | None:
    """Why the runtime refuses the v4 pool `record` describes, in its words
    and its order, or None when it loads it."""
    currency0, currency1 = str(record["currency0"]).lower(), str(record["currency1"]).lower()
    hooks = str(record["hooks"]).lower()
    if int(currency1, 16) == 0:
        return "native currency1"
    if int(currency0, 16) == 0 and currency1 == WETH.lower():
        return "native ETH against WETH"
    if int(record["fee"]) & V4_DYNAMIC_FEE:
        return "dynamic fee"
    if int(hooks, 16) & V4_RETURNS_DELTA:
        return "hook returns a delta"
    if int(hooks, 16) != 0 and hooks not in allowed_hooks:
        return "hook not allowlisted"
    return None


def v4_admission(data: Path, hooks: Path | None) -> dict[str, str | None]:
    """Each v4 pool ID in `data`'s inventory: why the runtime refuses it, or
    None. Without the hook list no hook is allowed, as in a runtime without
    `universe.v4_hooks`; without the inventory, no v4 pool loads at all."""
    allowed: set[str] = set()
    if hooks is not None and hooks.is_file():
        allowed = {str(h["address"]).lower() for h in json.loads(hooks.read_text())["hooks"]}
    path = data / V4_INVENTORY
    if not path.is_file():
        return {}
    out: dict[str, str | None] = {}
    for line in path.read_text().splitlines():
        if line.strip():
            record = json.loads(line)
            out[str(record["pool_id"]).lower()] = v4_refusal(record, allowed)
    return out


def refusal_of(pool: str, v4: Mapping[str, str | None]) -> str | None:
    """Why the runtime would not load `pool`; only a v4 pool's ID can say."""
    if len(pool) != 66:
        return None
    return v4.get(pool.lower(), "not in the v4 inventory")


def _normalise(value: Any) -> str | None:
    """Return a normalised string identifier, or None for invalid input."""
    if not isinstance(value, str) or not value.strip():
        return None
    return value.strip().lower()


def _finite_number(value: Any) -> float | None:
    """Coerce a JSON numeric value to a finite float without accepting bools."""
    if isinstance(value, bool) or value is None:
        return None
    try:
        number = float(value)
    except (TypeError, ValueError, OverflowError):
        return None
    return number if math.isfinite(number) else None


def _integer(value: Any) -> int | None:
    """Accept integer values and decimal/0x strings found in JSON ledgers."""
    if isinstance(value, bool) or value is None:
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, str):
        try:
            return int(value, 0) if value.lower().startswith("0x") else int(value)
        except ValueError:
            return None
    try:
        converted = int(value)
    except (TypeError, ValueError, OverflowError):
        return None
    return converted if converted == value else None


def route_start(arb: Mapping[str, Any]) -> str | None:
    """The token a route starts in: its sole gain token (R37)."""
    gains = arb.get("gain")
    if not isinstance(gains, (list, tuple)) or len(gains) != 1:
        return None
    return _normalise(gains[0])


def route_key(arb: Mapping[str, Any]) -> tuple[str, ...] | None:
    """Return the route's pools in trade order: (start-in pool, other pool)
    for a pair, preserving route direction.

    The start-in pool took the start token (R37's ``start_in``). A cache
    written before R37 has none: a WETH route falls back to ``weth_in``,
    and any other route is skipped, never guessed.

    P1-2: a route of three pools is the race census's ``route``, its pools
    in the order they traded, start-in first. A day cached before the census
    recorded one has none, and its route is skipped, never guessed from the
    log order."""
    pools = arb.get("pools")
    start_in = _normalise(arb.get("start_in"))
    if start_in is None and "start_in" not in arb and route_start(arb) == _normalise(WETH):
        start_in = _normalise(arb.get("weth_in"))
    if isinstance(pools, (list, tuple)) and len(pools) == 3 and start_in is not None:
        return _trade_order(pools, arb.get("route"), start_in)
    if not isinstance(pools, (list, tuple)) or len(pools) != 2 or start_in is None:
        return None
    normalised = [_normalise(pool) for pool in pools]
    if any(pool is None for pool in normalised):
        return None
    if normalised[0] == normalised[1] or normalised.count(start_in) != 1:
        return None
    other = normalised[1] if normalised[0] == start_in else normalised[0]
    return (start_in, other)


def _trade_order(pools: Sequence[Any], route: Any, start_in: str) -> tuple[str, ...] | None:
    """P1-2: ``route`` as a key, when it names each of ``pools`` once and
    starts in the pool that took the start token."""
    if not isinstance(route, (list, tuple)) or len(route) != len(pools):
        return None
    ordered = tuple(_normalise(pool) for pool in route)
    if any(pool is None for pool in ordered) or len(set(ordered)) != len(ordered):
        return None
    if set(ordered) != {_normalise(pool) for pool in pools} or ordered[0] != start_in:
        return None
    return ordered


def _build_key(arb: Mapping[str, Any]) -> tuple[str, ...] | None:
    """(the route's pools in trade order, then its start token): one pool
    order in two start tokens is two opposite trades."""
    key, start = route_key(arb), route_start(arb)
    return None if key is None or start is None else (*key, start)


def _route_key(arb: Mapping[str, Any]) -> tuple[str, ...] | None:
    """Backward-compatible private alias for route_key."""
    return route_key(arb)


def is_other_start(start: str | None) -> bool:
    """P1-3: whether ``start`` is a start token other than WETH and USDC."""
    return start is not None and start not in {_normalise(token) for token in STARTS}


def select(arb: Mapping[str, Any], max_hops: int = DEFAULT_MAX_HOPS, any_start: bool = False) -> bool:
    """Whether an observed arbitrage belongs in the phase-1 target universe.

    Eligibility matches the R36 implementation-plan contract, as R37
    widened it: exactly two hops, both venues in ``race.OURS`` or Uniswap
    v4, WETH or USDC as the sole positive gain token, a known start-in pool,
    and offset zero (the trigger block itself). P1-2: up to ``max_hops``
    hops (at most ``MAX_HOPS``), a longer route's in a known trade order.
    P1-3: with ``any_start``, any one token as the sole gain and start.
    """
    if not isinstance(arb, Mapping):
        return False

    pools = arb.get("pools")
    if not isinstance(pools, (list, tuple)) or not 2 <= len(pools) <= min(max_hops, MAX_HOPS):
        return False
    hops = _integer(arb.get("hops", len(pools)))
    if hops != len(pools):
        return False

    venues = arb.get("venues")
    if not isinstance(venues, (list, tuple)) or not venues:
        return False
    our_venues = {str(venue).lower() for venue in VENUES}
    if any(not isinstance(venue, str) or venue.lower() not in our_venues for venue in venues):
        return False

    start = route_start(arb)
    if start is None or (not any_start and is_other_start(start)):
        return False

    if _integer(arb.get("offset")) != 0:
        return False
    return _route_key(arb) is not None


def _observed_bid(arb: Mapping[str, Any]) -> int | None:
    """Return a receipt-backed effective priority fee in wei per gas.

    R34's ``prio`` field is already ``effectiveGasPrice - baseFeePerGas``;
    do not multiply it by gas or convert it into a share of arbitrage value.
    ``gas`` is still required to establish that the record has a usable
    execution receipt rather than a placeholder observation.
    """
    bid = _integer(arb.get("prio"))
    gas = _integer(arb.get("gas"))
    if bid is None or gas is None or bid < 0 or bid > MAX_U128 or gas <= 0:
        return None
    return bid


def band(usd: float) -> int:
    """R41.2: the gap band of an arbitrage worth ``usd``: 0 under the first
    of ``BAND_EDGES_USD``, one more from each edge it reaches."""
    return sum(usd >= edge for edge in BAND_EDGES_USD)


def sample_small(day: Mapping[str, Any], selected: set[tuple[str, ...]], rpc: Any,
                 per_route: int = SMALL_SAMPLE) -> int:
    """R41.2: read the receipts of up to ``per_route`` of each selected
    route's eligible winners worth under ``race.VALUED_USD`` on ``day``,
    whose priority fees the race census does not read: the bids a cheap rung
    contests. The sample is the lowest transaction hashes, so a rerun reads
    only what an earlier one did not, and one whose receipt did not read is
    marked and passed over. Returns how many were read."""
    by_route: dict[tuple[str, ...], list[dict[str, Any]]] = defaultdict(list)
    for arb in day.get("arbs", []):
        # Any route of the cut's: `selected` holds only those.
        if not select(arb, MAX_HOPS, any_start=True):
            continue
        key = _build_key(arb)
        usd = _finite_number(arb.get("usd"))
        if key in selected and usd is not None and 0 <= usd < race.VALUED_USD:
            by_route[key].append(arb)
    want: list[dict[str, Any]] = []
    for arbs in by_route.values():
        have = sum(arb.get("prio") is not None for arb in arbs)
        todo = sorted((a for a in arbs if a.get("prio") is None and not a.get("prio_unread")), key=lambda a: str(a.get("tx")))
        want += todo[:max(0, per_route - have)]
    if not want:
        return 0
    _, read = race.read_prio(rpc, want)
    got = {id(arb) for arb in read}
    for arb in want:
        if id(arb) not in got:
            arb["prio_unread"] = True
    return len(read)


def fill_trigger_pools(day: Mapping[str, Any], selected: set[tuple[str, ...]], rpc: Any) -> int:
    """R49: give the selected routes' eligible arbitrage of
    ``race.VALUED_USD`` or more on ``day`` the pool its trigger was on, where
    a day cached before the race census recorded it has none. A rerun reads
    only what is left: one given a pool, or marked unread, is not asked for
    again. Returns how many were given a pool."""
    want: list[dict[str, Any]] = []
    for arb in day.get("arbs", []):
        if not select(arb, MAX_HOPS, any_start=True) or arb.get("trigger_pool") or arb.get("trigger_unread") or not arb.get("trigger"):
            continue
        usd = _finite_number(arb.get("usd"))
        if _build_key(arb) in selected and usd is not None and usd >= race.VALUED_USD:
            want.append(arb)
    return len(race.read_trigger_pools(rpc, want)) if want else 0


def _day_label(day: Mapping[str, Any]) -> str | None:
    value = day.get("date") or day.get("day")
    if not isinstance(value, str):
        return None
    candidate = value[:10]
    try:
        return date.fromisoformat(candidate).isoformat()
    except ValueError:
        return None


def calibration(fit_bids: Sequence[int], held_out_bids: Sequence[int]) -> list[dict[str, Any]]:
    """Compare empirical bid-CDF fit with the last-day holdout.

    The candidate bids are the fit sample's 25th, 50th, 75th and 90th
    percentile order statistics using index ``floor(n * p)`` (clamped to the
    final element). ``fit`` and ``held_out`` are the shares of observations
    *strictly below* that candidate bid, matching the runtime's F(b) contract.
    """
    fit = [_integer(x) for x in fit_bids]
    held_out = [_integer(x) for x in held_out_bids]
    if any(x is None or x < 0 for x in fit + held_out):
        raise ValueError("calibration bids must be non-negative integers")
    fit_values = sorted(x for x in fit if x is not None)
    held_values = [x for x in held_out if x is not None]
    if not fit_values or not held_values:
        return []

    rows: list[dict[str, Any]] = []
    for percentile in (0.25, 0.50, 0.75, 0.90):
        index = min(len(fit_values) - 1, int(len(fit_values) * percentile))
        bid = fit_values[index]
        fit_share = sum(value < bid for value in fit_values) / len(fit_values)
        held_share = sum(value < bid for value in held_values) / len(held_values)
        rows.append({"bid": bid, "fit": fit_share, "held_out": held_share})
    return rows


def _selected_route_observations(
    days: Sequence[Mapping[str, Any]], selected_routes: set[tuple[str, ...]],
) -> tuple[list[int], dict[tuple[str, ...], list[int]], list[list[int]]]:
    """Return bids for the selected route universe, with one list per day."""
    all_bids: list[int] = []
    by_route: dict[tuple[str, ...], list[int]] = defaultdict(list)
    by_day: list[list[int]] = []
    for day in days:
        daily: list[int] = []
        for arb in day.get("arbs", []):
            if not select(arb, MAX_HOPS, any_start=True):
                continue
            key = _build_key(arb)
            if key not in selected_routes:
                continue
            # Keep calibration and the aggregate bid CDF consistent with the
            # observations admitted to route ranking and per-route samples.
            usd = _finite_number(arb.get("usd"))
            # R41.2: R36's bids are the winners from VALUED_USD, as before
            # the cheap ones were read; those are in the bands only.
            if usd is None or usd < race.VALUED_USD:
                continue
            bid = _observed_bid(arb)
            if bid is None:
                continue
            daily.append(bid)
            all_bids.append(bid)
            by_route[key].append(bid)
        by_day.append(daily)
    return all_bids, by_route, by_day


def _all_finite(value: Any) -> bool:
    """Recursively ensure the JSON payload contains no NaN or infinities."""
    if isinstance(value, float):
        return math.isfinite(value)
    if isinstance(value, Mapping):
        return all(_all_finite(k) and _all_finite(v) for k, v in value.items())
    if isinstance(value, (list, tuple)):
        return all(_all_finite(item) for item in value)
    return True


def build(days: Sequence[Mapping[str, Any]], top: int = 50,
          refuse: Callable[[str], str | None] | None = None,
          triangles: int = 0, other_starts: int = 0) -> dict[str, Any]:
    """Build Task 2's ``targets.json`` from daily R34 race results.

    Route ranking uses accumulated trigger-block arbitrage value. Bid samples
    are raw effective priority fees per gas in wei and are drawn only from the
    selected top-K routes, not from routes the runtime will never arm.

    P1-1: with `refuse`, a route through a pool it names a reason for gives
    its place to the next, and the file counts what was passed over.

    P1-2: and the `triangles` most valuable three-hop routes, beside the
    `top` pairs: a triangle never takes a pair's place.

    P1-3: and the `other_starts` most valuable routes in a start token other
    than WETH and USDC (pairs, and triangles when `triangles` asks for
    them), in a cut of their own: they take no WETH or USDC route's place.
    """
    if isinstance(top, bool) or not isinstance(top, int) or top < 0:
        raise ValueError("top must be a non-negative integer")
    if isinstance(triangles, bool) or not isinstance(triangles, int) or triangles < 0:
        raise ValueError("triangles must be a non-negative integer")
    if isinstance(other_starts, bool) or not isinstance(other_starts, int) or other_starts < 0:
        raise ValueError("other_starts must be a non-negative integer")
    max_hops = MAX_HOPS if triangles else DEFAULT_MAX_HOPS
    any_start = other_starts > 0

    by_route: dict[tuple[str, ...], dict[str, Any]] = {}
    day_labels: list[str] = []
    finite_source_data = True
    # P1-2: the days cached before the race census recorded trade order.
    unordered_days: list[str] = []

    for day in days:
        label = _day_label(day)
        if label and label not in day_labels:
            day_labels.append(label)
        arbs = day.get("arbs", [])
        if not isinstance(arbs, list):
            raise ValueError(f"day {label or '<unknown>'} has a non-list arbs field")
        if max_hops > 2 and any(isinstance(arb, Mapping) and _integer(arb.get("hops")) == 3 and "route" not in arb
                                for arb in arbs):
            unordered_days.append(label or "<unknown>")

        for arb in arbs:
            if not select(arb, max_hops, any_start):
                continue
            key = _build_key(arb)
            if key is None:
                continue
            raw_usd = arb.get("usd")
            usd = _finite_number(raw_usd)
            if usd is None:
                # Don't silently mark a partial, malformed census live-ready.
                finite_source_data = False
                continue
            if usd < 0:
                finite_source_data = False
                continue

            raw_prio, raw_gas = arb.get("prio"), arb.get("gas")
            if (raw_prio is None) != (raw_gas is None):
                finite_source_data = False
            if raw_prio is not None:
                parsed_prio = _integer(raw_prio)
                if parsed_prio is None or parsed_prio < 0 or parsed_prio > MAX_U128:
                    finite_source_data = False
            if raw_gas is not None:
                parsed_gas = _integer(raw_gas)
                if parsed_gas is None or parsed_gas <= 0:
                    finite_source_data = False

            item = by_route.setdefault(key, {"pools": list(key[:-1]), "start": key[-1], "usd": 0.0,
                                             "arbs": 0, "_bids": [], "_bands": [[] for _ in range(len(BAND_EDGES_USD) + 1)],
                                             "_trigger": [0.0] * (len(key) - 1)})
            item["usd"] += usd
            item["arbs"] += 1
            # R49: what each of its pools triggered, of its arbitrage of
            # race.VALUED_USD or more (a cached day's are read back from the
            # receipts down to that, by fill_trigger_pools).
            trigger_pool = _normalise(arb.get("trigger_pool"))
            if trigger_pool is not None and usd >= race.VALUED_USD:
                for leg, pool in enumerate(item["pools"]):
                    if trigger_pool == pool:
                        item["_trigger"][leg] += usd
            bid = _observed_bid(arb)
            if bid is not None:
                if usd >= race.VALUED_USD:
                    item["_bids"].append(bid)
                item["_bands"][band(usd)].append(bid)
            if not math.isfinite(item["usd"]):
                finite_source_data = False

    ordered = sorted(by_route.items(), key=lambda pair: (-pair[1]["usd"], pair[0]))
    skipped: dict[str, int] = {}
    skipped_usd = 0.0
    # P1-2: each length fills its own cut, in the one ranking. P1-3: and the
    # routes in other start tokens fill theirs, whatever their length.
    def cut_of(item: Mapping[str, Any]) -> int | str:
        return "other" if is_other_start(item["start"]) else len(item["pools"])

    cuts = {2: top, 3: triangles, "other": other_starts}
    taken = {cut: 0 for cut in cuts}
    selected_pairs = []
    for key, item in ordered:
        if taken == cuts:
            break
        cut = cut_of(item)
        if taken[cut] == cuts[cut]:
            continue
        why = None if refuse is None else next((w for w in (refuse(pool) for pool in item["pools"]) if w), None)
        if why is None:
            selected_pairs.append((key, item))
            taken[cut] += 1
        else:
            skipped[why] = skipped.get(why, 0) + 1
            skipped_usd += item["usd"]
    selected_keys = {key for key, _ in selected_pairs}

    # R41.2: the edges in wei at the last day's ETH price, which the runtime
    # compares a rung's surplus with; without one there are no bands.
    eth_usd = next((p for p in (_finite_number(day.get("eth_usd")) for day in reversed(days)) if p and p > 0), None)
    banded = eth_usd is not None
    routes: list[dict[str, Any]] = []
    for key, item in selected_pairs:
        row: dict[str, Any] = {"pools": item["pools"], "start": item["start"], "usd": item["usd"], "arbs": item["arbs"]}
        if len(item["_bids"]) >= MIN_ROUTE_BIDS:
            row["bids_wei_per_gas"] = sorted(item["_bids"])
        if banded:
            # A band with too few of the route's own is left empty: the
            # runtime bids it against the route's R36 list, as before bands.
            row["bands_wei_per_gas"] = [sorted(b) if len(b) >= MIN_ROUTE_BIDS else [] for b in item["_bands"]]
        if sum(item["_trigger"]) > 0:
            # R49: the engine's spike tiers wait on the pool that moves first.
            row["trigger_usd"] = list(item["_trigger"])
        routes.append(row)

    all_bids, _, bids_by_day = _selected_route_observations(days, selected_keys)
    # The last complete day is held out. With one day there is no fit/holdout
    # split; with no bid samples on either side calibration is explicitly empty.
    fit_bids = [bid for daily in bids_by_day[:-1] for bid in daily]
    held_out_bids = bids_by_day[-1] if bids_by_day else []
    calibration_rows = calibration(fit_bids, held_out_bids)

    # Production passes distinct, dated days. Keep no-date unit fixtures useful,
    # but do not call duplicated dated inputs seven-day coverage.
    labels_for_input = [_day_label(day) for day in days]
    if any(label is not None for label in labels_for_input):
        enough_days = (
            all(label is not None for label in labels_for_input)
            and len(set(labels_for_input)) >= 3
            and len(set(labels_for_input)) == len(labels_for_input)
        )
    else:
        # Unlabelled synthetic fixtures stand for distinct input days. The
        # production CLI always attaches an exact UTC date to every day.
        enough_days = len(days) >= 3

    now = datetime.now(UTC).isoformat(timespec="seconds").replace("+00:00", "Z")
    payload: dict[str, Any] = {
        "generated_at": now,
        "days": day_labels,
        "top": top,
        "ok": False,
        "routes": routes,
        "bids_wei_per_gas": sorted(all_bids),
        "calibration": calibration_rows,
        # R41: each day's offset unit, for the record; the ranking is the same
        # in each (offset 0 in the day's own unit).
        "units": {_day_label(day): day.get("offset_unit") for day in days if _day_label(day)},
    }
    if banded:
        payload["band_edges_wei"] = [int(edge * 10**18 / eth_usd) for edge in BAND_EDGES_USD]
    # P1-1: everything the census found eligible, against which the selected
    # routes' share of the value is read before raising --top.
    payload["eligible"] = {"routes": len(by_route), "usd": sum(item["usd"] for item in by_route.values())}
    if refuse is not None:
        # P1-1: the routes that ranked within the cut and would not load.
        payload["skipped"] = {"routes": sum(skipped.values()), "usd": skipped_usd,
                              "by_reason": dict(sorted(skipped.items()))}
    if triangles:
        # P1-2: the triangles' own cut, what the census found of them, and
        # the days whose own triangles could not rank. P1-3: a triangle in
        # another start token is the other starts' (below), not counted twice.
        found = [item for item in by_route.values() if cut_of(item) == 3]
        chosen = [r for r in routes if cut_of(r) == 3]
        payload["triangles"] = {"top": triangles, "routes": len(chosen), "usd": sum(r["usd"] for r in chosen),
                                "eligible": {"routes": len(found), "usd": sum(item["usd"] for item in found)},
                                "unordered_days": unordered_days}
    if other_starts:
        # P1-3: the other start tokens' cut, and what the census found in
        # each token, the most valuable first.
        found = [item for item in by_route.values() if is_other_start(item["start"])]
        chosen = [r for r in routes if is_other_start(r["start"])]
        tokens: dict[str, dict[str, Any]] = {}
        for item in found:
            t = tokens.setdefault(item["start"], {"routes": 0, "usd": 0.0, "selected": 0})
            t["routes"] += 1
            t["usd"] += item["usd"]
        for r in chosen:
            tokens[r["start"]]["selected"] += 1
        payload["other_starts"] = {"top": other_starts, "routes": len(chosen), "usd": sum(r["usd"] for r in chosen),
                                   "eligible": {"routes": len(found), "usd": sum(item["usd"] for item in found)},
                                   "by_token": dict(sorted(tokens.items(), key=lambda kv: (-kv[1]["usd"], kv[0])))}
    payload["ok"] = bool(enough_days and routes and finite_source_data and _all_finite(payload))
    return payload


def ours_vs_market(days: Sequence[Mapping[str, Any]], landings: Iterable[Mapping[str, Any]],
                   max_hops: int = DEFAULT_MAX_HOPS, any_start: bool = False) -> list[dict[str, Any]]:
    """Compare trigger-block market value with realised Landed records by day/route.

    Task 8 records route pools WETH-in first. Matching preserves that order,
    so reverse-direction opportunities remain distinct. If test/legacy input
    has no day labels at all, the function falls back to a route-level aggregate
    without a ``day`` field; production census data is date-labelled.

    P1-2: routes of up to ``max_hops`` pools, a longer one's in trade order
    on both sides (the arm records its legs' pools so).

    P1-3: a route is its pools and its start token: WETH into a WETH/cbBTC
    pool and cbBTC into it are opposite trades (before P1-3 a WETH and a
    USDC route through the same pools were one row). A row names its start
    token when it is not WETH, as the ledger does. With ``any_start``, routes
    in any start token.
    """
    labelled_days = {label for day in days if (label := _day_label(day))}
    use_days = bool(labelled_days)
    weth = _normalise(WETH)
    market: dict[tuple[str | None, tuple[str, ...], str], float] = defaultdict(float)
    ours: dict[tuple[str | None, tuple[str, ...], str], dict[str, int]] = defaultdict(
        lambda: {"ours_landed": 0, "ours_net_wei": 0}
    )

    for day in days:
        label = _day_label(day)
        arbs = day.get("arbs", [])
        if not isinstance(arbs, list):
            continue
        for arb in arbs:
            if not select(arb, max_hops, any_start):
                continue
            key, start = route_key(arb), route_start(arb)
            usd = _finite_number(arb.get("usd"))
            if key is not None and start is not None and usd is not None and usd >= 0:
                market[(label if use_days else None, key, start)] += usd

    for record in landings:
        if not isinstance(record, Mapping) or record.get("kind") != "landed":
            continue
        pools = record.get("pools")
        if not isinstance(pools, (list, tuple)) or not 2 <= len(pools) <= min(max_hops, MAX_HOPS):
            continue
        normalised = tuple(_normalise(pool) for pool in pools)
        if any(pool is None for pool in normalised) or len(set(normalised)) != len(normalised):
            continue
        route: tuple[str, ...] = tuple(str(pool) for pool in normalised)
        start = _normalise(record.get("start")) if record.get("start") is not None else weth
        if start is None or (not any_start and is_other_start(start)):
            continue
        at_ms = _integer(record.get("at_ms"))
        if use_days:
            if at_ms is None:
                continue
            landed_day = datetime.fromtimestamp(at_ms / 1000, tz=UTC).date().isoformat()
            if landed_day not in labelled_days:
                continue
            label_for_key: str | None = landed_day
        else:
            label_for_key = None

        net = _integer(record.get("net_wei"))
        if net is None:
            raise ValueError(f"Landed record for pools {pools!r} has invalid net_wei")
        ours[(label_for_key, route, start)]["ours_landed"] += 1
        ours[(label_for_key, route, start)]["ours_net_wei"] += net

    keys = set(market) | set(ours)
    rows: list[dict[str, Any]] = []
    for key in keys:
        day_label, pools, start = key
        row: dict[str, Any] = {
            "pools": list(pools),
            "market_usd": market.get(key, 0.0),
            "ours_landed": ours[key]["ours_landed"],
            "ours_net_wei": ours[key]["ours_net_wei"],
        }
        if start != weth:
            row["start"] = start
        if use_days and day_label is not None:
            row["day"] = day_label
        rows.append(row)
    if use_days:
        rows.sort(key=lambda row: (row.get("day", ""), -row["market_usd"], row["pools"], row.get("start", "")))
    else:
        rows.sort(key=lambda row: (-row["market_usd"], row["pools"], row.get("start", "")))
    return rows

def fork_block(rpc: Any, resolver: Any) -> int | None:
    """R41: Denim's first block on Base, found once by time and cached in
    the census's pool metadata (``meta.json``, beside ``_sets``). ``None``
    while the chain's head is before the fork, and nothing is cached."""
    cached = resolver.meta.get("_denim_fork_block")
    if isinstance(cached, int):
        return cached
    head = int(rpc.call("eth_blockNumber", []), 16)
    block = rpc.call("eth_getBlockByNumber", [hex(head), False])
    if not block or int(block["timestamp"], 16) < race.DENIM_TS:
        return None
    first = _first_block_at_or_after(rpc, head, race.DENIM_TS)
    resolver.meta["_denim_fork_block"] = first
    resolver.save()
    return first


def offset_unit(has_flashblocks: bool, lo: int | None, fork: int | None) -> str:
    """R41: the unit a day's offsets count in. ``flashblock`` with a ledger;
    otherwise whole blocks, ``block_200ms`` from the fork block on and
    ``block_2s`` before it. An offset of 0 is the trigger's own ~200 ms unit
    in ``flashblock`` and ``block_200ms`` alike; ``block_2s`` is ten times
    coarser."""
    if has_flashblocks:
        return "flashblock"
    if fork is not None and lo is not None and lo >= fork:
        return "block_200ms"
    return "block_2s"


def _first_block_at_or_after(rpc: Any, head: int, timestamp: int) -> int:
    """The first Base block whose timestamp >= ``timestamp``; ``head + 1``
    when that is beyond the head.

    The search works back from the head: one step of the distance at the
    head's own cadence, doubled until a block before the time is found, then
    halving between the two. It assumes no blocks-per-day constant (Denim
    changed the cadence), and it reads nothing much older than the answer: a
    public endpoint that prunes refuses an old block (2026-11-17: "pruned
    history unavailable" under block 52,000,000), and a search that halves
    from block 0 asks for one on its second read.
    """
    def at(number: int) -> int:
        block = rpc.call("eth_getBlockByNumber", [hex(number), False])
        if not block or "timestamp" not in block:
            raise RuntimeError(f"cannot read timestamp for block {number}")
        return int(block["timestamp"], 16)

    head_time = at(head)
    if head_time < timestamp:
        return head + 1
    # `high` is always a block at or after the time.
    high, low, step = head, 0, 1
    reference = max(head - 1_000, 0)
    elapsed = head_time - at(reference) if reference < head else 0
    if elapsed > 0:
        step = int((head_time - timestamp) * (head - reference) / elapsed * 1.02) + 16
    while high > 0:
        probe = max(high - step, 0)
        if at(probe) < timestamp:
            low = probe + 1
            break
        high, step = probe, step * 2
    while low < high:
        mid = (low + high) // 2
        if at(mid) >= timestamp:
            high = mid
        else:
            low = mid + 1
    return low


def _utc_day_block_range(rpc: Any, day: str) -> tuple[int, int]:
    """Find exact block bounds for a complete UTC day, independent of cadence."""
    day_date = date.fromisoformat(day)
    start = int(datetime.combine(day_date, time.min, tzinfo=UTC).timestamp())
    end = int(datetime.combine(day_date + timedelta(days=1), time.min, tzinfo=UTC).timestamp())
    head = int(rpc.call("eth_blockNumber", []), 16)
    first = _first_block_at_or_after(rpc, head, start)
    stop = _first_block_at_or_after(rpc, head, end)
    if first > head or stop > head:
        raise RuntimeError(f"UTC day {day} is not complete at the current chain head")
    if stop <= first:
        raise RuntimeError(f"no blocks found for UTC day {day}")
    return first, stop - 1


def _route_schema_present(data: Mapping[str, Any]) -> bool:
    arbs = data.get("arbs")
    required = ("pools", "weth_in", "gain", "venues", "hops", "offset", "usd")
    return isinstance(arbs, list) and (not arbs or all(
        isinstance(arb, Mapping) and all(key in arb for key in required)
        for arb in arbs
    ))


def _block_offsets_match(data: Mapping[str, Any]) -> bool:
    """Verify every cached offset is a block delta when no flashblock ledger exists."""
    for arb in data.get("arbs", []):
        trigger = arb.get("trigger")
        offset = arb.get("offset")
        if trigger is None:
            if offset is not None:
                return False
            continue
        if not isinstance(trigger, (list, tuple)) or not trigger:
            return False
        block = _integer(arb.get("block"))
        trigger_block = _integer(trigger[0])
        offset_int = _integer(offset)
        if block is None or trigger_block is None or offset_int != block - trigger_block:
            return False
    return True


def _cache_current(data: Mapping[str, Any], day: str, has_flashblocks: bool, unit: str | None = None) -> bool:
    """Avoid rereading chain history only when cache day/schema/offset semantics match."""
    # R41: a day cached in another era's unit (a 2 s window on a Denim day) is
    # recomputed; one cached before units were recorded is stamped, not reread.
    if unit is not None and data.get("offset_unit", unit) != unit:
        return False
    expected_mode = "flashblock" if has_flashblocks else "block_number"
    if data.get("_targets_cache_schema") == CACHE_SCHEMA_VERSION:
        if data.get("date") != day or not _route_schema_present(data):
            return False
        if data.get("_targets_offset_mode") != expected_mode:
            return False
        return has_flashblocks or _block_offsets_match(data)

    # If another cache writer stamped a mode but the available evidence has
    # changed (for example, the flashblock ledger has disappeared at Denim),
    # do not trust its former offset semantics. Recompute once in the new mode.
    if data.get("_targets_offset_mode") in ("flashblock", "block_number") and data.get("_targets_offset_mode") != expected_mode:
        return False
    if not _route_schema_present(data):
        return False
    if has_flashblocks:
        return True
    return _block_offsets_match(data)


def _load_race_cache(path: Path) -> dict[str, Any] | None:
    if not path.exists():
        return None
    try:
        with gzip.open(path, "rt", encoding="utf-8") as stream:
            result = json.load(stream)
        return result if isinstance(result, dict) else None
    except (OSError, EOFError, json.JSONDecodeError):
        return None


def _atomic_json(path: Path, payload: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + ".tmp")
    try:
        with temporary.open("w", encoding="utf-8") as stream:
            json.dump(payload, stream, separators=(",", ":"), ensure_ascii=True, allow_nan=False)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
        _fsync_directory(path.parent)
    finally:
        try:
            temporary.unlink()
        except FileNotFoundError:
            pass


def write(obj: Mapping[str, Any], path: str | os.PathLike[str]) -> None:
    """Atomically write JSON and reject NaN/Infinity (R36 safety contract)."""
    _atomic_json(Path(path), obj)


def _atomic_gzip_json(path: Path, payload: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + ".tmp")
    try:
        with gzip.open(temporary, "wt", encoding="utf-8") as stream:
            json.dump(payload, stream, separators=(",", ":"), ensure_ascii=True, allow_nan=False)
            stream.write("\n")
        os.replace(temporary, path)
        _fsync_directory(path.parent)
    finally:
        try:
            temporary.unlink()
        except FileNotFoundError:
            pass


def _fsync_directory(path: Path) -> None:
    """Best-effort directory sync so an atomic rename survives a host crash."""
    flags = getattr(os, "O_DIRECTORY", 0) | os.O_RDONLY
    try:
        fd = os.open(path, flags)
    except OSError:
        return
    try:
        os.fsync(fd)
    except OSError:
        pass
    finally:
        os.close(fd)


def _ensure_race_day(day: str, race_dir: Path, var_dir: Path,
                     rpc: Any, resolver: Any, fork: int | None = None) -> dict[str, Any]:
    cache_path = race_dir / f"race-{day}.json.gz"
    flashblocks_path = var_dir / f"flashblocks-{day}.jsonl"
    has_flashblocks = flashblocks_path.is_file() and flashblocks_path.stat().st_size > 0
    cached = _load_race_cache(cache_path)
    unit = None if cached is None else offset_unit(has_flashblocks, _integer(cached.get("lo")), fork)
    if cached is not None and _cache_current(cached, day, has_flashblocks, unit):
        cached["date"] = day
        cached["offset_unit"] = unit
        cached["_targets_cache_schema"] = CACHE_SCHEMA_VERSION
        cached["_targets_offset_mode"] = "flashblock" if has_flashblocks else "block_number"
        _atomic_gzip_json(cache_path, cached)
        return cached

    if has_flashblocks:
        lo, hi = race.day_range(str(var_dir), day)
    else:
        # Denim does not provide the old flashblock ledger. Block timestamps
        # establish exact UTC-day bounds; R36 Task 1 must use block offsets.
        lo, hi = _utc_day_block_range(rpc, day)
    if lo is None or hi is None or hi < lo:
        raise RuntimeError(f"cannot determine valid block range for {day}: {lo}..{hi}")

    print(f"{day}: rebuilding race census for blocks {lo}..{hi} "
          f"({'flashblock ledger' if has_flashblocks else 'block-offset fallback'})", flush=True)
    back = race.back_blocks(lo, fork)
    ledger = race.day_ledger(str(var_dir), lo, hi, back)
    data = race.race_day(rpc, resolver, ledger, lo, hi, back=back)
    if not isinstance(data, dict) or not _route_schema_present(data):
        raise RuntimeError(
            "race census output lacks Task 1 fields ('pools', 'weth_in', 'gain'); "
            "merge and test R36 Task 1 before running Task 2"
        )
    data["date"] = day
    data["offset_unit"] = offset_unit(has_flashblocks, lo, fork)
    data["_targets_cache_schema"] = CACHE_SCHEMA_VERSION
    data["_targets_offset_mode"] = "flashblock" if has_flashblocks else "block_number"
    _atomic_gzip_json(cache_path, data)
    print(f"{day}: cached {len(data.get('arbs', []))} arbitrages", flush=True)
    return data


def _load_landings(path: Path) -> list[dict[str, Any]]:
    if not path.exists():
        return []
    records: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8") as stream:
        for line_number, line in enumerate(stream, 1):
            if not line.strip():
                continue
            try:
                value = json.loads(line)
            except json.JSONDecodeError as exc:
                raise ValueError(f"invalid JSON in {path}:{line_number}: {exc.msg}") from exc
            if isinstance(value, dict) and value.get("kind") == "landed":
                records.append(value)
    return records


def _complete_utc_days(count: int, now: datetime | None = None) -> list[str]:
    if count < 1:
        raise ValueError("days must be >= 1")
    current = (now or datetime.now(UTC)).astimezone(UTC).date()
    # Exclude the current UTC day: partial-day data biases both route ranking
    # and bid-share observations downward.
    return [(current - timedelta(days=delta)).isoformat() for delta in range(count, 0, -1)]


def publish(targets: Mapping[str, Any], out: Path) -> bool:
    """Write fit targets to ``out``. An unfit file goes beside it, as
    ``<stem>.unfit.json``, and never replaces the last good one: the job then
    fails, so its ExecStartPost does not restart the canary into a live boot
    that would refuse it."""
    if targets.get("ok") is True:
        _atomic_json(out, targets)
        return True
    _atomic_json(out.with_name(f"{out.stem}.unfit.json"), targets)
    return False


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Build Armed Lane v2 route targets")
    parser.add_argument("--race", required=True, help="directory holding race-YYYY-MM-DD.json.gz")
    parser.add_argument("--days", type=int, default=7, help="number of complete trailing UTC days (default: 7)")
    parser.add_argument("--top", type=int, default=50, help="maximum number of routes (default: 50)")
    parser.add_argument("--out", required=True, help="destination targets.json file")
    parser.add_argument("--share-out", default=None, help="optional per-day/per-route market-versus-our-landings JSON")
    parser.add_argument("--var", default="/opt/apex/var/apex", help="directory containing flashblock ledgers")
    parser.add_argument("--meta", required=True, help="pool metadata cache used by arb_census.race")
    parser.add_argument("--gaps", default=None, help="legacy R33 gaps path accepted for ops compatibility; not used by the R36 bid model")
    parser.add_argument("--live-ledger", required=True, help="Task 8 armed-live.jsonl path")
    parser.add_argument("--rate", type=float, default=6.0, help="RPC calls per second per endpoint")
    parser.add_argument("--data", default="/opt/apex/data/base", help="the inventory root: which venues are switched on")
    parser.add_argument("--v4-hooks", default=DEFAULT_V4_HOOKS,
                        help="the runtime's v4 hook allowlist (universe.v4_hooks): a hooked v4 pool off it is not loaded")
    parser.add_argument("--triangles", type=int, default=0,
                        help="P1-2: the most valuable three-hop routes to add beside the --top pairs (default: 0). "
                             "Only with armed.sized.executor4 configured: the runtime builds no triangle without it")
    parser.add_argument("--other-starts", type=int, default=0,
                        help="P1-3: the most valuable routes starting in a token other than WETH and USDC to add "
                             "beside the others (default: 0). Only with armed.sized.executor4 configured: the "
                             "runtime builds none without it. Their profit is paid in that token")
    args = parser.parse_args(argv)
    global VENUES
    VENUES = venues_for(Path(args.data))
    # P1-1: the v4 pools the runtime loads; a route through one it refuses
    # gives its place to the next.
    v4 = v4_admission(Path(args.data), Path(args.v4_hooks))
    if not v4:
        print(f"P1-1: no v4 inventory under {args.data}: every v4 route is passed over, as the runtime loads none",
              flush=True)
    elif not Path(args.v4_hooks).is_file():
        print(f"P1-1: no hook allowlist at {args.v4_hooks}: every hooked v4 route is passed over", flush=True)

    def refuse(pool: str) -> str | None:
        return refusal_of(pool, v4)

    if args.days < 1:
        parser.error("--days must be >= 1")
    if args.top < 1:
        parser.error("--top must be >= 1")
    if args.triangles < 0:
        parser.error("--triangles must be >= 0")
    if args.other_starts < 0:
        parser.error("--other-starts must be >= 0")
    if not math.isfinite(args.rate) or args.rate <= 0:
        parser.error("--rate must be finite and > 0")

    race_dir, var_dir, meta_path = Path(args.race), Path(args.var), Path(args.meta)
    race_dir.mkdir(parents=True, exist_ok=True)
    if args.gaps:
        print("R36 targets: --gaps accepted for host-command compatibility; bid calibration uses prio per gas.", flush=True)

    days_to_process = _complete_utc_days(args.days)
    rpc = race.Public(args.rate)
    resolver = race.Resolving(rpc, str(meta_path))
    # R41: Denim's first block, once; None until the chain reaches it.
    fork = fork_block(rpc, resolver)
    days: list[dict[str, Any]] = []
    for day in days_to_process:
        data = _ensure_race_day(day, race_dir, var_dir, rpc, resolver, fork)
        data["date"] = day
        days.append(data)

    # R41.2: the selected routes' cheap winners, read once into each day's
    # cache; the ranking is by value alone, so the second build selects the
    # same routes.
    selected = {(*r["pools"], r["start"])
                for r in build(days, args.top, refuse, args.triangles, args.other_starts)["routes"]}
    for day, data in zip(days_to_process, days):
        read = sample_small(data, selected, rpc)
        # R49: and the pools their triggers were on, where the cache has none.
        pools = fill_trigger_pools(data, selected, rpc)
        if read or pools:
            _atomic_gzip_json(race_dir / f"race-{day}.json.gz", data)
            print(f"{day}: read {read} cheap winners' receipts, {pools} trigger pools", flush=True)
    targets = build(days, args.top, refuse, args.triangles, args.other_starts)
    passed, eligible = targets["skipped"], targets["eligible"]
    if passed["routes"]:
        print(f"P1-1: {passed['routes']} routes the runtime would not load passed over (${passed['usd']:,.0f}): "
              f"{passed['by_reason']}", flush=True)
    chosen = sum(r["usd"] for r in targets["routes"])
    share = chosen / eligible["usd"] if eligible["usd"] > 0 else 0.0
    print(f"P1-1: {len(targets['routes'])} routes hold ${chosen:,.0f} of the ${eligible['usd']:,.0f} the census "
          f"found on {eligible['routes']} eligible routes ({share:.0%})", flush=True)
    if "triangles" in targets:
        t = targets["triangles"]
        print(f"P1-2: {t['routes']} of them three-hop, holding ${t['usd']:,.0f} of the ${t['eligible']['usd']:,.0f} "
              f"the census found on {t['eligible']['routes']} eligible triangles", flush=True)
        if t["unordered_days"]:
            print(f"P1-2: {len(t['unordered_days'])} days cached before the census recorded trade order rank no "
                  f"triangle of their own: {', '.join(t['unordered_days'])}", flush=True)
    if "other_starts" in targets:
        o = targets["other_starts"]
        print(f"P1-3: {o['routes']} of them start in another token, holding ${o['usd']:,.0f} of the "
              f"${o['eligible']['usd']:,.0f} the census found on {o['eligible']['routes']} eligible routes in "
              f"{len(o['by_token'])} tokens", flush=True)
        for token, t in list(o["by_token"].items())[:10]:
            print(f"P1-3: {token}: ${t['usd']:,.0f} on {t['routes']} routes, {t['selected']} selected", flush=True)
    # R38: the armed bid's contest sample, from our own judged fires. It
    # never changes whether the targets publish.
    contest.attach_contest(targets, var_dir, Path(args.live_ledger), days_to_process)
    if "contest" in targets:
        c = targets["contest"]
        print(f"R38 contest: {len(c['rows'])} rows, {c['effective']} effective, fit days {c['fit_days']}, held out "
              f"{c['held_out_day']}; fit_ok={str(c['fit_ok']).lower()} {c['reasons']}", flush=True)
    # Readiness is the file's own ok, never merely successful JSON IO; an
    # unfit file is kept for the operator beside the last good one.
    published = publish(targets, Path(args.out))
    print(f"{'wrote' if published else 'NOT published (unfit)'}: {len(targets['routes'])} routes / "
          f"{len(targets['bids_wei_per_gas'])} bid observations; ok={str(targets['ok']).lower()}", flush=True)

    if args.share_out:
        landings = _load_landings(Path(args.live_ledger))
        comparison = ours_vs_market(days, landings, MAX_HOPS if args.triangles else DEFAULT_MAX_HOPS,
                                    any_start=args.other_starts > 0)
        _atomic_json(Path(args.share_out), comparison)
        print(f"wrote {len(comparison)} per-day/per-route market comparisons to {args.share_out}", flush=True)
    return 0 if published else 1


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, ValueError, OverflowError, gzip.BadGzipFile) as exc:
        print(f"arb_census.targets: {exc}", file=sys.stderr)
        raise SystemExit(1)
