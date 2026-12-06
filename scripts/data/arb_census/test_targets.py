"""R36 Task 2: phase-1 targets, per-gas bid samples, calibration and share report.

Run from scripts/data: python3 -m unittest arb_census.test_targets
"""
import json
import math
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from arb_census import race, targets as T
from arb_census.venues import USDC, WETH


def arb(pools=("pa", "pb"), weth_in="pa", venues=("uniswap_v3", "aerodrome_v2"),
        gain=(WETH,), offset=0, usd=10.0, prio=None, gas=None, hops=2, start_in=None):
    """A race record; `start_in` is left out unless given, as in the caches
    written before R37."""
    out = {"pools": list(pools), "weth_in": weth_in, "venues": list(venues), "gain": list(gain),
           "offset": offset, "usd": usd, "prio": prio, "gas": gas, "hops": hops}
    if start_in is not None:
        out["start_in"] = start_in
    return out


V4_ID = "0x" + "c1" * 32


def tri(route=("pa", "pb", "pc"), logged=None, gain=(WETH,), venues=("uniswap_v3", "aerodrome_v2", "slipstream_5e7b"),
        usd=10.0, offset=0, **kw):
    """P1-2: a three-hop race record: its pools as logged (in trade order
    unless `logged` says otherwise) and the census's trade order, `route`."""
    out = arb(pools=logged or route, weth_in=route[0] if gain == (WETH,) else None, venues=venues, gain=gain,
              offset=offset, usd=usd, hops=3, start_in=route[0], **kw)
    out["route"] = list(route)
    return out



def v4_record(pool_id, currency0=WETH, currency1="0x" + "a1" * 20, fee=3000, hooks="0x" + "0" * 40):
    return {"pool_id": pool_id, "currency0": currency0, "currency1": currency1, "fee": fee,
            "tick_spacing": 60, "hooks": hooks}


class Loadable(unittest.TestCase):
    """P1-1: a route the runtime would not load takes no place among the targets."""

    HOOK = "0xB0b24B89dB0dafbE43C5b40226b63A179f592880"

    def test_the_runtimes_v4_refusals_in_its_order(self):
        allowed = {self.HOOK.lower()}
        native = "0x" + "0" * 40
        self.assertIsNone(T.v4_refusal(v4_record("x"), allowed))
        self.assertIsNone(T.v4_refusal(v4_record("x", hooks=self.HOOK), allowed), "a reviewed hook")
        self.assertIsNone(T.v4_refusal(v4_record("x", currency0=native, currency1=USDC), allowed),
                          "R60: native ETH against any token but WETH")
        self.assertEqual(T.v4_refusal(v4_record("x", currency1=native), allowed), "native currency1")
        self.assertEqual(T.v4_refusal(v4_record("x", currency0=native, currency1=WETH.upper()), allowed),
                         "native ETH against WETH")
        self.assertEqual(T.v4_refusal(v4_record("x", fee=0x800000), allowed), "dynamic fee")
        self.assertEqual(T.v4_refusal(v4_record("x", fee=0x800000, hooks="0x" + "0" * 39 + "4"), allowed),
                         "dynamic fee", "the first reason, as the runtime gives it")
        self.assertEqual(T.v4_refusal(v4_record("x", hooks="0x" + "1" * 40), allowed), "hook returns a delta")
        self.assertEqual(T.v4_refusal(v4_record("x", hooks="0x" + "1" * 36 + "2880"), allowed),
                         "hook not allowlisted", "no delta bit, and not reviewed")

    def test_admission_reads_the_inventory_and_the_hook_list(self):
        ok, dynamic, hooked, unreviewed = ("0x" + c * 64 for c in "abcd")
        with tempfile.TemporaryDirectory() as d:
            data = Path(d) / "base"
            (data / "uniswap_v4").mkdir(parents=True)
            lines = [v4_record(ok.upper().replace("0X", "0x")), v4_record(dynamic, fee=0x800000),
                     v4_record(hooked, hooks=self.HOOK), v4_record(unreviewed, hooks="0x" + "2" * 36 + "2880")]
            (data / "uniswap_v4" / "pools.jsonl").write_text("".join(json.dumps(r) + "\n" for r in lines) + "\n")
            hooks = Path(d) / "hooks.json"
            hooks.write_text(json.dumps({"hooks": [{"address": self.HOOK, "code_hash": "0x" + "00" * 32,
                                                    "name": "h", "reason": "r", "reviewed": "d"}]}))
            v4 = T.v4_admission(data, hooks)
            without_list = T.v4_admission(data, Path(d) / "missing.json")
            nothing = T.v4_admission(Path(d) / "elsewhere", hooks)
        self.assertEqual(v4, {ok: None, dynamic: "dynamic fee", hooked: None, unreviewed: "hook not allowlisted"})
        self.assertEqual(T.refusal_of(ok.upper().replace("0X", "0x"), v4), None)
        self.assertEqual(T.refusal_of("0x" + "e" * 64, v4), "not in the v4 inventory")
        self.assertIsNone(T.refusal_of("pa", v4), "an address: target_pools.py records any our venues hold")
        self.assertIsNone(T.refusal_of("0x" + "f" * 40, {}))
        self.assertEqual(without_list[hooked], "hook not allowlisted", "no list, no hook")
        self.assertEqual(nothing, {}, "no inventory: the runtime loads no v4 pool")
        self.assertEqual(T.refusal_of(ok, nothing), "not in the v4 inventory")

    def test_a_route_the_runtime_refuses_gives_its_place_to_the_next(self):
        refused = "0x" + "d" * 64
        days = [{"arbs": [arb(pools=("pa", refused), venues=("uniswap_v3", "uniswap_v4"), usd=50.0),
                          arb(pools=("pb", "pc"), weth_in="pb", usd=20.0),
                          arb(pools=("pd", "pe"), weth_in="pd", usd=10.0),
                          arb(pools=("pf", "pg"), weth_in="pf", usd=5.0)]}] * 3
        why = {refused: "dynamic fee"}
        out = T.build(days, top=2, refuse=lambda pool: why.get(pool))
        self.assertEqual([r["pools"] for r in out["routes"]], [["pb", "pc"], ["pd", "pe"]])
        self.assertEqual(out["skipped"], {"routes": 1, "usd": 150.0, "by_reason": {"dynamic fee": 1}})
        self.assertTrue(out["ok"])
        # Ranked under the cut, a refused route is not counted: it took no place.
        out = T.build(days, top=1, refuse=lambda pool: "hook not allowlisted" if pool == "pd" else None)
        self.assertEqual([r["pools"] for r in out["routes"]], [["pa", refused]])
        self.assertEqual(out["skipped"]["routes"], 0)

    def test_without_admission_rules_the_file_counts_nothing(self):
        out = T.build([{"arbs": [arb()]}] * 3, top=50)
        self.assertNotIn("skipped", out)

    def test_the_file_says_what_the_census_found_beyond_the_cut(self):
        days = [{"arbs": [arb(pools=("pb", "pc"), weth_in="pb", usd=20.0), arb(pools=("pd", "pe"), weth_in="pd", usd=10.0),
                          arb(pools=("pa", "pb"), offset=1, usd=99.0)]}] * 3
        out = T.build(days, top=1)
        self.assertEqual(out["eligible"], {"routes": 2, "usd": 90.0}, "offset 1 is not eligible")
        self.assertEqual(sum(r["usd"] for r in out["routes"]), 60.0)


