"""R34: when the arbitrage on a venue is taken -- the trigger inferred
behind each arbitrage, the flashblocks between them, and what our landings
would have kept.

Run from scripts/data: python3 -m unittest arb_census.test_race
"""
import unittest
from unittest import mock

from arb_census import race
from arb_census.venues import Leg, WETH

T = "0x" + "33" * 20          # sorts below WETH: the flow token of a T/WETH pool
U = "0x" + "77" * 20


def leg(pool, t_delta, tx="0xh"):
    """A pool's side of a T/WETH trade: + it took T."""
    return Leg(tx, 1, "v", pool, {T: t_delta, WETH: -t_delta})


class Trigger(unittest.TestCase):
    """The trigger: on one of the arbitrage's pools, counting back from it,
    where the net flow against the arbitrage's leg reached half of what that
    leg moved; the latest such point over its pools."""

    def test_net_flow_against_the_leg_is_counted_back_to_half_of_it(self):
        # The arbitrage sells 100 T into p. Before it: someone bought 30 T,
        # someone sold 10, someone bought 40. Back from the arbitrage: 40, 30
        # net of the 10, then 60 >= 50 at the first.
        history = {"p": [((1, 0, 0), leg("p", -30)), ((1, 1, 0), leg("p", 10)), ((1, 2, 0), leg("p", -40))]}
        self.assertEqual(race.trigger(history, [leg("p", 100)]), (1, 0, 0))
        self.assertEqual(race.trigger(history, [leg("p", 80)]), (1, 2, 0), "40 is half of 80")

    def test_the_latest_of_its_pools_is_the_trigger(self):
        history = {"p": [((1, 0, 0), leg("p", -60))], "q": [((1, 5, 0), leg("q", 70))]}
        self.assertEqual(race.trigger(history, [leg("p", 100), leg("q", -100)]), (1, 5, 0))

    def test_the_trigger_names_its_pool(self):
        # R49: which of the arbitrage's pools the trigger was on.
        history = {"p": [((1, 0, 0), leg("p", -60))], "q": [((1, 5, 0), leg("q", 70))]}
        self.assertEqual(race.trigger_of(history, [leg("p", 100), leg("q", -100)]), ((1, 5, 0), "q"))
        self.assertEqual(race.trigger_of({"p": history["p"]}, [leg("p", 100), leg("q", -100)]), ((1, 0, 0), "p"))
        self.assertIsNone(race.trigger_of({}, [leg("p", 100)]))

    def test_no_trigger_when_the_flow_never_reached_half(self):
        history = {"p": [((1, 0, 0), leg("p", -20)), ((1, 1, 0), leg("p", -20))]}
        self.assertIsNone(race.trigger(history, [leg("p", 100)]))
        self.assertIsNone(race.trigger({}, [leg("p", 100)]))

    def test_a_leg_of_more_than_two_tokens_says_nothing(self):
        three = Leg("0xh", 1, "v", "p", {T: 5, U: -1, WETH: -4})
        self.assertIsNone(race.flow(three))
        self.assertEqual(race.flow(leg("p", -7)), (T, -7))


class TriggerPools(unittest.TestCase):
    """R49: a cached day's triggers given their pools, from the log at each
    trigger's position in its transaction's receipt."""

    V4_ID = "0x" + "c1" * 32

    class Rpc:
        """Block 7's transaction 2 logs a swap on 0xpp at 5, on 0xqq at 4 and
        a v4 swap at 8; block 9's transaction 9 does not read."""

        def __init__(self):
            self.asked = []

        def batch(self, calls):
            out = []
            for method, params in calls:
                self.asked.append((method, tuple(params)))
                if method == "eth_getTransactionByBlockNumberAndIndex":
                    out.append(None if params == [hex(9), hex(9)] else {"hash": "0xt7"})
                else:
                    out.append({"logs": [
                        {"logIndex": hex(4), "address": "0xQQ", "topics": ["0x" + "ab" * 32]},
                        {"logIndex": hex(5), "address": "0xPP", "topics": ["0x" + "ab" * 32]},
                        {"logIndex": hex(8), "address": race.V.POOL_MANAGER, "topics": [race.V.UNI_V4, TriggerPools.V4_ID]}]})
            return out

    def test_the_log_at_the_trigger_names_its_pool(self):
        a = {"pools": ["0xpp", "0xqq"], "trigger": [7, 2, 5]}
        b = {"pools": ["0xpp", "0xqq"], "trigger": [7, 2, 4]}
        v4 = {"pools": [self.V4_ID, "0xpp"], "trigger": [7, 2, 8]}
        rpc = self.Rpc()
        self.assertEqual(len(race.read_trigger_pools(rpc, [a, b, v4])), 3)
        self.assertEqual((a["trigger_pool"], b["trigger_pool"], v4["trigger_pool"]), ("0xpp", "0xqq", self.V4_ID))
        self.assertEqual(sum(1 for m, _ in rpc.asked if m == "eth_getTransactionReceipt"), 1, "one receipt a transaction")

    def test_a_trigger_that_does_not_read_is_marked(self):
        gone = {"pools": ["0xpp", "0xqq"], "trigger": [9, 9, 1]}       # its transaction does not read
        no_log = {"pools": ["0xpp", "0xqq"], "trigger": [7, 2, 6]}     # no log at that position
        elsewhere = {"pools": ["0xpp", "0xrr"], "trigger": [7, 2, 4]}  # a log on a pool not the arbitrage's
        self.assertEqual(race.read_trigger_pools(self.Rpc(), [gone, no_log, elsewhere]), [])
        for x in (gone, no_log, elsewhere):
            self.assertNotIn("trigger_pool", x)
            self.assertTrue(x["trigger_unread"])


class Route(unittest.TestCase):
    """R36: each arbitrage's route, keyed WETH-in pool first downstream."""

    def test_the_weth_in_pool_is_the_one_that_took_weth(self):
        a = Leg("0xh", 1, "uniswap_v3", "pa", {WETH: 100, T: -50})
        b = Leg("0xh", 1, "slipstream_5e7b", "pb", {T: 50, WETH: -103})
        self.assertEqual(race.route_of([b, a]), ("pa", ["pb", "pa"], [WETH], "pa"))

    def test_no_weth_in_without_exactly_one_pool_taking_weth(self):
        a = Leg("0xh", 1, "v", "pa", {U: 100, T: -50})
        b = Leg("0xh", 1, "v", "pb", {T: 50, U: -103})
        self.assertEqual(race.route_of([a, b])[0], None)

    def test_route_of_names_the_pool_that_took_the_gain_token(self):
        # R37: USDC into a v4 pool (keyed by its ID), T out; T into a v3
        # pool, more USDC out. The start-in pool is the one that took USDC.
        v4 = "0x" + "c1" * 32
        a = Leg("0xh", 1, "uniswap_v4", v4, {U: 1_000, T: -50})
        b = Leg("0xh", 1, "uniswap_v3", "pb", {T: 50, U: -1_003})
        self.assertEqual(race.route_of([b, a]), (None, ["pb", v4], [U], v4))
        # Two gain tokens, or two pools taking the one: no start-in pool.
        c = Leg("0xh", 1, "uniswap_v3", "pc", {T: 50, U: -1_003, WETH: -1})
        self.assertIsNone(race.route_of([a, c])[3])
        d = Leg("0xh", 1, "uniswap_v3", "pd", {U: 10, T: -1})
        e = Leg("0xh", 1, "uniswap_v3", "pe", {T: 51, U: -1_013})
        self.assertIsNone(race.route_of([a, d, e])[3])