class Select(unittest.TestCase):
    def test_only_two_hop_weth_routes_on_our_venues_taken_in_the_trigger_block(self):
        self.assertTrue(T.select(arb()))
        self.assertFalse(T.select(arb(offset=1)))
        self.assertFalse(T.select(arb(venues=("uniswap_v3", "balancer_v2"))))
        self.assertFalse(T.select(arb(gain=("0x" + "33" * 20,))))
        self.assertFalse(T.select(arb(gain=(USDC, WETH))))
        self.assertFalse(T.select(arb(hops=3)))
        self.assertFalse(T.select(arb(weth_in=None)))

    def test_route_keys_are_weth_in_pool_first_and_preserve_direction(self):
        self.assertEqual(T.route_key(arb(pools=("pb", "pa"), weth_in="pa")), ("pa", "pb"))
        self.assertNotEqual(T.route_key(arb(pools=("pa", "pb"), weth_in="pa")),
                            T.route_key(arb(pools=("pa", "pb"), weth_in="pb")))
        self.assertIsNone(T.route_key(arb(pools=("pa", "pa"))))
        self.assertIsNone(T.route_key(arb(pools=("pa", "pb"), weth_in="pc")))


    def test_two_hop_v4_and_usdc_routes_are_selected(self):
        # R37: v4 is one of our venues, and USDC a start token.
        self.assertTrue(T.select(arb(venues=("uniswap_v3", "uniswap_v4"))))
        usdc = arb(pools=("pb", V4_ID), weth_in=None, venues=("uniswap_v4", "uniswap_v3"),
                   gain=(USDC,), start_in=V4_ID)
        self.assertTrue(T.select(usdc))
        self.assertEqual(T.route_key(usdc), (V4_ID, "pb"))
        self.assertEqual(T.route_start(usdc), USDC)
        self.assertEqual(T.route_start(arb()), WETH)

    def test_slipstreams_third_factory_is_selected_only_with_its_inventory(self):
        # R44: the venue's inventory file is its switch on the host; without
        # it the engine cannot load the pool, and a route through it would
        # only take a place among the targets. A day cached before the
        # factory had a name calls it by its address.
        named = arb(venues=("slipstream_9cb2", "uniswap_v3"))
        unnamed = arb(venues=("factory:0x9cb220581b91b0c83223012fe69688b92ad07a76", "uniswap_v4"))
        with tempfile.TemporaryDirectory() as d:
            off = T.venues_for(Path(d))
            self.assertEqual(off, T.VENUES)
            self.assertFalse(T.select(named) or T.select(unnamed))
            hook = Path(d) / "aerodrome_slipstream_hook"
            hook.mkdir()
            (hook / "pools.jsonl").write_text("{}\n")
            on = T.venues_for(Path(d))
        self.addCleanup(setattr, T, "VENUES", T.VENUES)
        T.VENUES = on
        self.assertTrue(T.select(named) and T.select(unnamed))
        self.assertTrue(T.select(arb()), "and every venue it had")
        self.assertFalse(T.select(arb(venues=("slipstream_9cb2", "balancer_v2"))))

    def test_a_usdc_route_without_start_in_is_skipped(self):
        # A cache from before R37: a WETH route falls back to `weth_in`; a
        # USDC route has nothing to fall back to, so it waits, unguessed.
        self.assertTrue(T.select(arb()))
        self.assertEqual(T.route_key(arb()), ("pa", "pb"))
        self.assertFalse(T.select(arb(weth_in=None, gain=(USDC,))))
        self.assertIsNone(T.route_key(arb(weth_in=None, gain=(USDC,))))
        # And a start-in pool that is not one of the route's is no route.
        self.assertIsNone(T.route_key(arb(weth_in=None, gain=(USDC,), start_in="pc")))


class Build(unittest.TestCase):
    def test_route_json_carries_start_and_v4_ids(self):
        usdc = arb(pools=("pb", V4_ID), weth_in=None, venues=("uniswap_v4", "uniswap_v3"),
                   gain=(USDC,), start_in=V4_ID, usd=30.0)
        # A WETH route on the same two pools, the other way round, is
        # another route.
        weth = arb(pools=("pb", V4_ID), weth_in="pb", venues=("uniswap_v4", "uniswap_v3"), usd=5.0)
        out = T.build([{"arbs": [usdc, weth]}] * 3, top=50)
        self.assertEqual([(r["pools"], r["start"], r["usd"]) for r in out["routes"]],
                         [([V4_ID, "pb"], USDC, 90.0), (["pb", V4_ID], WETH, 15.0)])
        self.assertTrue(out["ok"])

    def test_one_pool_order_in_two_start_tokens_is_two_routes(self):
        # WETH into pa, or USDC into pa: opposite trades on a WETH/USDC pair.
        out = T.build([{"arbs": [arb(usd=2.0), arb(weth_in=None, gain=(USDC,), start_in="pa", usd=3.0)]}] * 3)
        self.assertEqual(sorted((r["start"], r["usd"]) for r in out["routes"]), [(WETH, 6.0), (USDC, 9.0)])

    def test_routes_keyed_weth_in_first_whatever_the_log_order(self):
        day = {"eth_usd": 2500.0, "arbs": [
            arb(usd=5.0),
            arb(pools=("pb", "pa"), weth_in="pa", usd=4.0),
            arb(pools=("pc", "pd"), weth_in="pd", usd=20.0),
        ]}
        out = T.build([day] * 3, top=2)
        self.assertEqual([(r["pools"], r["usd"], r["arbs"]) for r in out["routes"]],
                         [(["pd", "pc"], 60.0, 3), (["pa", "pb"], 27.0, 6)])

    def test_bids_are_the_winners_priority_per_gas(self):
        day = {"eth_usd": 2500.0, "arbs": [
            arb(prio=3_000_000, gas=300_000), arb(prio=1_000_000, gas=500_000)
        ]}
        out = T.build([day] * 3, top=50)
        self.assertEqual(out["bids_wei_per_gas"], [1_000_000] * 3 + [3_000_000] * 3)

    def test_bids_come_only_from_routes_selected_for_the_top_k(self):
        day = {"arbs": [arb(pools=("pa", "pb"), weth_in="pa", usd=20.0, prio=9, gas=1),
                        arb(pools=("pc", "pd"), weth_in="pc", usd=10.0, prio=1, gas=1)]}
        out = T.build([day] * 3, top=1)
        self.assertEqual(out["bids_wei_per_gas"], [9, 9, 9])

    def test_a_route_carries_its_own_bids_only_from_twenty(self):
        rows = [arb(prio=10**8, gas=300_000) for _ in range(19)]
        out = T.build([{"eth_usd": 2500.0, "arbs": rows}], top=50)
        self.assertNotIn("bids_wei_per_gas", out["routes"][0])
        rows.append(arb(prio=10**8, gas=300_000))
        out = T.build([{"eth_usd": 2500.0, "arbs": rows}], top=50)
        self.assertEqual(out["routes"][0]["bids_wei_per_gas"], [10**8] * 20)

    def test_unfit_files_say_so(self):
        self.assertFalse(T.build([], top=50)["ok"])
        self.assertFalse(T.build([{"eth_usd": 2500.0, "arbs": [arb()]}] * 2, top=50)["ok"])
        self.assertTrue(T.build([{"eth_usd": 2500.0, "arbs": [arb()]}] * 3, top=50)["ok"])
        self.assertFalse(T.build([{"eth_usd": 2500.0, "arbs": [arb(offset=1)]}] * 3, top=50)["ok"],
                         "a target file with no eligible route is not live-ready")
        with self.assertRaises(ValueError):
            T.write({"x": float("nan")}, os.path.join(tempfile.mkdtemp(), "t.json"))

    def test_an_unfit_file_never_replaces_the_good_one(self):
        out = Path(tempfile.mkdtemp()) / "targets.json"
        good = T.build([{"eth_usd": 2500.0, "arbs": [arb()]}] * 3, top=50)
        self.assertTrue(T.publish(good, out))
        self.assertFalse(T.publish(T.build([], top=50), out), "unfit: the job fails, so the canary is not restarted")
        self.assertTrue(json.loads(out.read_text())["ok"], "the last good targets stay")
        self.assertFalse(json.loads((out.parent / "targets.unfit.json").read_text())["ok"])

    def test_bad_value_cannot_be_marked_live_ready(self):
        days = [{"arbs": [arb(usd=math.nan)]} for _ in range(3)]
        out = T.build(days, top=50)
        self.assertFalse(out["ok"])
        self.assertEqual(out["routes"], [])

    def test_non_finite_bid_inputs_cannot_be_marked_live_ready(self):
        days = [{"arbs": [arb(prio=math.inf, gas=300_000)]} for _ in range(3)]
        self.assertFalse(T.build(days, top=50)["ok"])

    def test_dated_coverage_must_be_three_distinct_days(self):
        day = {"day": "2026-10-23", "arbs": [arb()]}
        self.assertFalse(T.build([day, day, day], top=50)["ok"])
        distinct = [dict(day, day=f"2026-10-{n}") for n in (21, 22, 23)]
        self.assertTrue(T.build(distinct, top=50)["ok"])
        mixed = [distinct[0], distinct[1], {"arbs": [arb()]}]
        self.assertFalse(T.build(mixed, top=50)["ok"])

    def test_calibration_compares_fit_with_last_day_holdout(self):
        rows = T.calibration([1, 2, 3, 4], [1, 1, 5, 5])
        self.assertEqual([r["bid"] for r in rows], [2, 3, 4, 4])
        self.assertEqual((rows[0]["fit"], rows[0]["held_out"]), (0.25, 0.5))

    def test_empty_fit_or_holdout_has_no_calibration_claim(self):
        self.assertEqual(T.calibration([], [1, 2]), [])
        self.assertEqual(T.calibration([1, 2], []), [])

    def test_json_writer_is_atomic_and_finite_only(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "targets.json"
            T.write({"ok": True, "bids_wei_per_gas": [1, 2]}, path)
            self.assertEqual(path.read_text().strip(), '{"ok":true,"bids_wei_per_gas":[1,2]}')
            self.assertFalse(path.with_name("targets.json.tmp").exists())
            with self.assertRaises(ValueError):
                T.write({"x": float("inf")}, path)
            self.assertEqual(path.read_text().strip(), '{"ok":true,"bids_wei_per_gas":[1,2]}')


class Bands(unittest.TestCase):
    """R41.2: winners banded by the gap they took."""

    def test_r36_bids_stay_the_winners_from_a_dollar(self):
        rows = [arb(usd=0.5, prio=5, gas=1)] * 20 + [arb(usd=2.0, prio=9, gas=1)] * 20
        out = T.build([{"eth_usd": 2500.0, "arbs": rows}] * 3, top=50)
        self.assertEqual(out["bids_wei_per_gas"], [9] * 60)
        self.assertEqual(out["routes"][0]["bids_wei_per_gas"], [9] * 60)
        self.assertEqual([r["bid"] for r in out["calibration"]], [9] * 4, "calibrated on the same winners")

    def test_each_band_holds_the_winners_of_its_gaps(self):
        rows = ([arb(usd=0.02, prio=10**6, gas=1)] * 20 + [arb(usd=2.0, prio=2 * 10**9, gas=1)] * 20
                + [arb(usd=5.0, prio=10**9, gas=1)] * 20 + [arb(usd=50.0, prio=10**8, gas=1)] * 5)
        out = T.build([{"eth_usd": 2500.0, "arbs": rows}], top=50)
        self.assertEqual(out["band_edges_wei"], [4 * 10**14, 12 * 10**14, 4 * 10**15])
        self.assertEqual(out["routes"][0]["bands_wei_per_gas"],
                         [[10**6] * 20, [2 * 10**9] * 20, [10**9] * 20, []],
                         "a band under twenty of the route's own is left to its R36 list")

    def test_an_edge_opens_the_band_above_it(self):
        self.assertEqual([T.band(u) for u in (0.0, 0.99, 1.0, 2.99, 3.0, 9.99, 10.0, 1e6)], [0, 0, 1, 1, 2, 2, 3, 3])

    def test_without_an_eth_price_there_are_no_bands(self):
        out = T.build([{"arbs": [arb(usd=2.0, prio=9, gas=1)] * 20}] * 3, top=50)
        self.assertNotIn("band_edges_wei", out)
        self.assertNotIn("bands_wei_per_gas", out["routes"][0])
        self.assertTrue(out["ok"])


class FakeRpc:
    """Blocks at base fee 100; receipts at effectiveGasPrice 100 + the tx's
    number, from 0xff... ; none for a tx in `missing`."""

    def __init__(self, missing=()):
        self.missing, self.receipts = set(missing), []

    def batch(self, calls):
        out = []
        for method, params in calls:
            if method == "eth_getBlockByNumber":
                out.append({"baseFeePerGas": hex(100)})
            else:
                self.receipts.append(params[0])
                tx = params[0]
                out.append(None if tx in self.missing else
                           {"effectiveGasPrice": hex(100 + int(tx, 16)), "gasUsed": hex(200_000), "from": "0xFF", "to": "0xEE"})
        return out


def cheap(tx, **kw):
    out = arb(usd=0.05, **kw)
    out.update(tx=tx, block=7)
    return out


class SampleSmall(unittest.TestCase):
    ROUTE = {("pa", "pb", WETH)}

    def day(self):
        # The three passed over sort first: a sampler that took them would
        # read them before 0x01.
        return {"arbs": [cheap("0x03"), cheap("0x01"), cheap("0x02"),
                         dict(cheap("0x00"), usd=2.0),                       # read by the race census
                         cheap("0x000", offset=1),                           # not a trigger-block winner
                         cheap("0x0000", pools=("pc", "pd"), weth_in="pc")]}  # not a selected route

    def test_the_lowest_hashes_of_each_route_are_read(self):
        day, rpc = self.day(), FakeRpc()
        self.assertEqual(T.sample_small(day, self.ROUTE, rpc, per_route=2), 2)
        self.assertEqual(rpc.receipts, ["0x01", "0x02"])
        by_tx = {a["tx"]: a for a in day["arbs"]}
        self.assertEqual((by_tx["0x01"]["prio"], by_tx["0x01"]["gas"], by_tx["0x01"]["sender"]), (1, 200_000, "0xff"))
        self.assertIsNone(by_tx["0x03"]["prio"])

    def test_a_rerun_reads_only_what_is_left(self):
        day = self.day()
        T.sample_small(day, self.ROUTE, FakeRpc(), per_route=2)
        rpc = FakeRpc()
        self.assertEqual(T.sample_small(day, self.ROUTE, rpc, per_route=2), 0)
        self.assertEqual(rpc.receipts, [])
        self.assertEqual(T.sample_small(day, self.ROUTE, rpc, per_route=3), 1)
        self.assertEqual(rpc.receipts, ["0x03"])

    def test_one_that_does_not_read_is_marked_and_passed_over(self):
        day = self.day()
        self.assertEqual(T.sample_small(day, self.ROUTE, FakeRpc(missing={"0x01"}), per_route=2), 1)
        rpc = FakeRpc()
        self.assertEqual(T.sample_small(day, self.ROUTE, rpc, per_route=2), 1)
        self.assertEqual(rpc.receipts, ["0x03"], "0x01 is not asked for again")

    def test_the_sampled_winners_band_and_leave_r36_alone(self):
        days = []
        for _ in range(3):
            day = {"eth_usd": 2500.0, "arbs": [cheap(f"0x{i:02x}") for i in range(1, 31)]}
            T.sample_small(day, self.ROUTE, FakeRpc(), per_route=10)
            days.append(day)
        out = T.build(days, top=50)
        self.assertEqual(out["bids_wei_per_gas"], [])
        self.assertEqual(out["routes"][0]["bands_wei_per_gas"][0], sorted(list(range(1, 11)) * 3))


class TriggerUsd(unittest.TestCase):
    """R49: a route's value split by the pool its trigger was on: the
    engine's spike tiers wait on the pool that moves first."""

    def test_a_routes_value_is_split_by_its_trigger_pool(self):
        rows = [dict(arb(usd=30.0), trigger_pool="pa"), dict(arb(usd=5.0), trigger_pool="PB"),
                dict(arb(usd=0.5), trigger_pool="pb"),   # under $1: not counted
                arb(usd=7.0)]                             # no trigger pool: not counted
        out = T.build([{"arbs": rows}] * 3, top=50)
        self.assertEqual(out["routes"][0]["trigger_usd"], [90.0, 15.0])
        self.assertEqual(out["routes"][0]["usd"], 127.5, "the route's own value is unchanged")

    def test_a_route_with_no_trigger_pool_has_no_split(self):
        out = T.build([{"arbs": [arb(usd=30.0)]}] * 3, top=50)
        self.assertNotIn("trigger_usd", out["routes"][0])


class FillTriggerPools(unittest.TestCase):
    """R49: the cached days' trigger pools, read once for the selected
    routes' arbitrage of $1 or more."""

    ROUTE = {("pa", "pb", WETH)}

    def test_only_the_selected_routes_valued_triggers_without_a_pool_are_read(self):
        a = dict(arb(usd=5.0), trigger=[7, 1, 3])
        small = dict(arb(usd=0.5), trigger=[7, 1, 3])
        other = dict(arb(usd=5.0, pools=("pc", "pd"), weth_in="pc"), trigger=[7, 1, 3])
        have = dict(arb(usd=5.0), trigger=[7, 1, 3], trigger_pool="pb")
        none = dict(arb(usd=5.0), trigger=None)
        failed = dict(arb(usd=5.0), trigger=[7, 1, 4], trigger_unread=True)
        day = {"arbs": [a, small, other, have, none, failed]}

        def read(rpc, want):
            for w in want:
                w["trigger_pool"] = "pa"
            return list(want)
        with mock.patch.object(race, "read_trigger_pools", side_effect=read) as m:
            self.assertEqual(T.fill_trigger_pools(day, self.ROUTE, object()), 1)
        self.assertEqual(m.call_args[0][1], [a])
        self.assertEqual(a["trigger_pool"], "pa")

    def test_nothing_to_read_asks_nothing(self):
        with mock.patch.object(race, "read_trigger_pools") as m:
            self.assertEqual(T.fill_trigger_pools({"arbs": [arb(usd=5.0)]}, self.ROUTE, object()), 0)
        m.assert_not_called()


class MarketShare(unittest.TestCase):
    def test_our_landings_are_set_against_market_per_route_and_day(self):
        day = {"day": "2026-10-25", "eth_usd": 2500.0,
               "arbs": [arb(usd=10.0), arb(usd=5.0)]}
        landed = [{"kind": "landed", "pools": ["pa", "pb"], "net_wei": "1000", "at_ms": 1792900000000}]
        self.assertEqual(T.ours_vs_market([day], landed), [
            {"day": "2026-10-25", "pools": ["pa", "pb"], "market_usd": 15.0,
             "ours_landed": 1, "ours_net_wei": 1000}
        ])

    def test_landings_on_a_different_day_are_excluded(self):
        day = {"day": "2026-10-25", "arbs": [arb(usd=10.0)]}
        landed = [{"kind": "landed", "pools": ["pa", "pb"], "net_wei": "5000", "at_ms": 1792813600000}]
        row = T.ours_vs_market([day], landed)[0]
        self.assertEqual((row["ours_landed"], row["ours_net_wei"]), (0, 0))

    def test_undated_unit_fixture_can_be_compared_by_route(self):
        self.assertEqual(T.ours_vs_market([], [
            {"kind": "landed", "pools": ["pa", "pb"], "net_wei": "1000"}
        ]), [{"pools": ["pa", "pb"], "market_usd": 0.0,
              "ours_landed": 1, "ours_net_wei": 1000}])


class ThreeHops(unittest.TestCase):
    """P1-2: three-hop routes, in trade order, in a cut of their own and only
    when asked for."""

    def test_a_triangle_is_eligible_only_when_asked_for_and_in_a_known_trade_order(self):
        t = tri(logged=("pc", "pa", "pb"))
        self.assertFalse(T.select(t), "pairs only by default: nothing changes until LeanExecutor4 arms")
        self.assertTrue(T.select(t, 3))
        self.assertEqual(T.route_key(t), ("pa", "pb", "pc"), "trade order, whatever the log order")
        self.assertEqual(T._build_key(t), ("pa", "pb", "pc", WETH))
        self.assertEqual(T._build_key(tri(gain=(USDC,))), ("pa", "pb", "pc", USDC))
        self.assertNotEqual(T.route_key(tri(route=("pc", "pb", "pa"))), T.route_key(t), "the other way round")
        # A day cached before the census recorded trade order: never guessed.
        unordered = tri()
        del unordered["route"]
        self.assertFalse(T.select(unordered, 3))
        self.assertIsNone(T.route_key(unordered))
        # The census found no order (a split, a pool traded twice).
        self.assertFalse(T.select(dict(tri(), route=None), 3))
        # An order of other pools, from another start, naming one twice, or short.
        for route in (["pa", "pb", "pd"], ["pb", "pc", "pa"], ["pa", "pb", "pb"], ["pa", "pb"]):
            self.assertFalse(T.select(dict(tri(), route=route), 3), route)
        # The rest of the rule is the pairs': our venues, a start token, the
        # trigger block, a hop count that is the pools'.
        self.assertFalse(T.select(tri(venues=("uniswap_v3", "aerodrome_v2", "balancer_v2")), 3))
        self.assertFalse(T.select(tri(gain=("0x" + "33" * 20,)), 3))
        self.assertFalse(T.select(tri(offset=1), 3))
        self.assertFalse(T.select(dict(tri(), hops=4), 3))
        # Four hops are never targets, and a pair is selected as before.
        quad = dict(arb(pools=("pa", "pb", "pc", "pd"), hops=4, start_in="pa"), route=["pa", "pb", "pc", "pd"])
        self.assertFalse(T.select(quad, 3) or T.select(quad, 4))
        self.assertTrue(T.select(arb(), 3))
        self.assertEqual(T.route_key(arb()), ("pa", "pb"))

    def test_triangles_take_a_cut_of_their_own_by_value_in_trade_order(self):
        days = [{"eth_usd": 2500.0, "arbs": [
            tri(logged=("pc", "pa", "pb"), usd=20.0),
            tri(usd=5.0),                            # the same route, logged in trade order
            tri(route=("pc", "pb", "pa"), usd=1.0),  # the other way round: another route
            arb(pools=("pd", "pe"), weth_in="pd", usd=10.0),
            arb(pools=("pf", "pg"), weth_in="pf", usd=2.0),
            arb(pools=("ph", "pi"), weth_in="ph", usd=0.5),
        ]}] * 3
        pairs = T.build(days, top=2)
        self.assertEqual([r["pools"] for r in pairs["routes"]], [["pd", "pe"], ["pf", "pg"]])
        self.assertEqual(pairs["eligible"], {"routes": 3, "usd": 37.5})
        self.assertNotIn("triangles", pairs, "the default file is as before")
        out = T.build(days, top=2, triangles=1)
        self.assertEqual([(r["pools"], r["start"], r["usd"], r["arbs"]) for r in out["routes"]],
                         [(["pa", "pb", "pc"], WETH, 75.0, 6), (["pd", "pe"], WETH, 30.0, 3),
                          (["pf", "pg"], WETH, 6.0, 3)], "no pair gives its place to a triangle")
        self.assertEqual(out["eligible"], {"routes": 5, "usd": 115.5})
        self.assertEqual(out["triangles"], {"top": 1, "routes": 1, "usd": 75.0,
                                            "eligible": {"routes": 2, "usd": 78.0}, "unordered_days": []})
        self.assertTrue(out["ok"])
        both = T.build(days, top=1, triangles=5)
        self.assertEqual([r["pools"] for r in both["routes"]], [["pa", "pb", "pc"], ["pd", "pe"], ["pc", "pb", "pa"]])
        for bad in (-1, True, 1.0):
            with self.assertRaises(ValueError):
                T.build(days, triangles=bad)

    def test_a_refused_pool_anywhere_in_a_triangle_passes_it_over(self):
        days = [{"arbs": [tri(usd=50.0), tri(route=("pc", "pb", "pa"), usd=20.0),
                          arb(pools=("pd", "pe"), weth_in="pd", usd=10.0)]}] * 3
        out = T.build(days, top=1, refuse=lambda pool: "dynamic fee" if pool == "px" else None, triangles=1)
        self.assertEqual([r["pools"] for r in out["routes"]], [["pa", "pb", "pc"], ["pd", "pe"]])
        out = T.build(days, top=1, refuse=lambda pool: "dynamic fee" if pool == "pc" else None, triangles=1)
        self.assertEqual([r["pools"] for r in out["routes"]], [["pd", "pe"]])
        self.assertEqual(out["skipped"], {"routes": 2, "usd": 210.0, "by_reason": {"dynamic fee": 2}})
        self.assertEqual(out["triangles"]["routes"], 0)

    def test_a_triangles_value_is_split_by_its_trigger_pool_in_trade_order(self):
        rows = [dict(tri(logged=("pc", "pa", "pb"), usd=30.0), trigger_pool="pc"),
                dict(tri(usd=6.0), trigger_pool="PA"), tri(usd=2.0)]
        out = T.build([{"arbs": rows}] * 3, top=50, triangles=50)
        self.assertEqual(out["routes"][0]["trigger_usd"], [18.0, 0.0, 90.0])

    def test_days_cached_before_trade_order_rank_no_triangle_and_are_named(self):
        old = tri(usd=40.0)
        del old["route"]
        days = [{"date": "2026-12-01", "arbs": [old, arb(usd=1.0)]},
                {"date": "2026-12-02", "arbs": [tri(usd=3.0)]},
                {"date": "2026-12-03", "arbs": [arb(usd=1.0)]}]
        out = T.build(days, top=50, triangles=50)
        self.assertEqual(out["triangles"]["unordered_days"], ["2026-12-01"])
        self.assertEqual([(r["pools"], r["usd"]) for r in out["routes"]], [(["pa", "pb", "pc"], 3.0), (["pa", "pb"], 2.0)])

    def test_the_selected_triangles_winners_and_trigger_pools_are_read(self):
        t = dict(tri(logged=("pc", "pa", "pb"), usd=5.0), trigger=[7, 1, 3])
        out = T.build([{"arbs": [t]}] * 3, top=50, triangles=50)
        # main's selected set, from the file's rows, is the arbitrage's own key.
        selected = {(*r["pools"], r["start"]) for r in out["routes"]}
        self.assertEqual(selected, {T._build_key(t)})
        with mock.patch.object(race, "read_trigger_pools", return_value=[]) as m:
            T.fill_trigger_pools({"arbs": [t]}, selected, object())
        self.assertEqual(m.call_args[0][1], [t])
        cheap = dict(tri(usd=0.5), tx="0x01")
        with mock.patch.object(race, "read_prio", return_value=({}, [])) as m:
            T.sample_small({"arbs": [cheap]}, selected, object())
        self.assertEqual(m.call_args[0][1], [cheap])

    def test_our_landed_triangles_are_set_against_their_market(self):
        day = {"day": "2026-10-25", "arbs": [tri(logged=("pc", "pa", "pb"), usd=10.0), arb(usd=5.0)]}
        landed = [{"kind": "landed", "pools": ["pa", "pb", "pc"], "net_wei": "1000", "at_ms": 1792900000000},
                  {"kind": "landed", "pools": ["pa", "pb"], "net_wei": "7", "at_ms": 1792900000000}]
        pair = {"day": "2026-10-25", "pools": ["pa", "pb"], "market_usd": 5.0, "ours_landed": 1, "ours_net_wei": 7}
        self.assertEqual(T.ours_vs_market([day], landed), [pair], "pairs only by default")
        self.assertEqual(T.ours_vs_market([day], landed, 3), [
            {"day": "2026-10-25", "pools": ["pa", "pb", "pc"], "market_usd": 10.0, "ours_landed": 1,
             "ours_net_wei": 1000},
            pair])

    def test_the_command_refuses_a_negative_triangle_cut(self):
        argv = ["--race", "r", "--out", "o", "--meta", "m", "--live-ledger", "l", "--triangles", "-1"]
        with mock.patch("sys.stderr"), mock.patch("sys.stdout"), mock.patch.object(T, "VENUES", T.VENUES), \
                self.assertRaises(SystemExit) as refused:
            T.main(argv)
        self.assertEqual(refused.exception.code, 2, "the parser's refusal, before any RPC")


CB = "0x" + "cb" * 20
DT = "0x" + "d7" * 20


def other(pools=("pa", "pb"), start_in="pa", token=CB, usd=10.0, **kw):
    """P1-3: a pair that starts in, and gains, a token other than WETH and USDC."""
    return arb(pools=pools, weth_in=None, gain=(token,), start_in=start_in, usd=usd, **kw)


class OtherStarts(unittest.TestCase):
    """P1-3: routes in a start token other than WETH and USDC, armed only on
    LeanExecutor4, in a cut of their own."""

    def test_another_start_token_is_selected_only_when_asked_for(self):
        self.assertTrue(T.is_other_start(CB))
        self.assertFalse(T.is_other_start(WETH) or T.is_other_start(USDC) or T.is_other_start(None))
        self.assertFalse(T.select(other()), "WETH and USDC only by default, as before")
        self.assertTrue(T.select(other(), any_start=True))
        self.assertTrue(T.select(arb(), any_start=True) and T.select(other(token=USDC), any_start=True))
        two = dict(other(), gain=[CB, WETH])
        self.assertFalse(T.select(two, any_start=True), "one gain token, the start")
        self.assertFalse(T.select(arb(gain=(CB,)), any_start=True),
                         "a cache from before R37 names no start-in pool: a route in another token is never guessed")
        self.assertFalse(T.select(other(offset=1), any_start=True))
        self.assertEqual(T._build_key(other()), ("pa", "pb", CB))

    def test_other_starts_take_a_cut_of_their_own(self):
        days = [{"eth_usd": 2500.0, "arbs": [
            other(usd=50.0),
            other(pools=("pc", "pd"), start_in="pc", token=DT, usd=20.0),
            other(pools=("pe", "pf"), start_in="pe", usd=1.0),
            arb(pools=("pg", "ph"), weth_in="pg", usd=10.0),
            arb(pools=("pi", "pj"), weth_in=None, gain=(USDC,), start_in="pi", usd=5.0),
        ]}] * 3
        plain = T.build(days, top=1)
        self.assertEqual([(r["pools"], r["start"]) for r in plain["routes"]], [(["pg", "ph"], WETH)])
        self.assertEqual(plain["eligible"], {"routes": 2, "usd": 45.0})
        self.assertNotIn("other_starts", plain, "the default file is as before")
        out = T.build(days, top=1, other_starts=1)
        self.assertEqual([(r["pools"], r["start"], r["usd"]) for r in out["routes"]],
                         [(["pa", "pb"], CB, 150.0), (["pg", "ph"], WETH, 30.0)],
                         "the most valuable route of all takes no WETH or USDC route's place")
        self.assertEqual(out["eligible"], {"routes": 5, "usd": 258.0})
        self.assertEqual(out["other_starts"], {
            "top": 1, "routes": 1, "usd": 150.0, "eligible": {"routes": 3, "usd": 213.0},
            "by_token": {CB: {"routes": 2, "usd": 153.0, "selected": 1}, DT: {"routes": 1, "usd": 60.0, "selected": 0}}})
        self.assertEqual(list(out["other_starts"]["by_token"]), [CB, DT], "the most valuable token first")
        self.assertTrue(out["ok"])
        every = T.build(days, top=5, other_starts=5)
        self.assertEqual([(r["pools"], r["start"]) for r in every["routes"]],
                         [(["pa", "pb"], CB), (["pc", "pd"], DT), (["pg", "ph"], WETH), (["pi", "pj"], USDC),
                          (["pe", "pf"], CB)])
        self.assertEqual(every["other_starts"]["by_token"][CB]["selected"], 2)
        for bad in (-1, True, 1.0):
            with self.assertRaises(ValueError):
                T.build(days, other_starts=bad)

    def test_a_triangle_in_another_token_needs_both_cuts_and_is_counted_once(self):
        days = [{"arbs": [tri(gain=(CB,), usd=40.0), tri(route=("px", "py", "pz"), usd=4.0),
                          other(pools=("pd", "pe"), start_in="pd", usd=1.0),
                          arb(pools=("pf", "pg"), weth_in="pf", usd=2.0)]}] * 3
        pairs = T.build(days, top=5, other_starts=5)
        self.assertEqual([(r["pools"], r["start"]) for r in pairs["routes"]], [(["pf", "pg"], WETH), (["pd", "pe"], CB)])
        both = T.build(days, top=5, triangles=5, other_starts=5)
        self.assertEqual([(r["pools"], r["start"]) for r in both["routes"]],
                         [(["pa", "pb", "pc"], CB), (["px", "py", "pz"], WETH), (["pf", "pg"], WETH), (["pd", "pe"], CB)])
        self.assertEqual((both["triangles"]["routes"], both["triangles"]["eligible"]), (1, {"routes": 1, "usd": 12.0}),
                         "the triangle in cbBTC is the other starts' cut, not the triangles'")
        self.assertEqual((both["other_starts"]["routes"], both["other_starts"]["usd"]), (2, 123.0))
        one = T.build(days, top=5, triangles=5, other_starts=1)
        self.assertEqual([r["start"] for r in one["routes"]], [CB, WETH, WETH], "its cut, whatever its length")

    def test_a_refused_pool_passes_a_route_in_another_token_over(self):
        days = [{"arbs": [other(usd=9.0), other(pools=("pc", "pd"), start_in="pc", usd=3.0)]}] * 3
        out = T.build(days, top=1, refuse=lambda pool: "dynamic fee" if pool == "pb" else None, other_starts=1)
        self.assertEqual([r["pools"] for r in out["routes"]], [["pc", "pd"]])
        self.assertEqual(out["skipped"], {"routes": 1, "usd": 27.0, "by_reason": {"dynamic fee": 1}})

    def test_a_route_is_its_pools_and_its_start_token_in_the_share_report(self):
        day = {"day": "2026-10-25", "arbs": [
            other(usd=10.0),                                           # cbBTC into pa
            arb(usd=4.0),                                              # WETH into pa: the opposite trade
            arb(weth_in=None, gain=(USDC,), start_in="pa", usd=2.0),   # before P1-3, one row with WETH's
        ]}
        at = 1792900000000
        landed = [{"kind": "landed", "pools": ["pa", "pb"], "start": CB.upper().replace("0X", "0x"),
                   "net_wei": "70", "at_ms": at},
                  {"kind": "landed", "pools": ["pa", "pb"], "net_wei": "5", "at_ms": at}]
        weth = {"day": "2026-10-25", "pools": ["pa", "pb"], "market_usd": 4.0, "ours_landed": 1, "ours_net_wei": 5}
        usdc = {"day": "2026-10-25", "pools": ["pa", "pb"], "start": USDC, "market_usd": 2.0, "ours_landed": 0,
                "ours_net_wei": 0}
        cb = {"day": "2026-10-25", "pools": ["pa", "pb"], "start": CB, "market_usd": 10.0, "ours_landed": 1,
              "ours_net_wei": 70}
        self.assertEqual(T.ours_vs_market([day], landed), [weth, usdc], "WETH and USDC only by default, both sides")
        self.assertEqual(T.ours_vs_market([day], landed, any_start=True), [cb, weth, usdc])

    def test_the_command_refuses_a_negative_cut(self):
        argv = ["--race", "r", "--out", "o", "--meta", "m", "--live-ledger", "l", "--other-starts", "-1"]
        with mock.patch("sys.stderr"), mock.patch("sys.stdout"), mock.patch.object(T, "VENUES", T.VENUES), \
                self.assertRaises(SystemExit) as refused:
            T.main(argv)
        self.assertEqual(refused.exception.code, 2, "the parser's refusal, before any RPC")


class UtcBlockRange(unittest.TestCase):
    def test_block_range_uses_timestamps_not_fixed_blocks_per_day(self):
        class FakeRpc:
            def call(self, method, params):
                if method == "eth_blockNumber":
                    return hex(5)
                block_number = int(params[0], 16)
                return {"timestamp": hex(block_number * 86_400)}

        self.assertEqual(T._utc_day_block_range(FakeRpc(), "1970-01-01"), (0, 0))

    def test_a_days_first_block_is_found_without_reading_old_history(self):
        # 2026-11-17: a public endpoint began refusing blocks under 52,000,000
        # ("pruned history unavailable"), and a search that halves from block 0
        # asks for block 43.8M on its second read: the daily census died there.
        # A day's bounds are days back, so the search works back from the head.
        class Pruned:
            HEAD, FLOOR, FORK, FORK_TS = 58_400_000, 52_000_000, 57_000_000, 1_793_901_600

            def __init__(self):
                self.asked = []

            def ts(self, n):
                # 200 ms blocks from the fork on (five to a second), 2 s before it.
                return self.FORK_TS + (n - self.FORK) // 5 if n >= self.FORK else self.FORK_TS - (self.FORK - n) * 2

            def call(self, method, params):
                assert method == "eth_getBlockByNumber"
                n = int(params[0], 16)
                self.asked.append(n)
                if n < self.FLOOR:
                    raise RuntimeError(f"pruned history unavailable: requested {n}, earliest available {self.FLOOR}")
                return {"timestamp": hex(self.ts(n))}

        def first(rpc, t):
            lo, hi = 0, rpc.HEAD + 1
            while lo < hi:
                mid = (lo + hi) // 2
                lo, hi = (lo, mid) if rpc.ts(mid) >= t else (mid + 1, hi)
            return lo

        for back_s in (1, 3_600, 86_400, 2 * 86_400, 6 * 86_400, 12 * 86_400):
            rpc = Pruned()
            t = rpc.ts(rpc.HEAD) - back_s
            self.assertEqual(T._first_block_at_or_after(rpc, rpc.HEAD, t), first(rpc, t), back_s)
            self.assertGreaterEqual(min(rpc.asked), rpc.FLOOR, back_s)
            self.assertLess(len(rpc.asked), 60, back_s)
        # Beyond the head, and the head's own second.
        rpc = Pruned()
        self.assertEqual(T._first_block_at_or_after(rpc, rpc.HEAD, rpc.ts(rpc.HEAD) + 1), rpc.HEAD + 1)
        self.assertEqual(T._first_block_at_or_after(rpc, rpc.HEAD, rpc.ts(rpc.HEAD)), first(rpc, rpc.ts(rpc.HEAD)))
        # A time before the chain began: block 0, as before.
        class Young(Pruned):
            HEAD, FLOOR, FORK = 1_000, 0, 0
        rpc = Young()
        self.assertEqual(T._first_block_at_or_after(rpc, rpc.HEAD, rpc.FORK_TS - 10), 0)

    def test_cache_is_rebuilt_when_offsets_are_not_block_deltas(self):
        data = {"arbs": [{"pools": ["pa", "pb"], "weth_in": "pa", "gain": [WETH],
                          "venues": ["uniswap_v3"], "hops": 2, "offset": 0,
                          "trigger": [100, 0], "block": 103, "usd": 1.0}]}
        self.assertFalse(T._cache_current(data, "2026-10-23", has_flashblocks=False))
        data["arbs"][0]["offset"] = 3
        self.assertTrue(T._cache_current(data, "2026-10-23", has_flashblocks=False))

    def test_versioned_cache_still_checks_block_offset_semantics(self):
        data = {"date": "2026-10-23", "_targets_cache_schema": T.CACHE_SCHEMA_VERSION,
                "_targets_offset_mode": "block_number",
                "arbs": [{"pools": ["pa", "pb"], "weth_in": "pa", "gain": [WETH],
                          "venues": ["uniswap_v3"], "hops": 2, "offset": 0,
                          "trigger": [100, 0], "block": 103, "usd": 1.0}]}
        self.assertFalse(T._cache_current(data, "2026-10-23", has_flashblocks=False))
        data["arbs"][0]["offset"] = 3
        self.assertTrue(T._cache_current(data, "2026-10-23", has_flashblocks=False))
        self.assertFalse(T._cache_current(data, "2026-10-24", has_flashblocks=False))



class Denim(unittest.TestCase):
    """R41: the fork block, found once by time; and each day's offset unit."""

    class Chain:
        """Blocks 0..head, block n stamped ``first_ts + n``; counts its calls."""

        def __init__(self, head, first_ts):
            self.head, self.first_ts, self.calls = head, first_ts, 0

        def call(self, method, params):
            self.calls += 1
            if method == "eth_blockNumber":
                return hex(self.head)
            return {"timestamp": hex(self.first_ts + int(params[0], 16))}

    class Meta:
        def __init__(self):
            self.meta, self.saves = {}, 0

        def save(self):
            self.saves += 1

    def test_fork_block_is_found_once_and_cached(self):
        chain, resolver = self.Chain(200, T.race.DENIM_TS - 100), self.Meta()
        self.assertEqual(T.fork_block(chain, resolver), 100)
        self.assertEqual((resolver.meta["_denim_fork_block"], resolver.saves), (100, 1))
        chain.calls = 0
        self.assertEqual(T.fork_block(chain, resolver), 100)
        self.assertEqual(chain.calls, 0, "read from the cache")

    def test_fork_block_is_none_before_the_fork(self):
        chain, resolver = self.Chain(200, T.race.DENIM_TS - 1_000), self.Meta()
        self.assertIsNone(T.fork_block(chain, resolver))
        self.assertEqual((resolver.meta, resolver.saves), ({}, 0), "nothing cached")

    def test_offset_unit_by_day(self):
        self.assertEqual(T.offset_unit(True, 5, 10), "flashblock")
        self.assertEqual(T.offset_unit(False, 10, 10), "block_200ms")
        self.assertEqual(T.offset_unit(False, 9, 10), "block_2s")
        self.assertEqual(T.offset_unit(False, 50, None), "block_2s")

    def test_a_cached_day_gains_its_unit_without_a_rebuild(self):
        class NoChain:
            def call(self, method, params):
                raise AssertionError(f"rebuilt: {method}")

        with tempfile.TemporaryDirectory() as tmp:
            race_dir, var_dir = Path(tmp) / "race", Path(tmp) / "var"
            race_dir.mkdir()
            var_dir.mkdir()
            (var_dir / "flashblocks-2026-10-30.jsonl").write_text('{"block": 1}\n')
            cached = {"date": "2026-10-30", "_targets_cache_schema": T.CACHE_SCHEMA_VERSION,
                      "_targets_offset_mode": "flashblock", "arbs": []}
            T._atomic_gzip_json(race_dir / "race-2026-10-30.json.gz", cached)
            data = T._ensure_race_day("2026-10-30", race_dir, var_dir, NoChain(), None, fork=None)
            self.assertEqual(data["offset_unit"], "flashblock")

    def test_a_cached_day_in_another_unit_is_rebuilt(self):
        data = {"date": "2026-11-06", "_targets_cache_schema": T.CACHE_SCHEMA_VERSION,
                "_targets_offset_mode": "block_number", "offset_unit": "block_2s", "lo": 100, "arbs": []}
        self.assertTrue(T._cache_current(data, "2026-11-06", has_flashblocks=False))
        self.assertFalse(T._cache_current(data, "2026-11-06", has_flashblocks=False, unit="block_200ms"))
        self.assertTrue(T._cache_current(data, "2026-11-06", has_flashblocks=False, unit="block_2s"))


if __name__ == "__main__":
    unittest.main()