class TradeOrder(unittest.TestCase):
    """P1-2: a longer route's pools in the order they traded."""

    S, X, Y = WETH, T, U

    def legs(self):
        a = Leg("0xh", 1, "uniswap_v3", "pa", {self.S: 100, self.X: -50})
        b = Leg("0xh", 1, "aerodrome_v2", "pb", {self.X: 50, self.Y: -20})
        c = Leg("0xh", 1, "slipstream_5e7b", "pc", {self.Y: 20, self.S: -103})
        return a, b, c

    def test_a_triangle_logged_out_of_order_is_put_in_trade_order(self):
        a, b, c = self.legs()
        self.assertEqual(race.trade_order([c, a, b], self.S), ["pa", "pb", "pc"])
        self.assertEqual(race.trade_order([b, c, a], self.S), ["pa", "pb", "pc"])
        # A pair, too, for the record: its start-in pool and the other.
        x = Leg("0xh", 1, "v", "px", {self.X: 50, self.S: -103})
        self.assertEqual(race.trade_order([x, a], self.S), ["pa", "px"])

    def test_legs_that_do_not_chain_back_to_the_start_have_no_order(self):
        a, b, c = self.legs()
        # Two legs take the same token: a split, not a route.
        split = Leg("0xh", 1, "v", "pd", {self.X: 1, self.Y: -1})
        self.assertIsNone(race.trade_order([a, b, split, c], self.S))
        # A pool traded twice.
        again = Leg("0xh", 1, "v", "pa", {self.Y: 20, self.S: -103})
        self.assertIsNone(race.trade_order([a, b, again], self.S))
        # A leg paying out two tokens.
        two = Leg("0xh", 1, "v", "pc", {self.Y: 20, self.S: -103, U: -1})
        self.assertIsNone(race.trade_order([a, b, two], self.S))
        # Ends in a token other than the start's.
        self.assertIsNone(race.trade_order([a, b], self.S))
        # Starts in a token no leg takes.
        self.assertIsNone(race.trade_order([a, b, c], "0x" + "99" * 20))

    def test_a_days_record_of_three_legs_or_more_carries_its_trade_order(self):
        a, b, c = self.legs()
        pair = (Leg("0xp", 1, "uniswap_v3", "pa", {self.S: 100, self.X: -50}),
                Leg("0xp", 1, "aerodrome_v2", "pb", {self.X: 50, self.S: -103}))
        by_index = {0: c, 1: a, 2: b, 3: pair[1], 4: pair[0]}

        def log(index, tx):
            return {"topics": ["0xswap"], "blockNumber": "0x5", "transactionIndex": hex(1 if tx == "0xh" else 2),
                    "logIndex": hex(index), "transactionHash": tx, "address": "0x" + "ab" * 20}

        logs = [log(0, "0xh"), log(1, "0xh"), log(2, "0xh"), log(3, "0xp"), log(4, "0xp")]
        rpc = mock.Mock()
        rpc.call.return_value = logs
        resolver = mock.Mock(meta={}, failed=())
        ledger = mock.Mock(by_block={})
        ledger.locate.return_value = None
        with mock.patch.object(race.V, "decode", lambda l, meta: by_index[int(l["logIndex"], 16)]), \
                mock.patch.object(race.V, "pool_key", lambda l: None), \
                mock.patch.object(race, "_prices", lambda rpc, legs: ({}, {})), \
                mock.patch.object(race, "_usd", lambda change, usd, dec: (5.0, None)), \
                mock.patch.object(race, "read_prio", lambda rpc, want: ({}, [])):
            day = race._race_day(rpc, resolver, ledger, 5, 5, lambda *a, **k: None)
        by_tx = {x["tx"]: x for x in day["arbs"]}
        self.assertEqual(by_tx["0xh"]["pools"], ["pc", "pa", "pb"], "log order, as before")
        self.assertEqual(by_tx["0xh"]["route"], ["pa", "pb", "pc"])
        self.assertEqual(by_tx["0xh"]["start_in"], "pa")
        self.assertNotIn("route", by_tx["0xp"], "a pair's is its start-in pool and the other")


class Denim(unittest.TestCase):
    def test_without_a_flashblock_ledger_the_offset_is_counted_in_blocks(self):
        self.assertEqual(race.block_offset(500, 500), 0)
        self.assertEqual(race.block_offset(502, 500), 2)


class Landing(unittest.TestCase):
    def test_our_landings_are_r33s(self):
        gaps = [{"landing_offsets": [1, 2, 2, None]}, {"landing_offsets": [2]}]
        self.assertEqual(race.landing_distribution(gaps), {1: 0.25, 2: 0.75})


class Captured(unittest.TestCase):
    """What our landing would have kept of an arbitrage taken `offset`
    flashblocks after its trigger: all of it landing earlier, what is left
    after outbidding it landing in its flashblock, nothing later."""
    LAND = {1: 0.25, 2: 0.5, 3: 0.25}

    def test_earlier_wins_level_is_a_contest_later_loses(self):
        # $10 taken; our gas $0.02; its bid 1 gwei on our 350k gas at $3,000 is $1.05.
        kept = race.captured(10.0, 0.02, 10**9, 2, self.LAND, eth_usd=3000.0, gas=350_000)
        self.assertAlmostEqual(kept, 0.25 * 9.98 + 0.5 * (9.98 - (10**9 + 1) * 350_000 / 1e18 * 3000))

    def test_taken_in_its_trigger_flashblock_is_never_ours(self):
        self.assertEqual(race.captured(10.0, 0.02, 0, 0, self.LAND, eth_usd=3000.0), 0.0)

    def test_a_contest_that_costs_more_than_it_pays_is_not_entered(self):
        self.assertAlmostEqual(race.captured(1.0, 0.02, 10**10, 1, self.LAND, eth_usd=3000.0), 0.0)

    def test_an_arbitrage_worth_less_than_our_gas_is_nothing(self):
        self.assertEqual(race.captured(0.01, 0.02, 0, 3, self.LAND, eth_usd=3000.0), 0.0)

    def test_without_a_trigger_there_is_no_timing(self):
        self.assertIsNone(race.captured(10.0, 0.02, 0, None, self.LAND, eth_usd=3000.0))


class Endpoints(unittest.TestCase):
    def test_only_a_transport_failure_or_a_limit_moves_to_the_next_endpoint(self):
        self.assertTrue(race.transient("transport failed: HTTPError"))
        self.assertTrue(race.transient("Rate limit exceeded"))
        self.assertTrue(race.transient("request timeout"))
        self.assertFalse(race.transient("execution reverted"), "the same on every endpoint")
        self.assertFalse(race.transient("invalid opcode"))


class Fake:
    """An endpoint that answers its name, or fails as a spent free tier does."""

    def __init__(self, name, calls, fail=False):
        self.name, self.calls, self.fail = name, calls, fail

    def call(self, method, params):
        self.calls.append(self.name)
        if self.fail:
            raise race.RpcError("You've reached the usage limit for your current plan")
        return self.name


class Bench(unittest.TestCase):
    """R36: 32 h of census spent two of three free tiers, and every other call
    still started on a spent one and paid its retries: a crawl."""

    def test_an_endpoint_that_failed_sits_out_its_cool_down(self):
        calls, clock = [], [1000.0]
        dead, live = Fake("dead", calls, fail=True), Fake("live", calls)
        with mock.patch.object(race.time, "monotonic", lambda: clock[0]), mock.patch.object(race.time, "sleep") as sleep:
            p = race.Public(rpcs=[dead, live])
            self.assertEqual(p.call("eth_blockNumber", []), "live")
            for _ in range(5):
                p.call("eth_blockNumber", [])
            self.assertEqual(calls, ["dead"] + ["live"] * 6, "benched after one failure")
            sleep.assert_not_called()
            clock[0] += race.COOL_DOWN_S + 1
            calls.clear()
            p.call("eth_blockNumber", [])
            p.call("eth_blockNumber", [])
            self.assertEqual(calls.count("dead"), 1, "tried again once its cool-down ends")

    def test_with_every_endpoint_benched_it_backs_off_and_still_answers_the_error(self):
        calls, clock = [], [1000.0]
        with mock.patch.object(race.time, "monotonic", lambda: clock[0]), mock.patch.object(race.time, "sleep") as sleep:
            p = race.Public(rpcs=[Fake("a", calls, fail=True), Fake("b", calls, fail=True)])
            with self.assertRaises(race.RpcError):
                p.call("eth_blockNumber", [])
            self.assertEqual(len(calls), 6, "three rounds, as before")
            self.assertTrue(sleep.called, "nothing ready: back off")


class Shares(unittest.TestCase):
    def test_value_by_flashblocks_after_the_trigger(self):
        arbs = [{"usd": 6.0, "offset": 0}, {"usd": 2.0, "offset": 1}, {"usd": 1.0, "offset": 3}, {"usd": 1.0, "offset": None}]
        self.assertEqual(race.by_offset(arbs), {"0": 0.6, "1": 0.2, "2": 0.0, "3+": 0.1, "none": 0.1})



class DenimWindow(unittest.TestCase):
    """R41: the trigger window is five minutes in each era's blocks."""

    def test_back_blocks_is_five_minutes_in_each_era(self):
        self.assertEqual(race.back_blocks(999, 1_000), 150)
        self.assertEqual(race.back_blocks(1_000, 1_000), 1_500)
        self.assertEqual(race.back_blocks(5_000, None), 150, "no fork yet")


if __name__ == "__main__":
    unittest.main()
