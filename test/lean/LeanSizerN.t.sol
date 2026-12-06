// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Test} from "forge-std/Test.sol";
import {Hop3} from "../../contracts/lean/LeanPlan3Codec.sol";
import {Leg, LeanPools3} from "../../contracts/lean/LeanPools3.sol";
import {Sized} from "../../contracts/lean/LeanSizer3.sol";
import {LeanSizerN} from "../../contracts/lean/LeanSizerN.sol";
import {LeanToken} from "./LeanMocks.sol";
import {MockAero3Pool, MockAeroFactory3, MockCl3Pool, MockPoolKey3, MockPoolManager3} from "./Lean3Mocks.sol";
import {Swapper3} from "./LeanSizer3.t.sol";

/// Each hop loaded on the one before's output token, then sized.
contract SizerNHarness {
    function size(Hop3[] memory hops, address start, uint256 cap, uint256 weiPerGas, uint256 rate, uint256 maxSteps)
        external
        view
        returns (Sized memory)
    {
        Leg[] memory legs = new Leg[](hops.length);
        address tokenIn = start;
        for (uint256 i; i < hops.length; ++i) {
            require(LeanPools3.load(hops[i], tokenIn, legs[i]), "leg");
            tokenIn = hops[i].tokenOut;
        }
        return LeanSizerN.size(legs, cap, weiPerGas, rate, maxSteps);
    }

    /// The gas of the sizing alone, the loads left out.
    function gasOfSize(Hop3[] memory hops, address start, uint256 cap, uint256 weiPerGas, uint256 rate, uint256 maxSteps)
        external
        view
        returns (uint256)
    {
        Leg[] memory legs = new Leg[](hops.length);
        address tokenIn = start;
        for (uint256 i; i < hops.length; ++i) {
            require(LeanPools3.load(hops[i], tokenIn, legs[i]), "leg");
            tokenIn = hops[i].tokenOut;
        }
        uint256 g = gasleft();
        LeanSizerN.size(legs, cap, weiPerGas, rate, maxSteps);
        return g - gasleft();
    }
}

/// P1-2: `LeanSizerN` against every case in
/// `crates/apex-exec/tests/fixtures/sizer_n_cases.json`, which
/// `apex_math::walk::search` wrote (`crates/apex-math/tests/sizer_n_cases.rs`):
/// three- and four-hop routes over every kind of pool the executor reads,
/// with the size, the outputs, the boundaries and the flags, to the unit. Then
/// the size is swapped for real through pools that price as the venues do, hop
/// by hop, and each must pay what the Rust quoted for it.
contract LeanSizerNTest is Test {
    address constant POOL_MANAGER = 0x498581fF718922c3f8e6A244956aF099B2652b2b;
    string json;
    SizerNHarness harness;
    Swapper3 swapper;
    MockAeroFactory3 factory;
    MockPoolManager3 manager;
    /// By rank: the fixture names a token by its address's place in order.
    address[4] tokens;

    function setUp() public {
        json = vm.readFile("./crates/apex-exec/tests/fixtures/sizer_n_cases.json");
        harness = new SizerNHarness();
        swapper = new Swapper3();
        factory = new MockAeroFactory3();
        vm.etch(POOL_MANAGER, address(new MockPoolManager3()).code);
        manager = MockPoolManager3(POOL_MANAGER);
        address[4] memory t;
        for (uint256 i; i < 4; i++) {
            t[i] = address(new LeanToken());
        }
        for (uint256 i; i < 4; i++) {
            for (uint256 j = i + 1; j < 4; j++) {
                if (t[j] < t[i]) (t[i], t[j]) = (t[j], t[i]);
            }
        }
        tokens = t;
        for (uint256 i; i < 4; i++) {
            LeanToken(t[i]).mint(POOL_MANAGER, 1e40);
        }
    }

    function str(string memory path) internal view returns (string memory) {
        return vm.parseJsonString(json, path);
    }

    function num(string memory path) internal view returns (uint256) {
        return vm.parseJsonUint(json, path);
    }

    function build(string memory c, uint256 i, address tokenIn, address tokenOut) internal returns (Hop3 memory) {
        string memory p = string.concat(c, ".pools[", vm.toString(i), "]");
        uint8 kind = uint8(num(string.concat(p, ".kind")));
        (address t0, address t1) = tokenIn < tokenOut ? (tokenIn, tokenOut) : (tokenOut, tokenIn);
        if (kind == 2) {
            uint256 rIn = vm.parseUint(str(string.concat(p, ".reserve_in")));
            uint256 rOut = vm.parseUint(str(string.concat(p, ".reserve_out")));
            (uint256 r0, uint256 r1) = tokenIn < tokenOut ? (rIn, rOut) : (rOut, rIn);
            MockAero3Pool pool = new MockAero3Pool(tokenIn, tokenOut, factory, r0, r1);
            factory.setFee(address(pool), num(string.concat(p, ".fee")) / 100);
            LeanToken(t0).mint(address(pool), r0);
            LeanToken(t1).mint(address(pool), r1);
            return Hop3(2, address(pool), tokenOut, 0, 0, 0);
        }
        int24 tick = int24(vm.parseJsonInt(json, string.concat(p, ".tick")));
        uint128 liquidity = uint128(vm.parseUint(str(string.concat(p, ".liquidity"))));
        uint24 fee = uint24(num(string.concat(p, ".fee")));
        int24 spacing = int24(vm.parseJsonInt(json, string.concat(p, ".spacing")));
        uint16 crossGas = uint16(num(string.concat(p, ".cross_gas")));
        int256[] memory ticks = vm.parseJsonIntArray(json, string.concat(p, ".ticks"));
        string[] memory nets = vm.parseJsonStringArray(json, string.concat(p, ".nets"));
        if (kind == 3) {
            address hooks = vm.parseJsonAddress(json, string.concat(p, ".hooks"));
            MockPoolKey3 memory key = MockPoolKey3(t0, t1, fee, spacing, hooks);
            manager.initialize(key, tick, liquidity);
            for (uint256 k; k < ticks.length; k++) {
                manager.setTick(key, int24(ticks[k]), int128(vm.parseInt(nets[k])));
            }
            return Hop3(3, hooks, tokenOut, fee, spacing, crossGas);
        }
        uint8 shape = kind == 1 ? 1 : kind == 4 ? 2 : 0;
        MockCl3Pool cl = new MockCl3Pool(t0, t1, shape, tick, liquidity, fee, spacing);
        for (uint256 k; k < ticks.length; k++) {
            cl.setTick(int24(ticks[k]), int128(vm.parseInt(nets[k])));
        }
        LeanToken(t0).mint(address(cl), 1e40);
        LeanToken(t1).mint(address(cl), 1e40);
        return Hop3(kind, address(cl), tokenOut, kind == 4 ? 0 : fee, spacing, crossGas);
    }

    /// The case's pools, deployed, as hops in the route's order.
    function route(string memory c) internal returns (Hop3[] memory hops, address start) {
        uint256[] memory path = vm.parseJsonUintArray(json, string.concat(c, ".path"));
        hops = new Hop3[](path.length);
        for (uint256 i; i < path.length; i++) {
            hops[i] = build(c, i, tokens[path[i]], tokens[path[(i + 1) % path.length]]);
        }
        start = tokens[path[0]];
    }

    function sized(string memory c, Hop3[] memory hops, address start) internal view returns (Sized memory) {
        return harness.size(
            hops,
            start,
            vm.parseUint(str(string.concat(c, ".cap"))),
            vm.parseUint(str(string.concat(c, ".wei_per_gas"))),
            vm.parseUint(str(string.concat(c, ".rate"))),
            num(string.concat(c, ".max_steps"))
        );
    }

    /// P1-2: the runtime's model of the search's gas (`SEARCH4` in
    /// `crates/apex-runtime/src/live/gas.rs`) by the work the Rust mirror
    /// counted on the case: its compute terms, with the mocks' reads (a
    /// boundary 4,500, a net 3,100; the runtime prices the pools' dearer).
    function modelled(string memory e) internal view returns (uint256) {
        string memory w = string.concat(e, ".work");
        return 1_000 * num(string.concat(w, ".evals")) + 3_600 * num(string.concat(w, ".legs"))
            + 1_800 * num(string.concat(w, ".swap_steps")) + 4_500 * num(string.concat(w, ".bounds"))
            + 3_100 * num(string.concat(w, ".nets"));
    }

    function check(string memory name, string memory e, Sized memory s) internal view {
        assertEq(s.size, vm.parseUint(str(string.concat(e, ".size"))), string.concat(name, " size"));
        assertEq(s.mid, vm.parseUint(str(string.concat(e, ".mid"))), string.concat(name, " mid"));
        assertEq(s.out, vm.parseUint(str(string.concat(e, ".out"))), string.concat(name, " out"));
        assertEq(s.steps, num(string.concat(e, ".steps")), string.concat(name, " steps"));
        assertEq(s.flags, num(string.concat(e, ".flags")), string.concat(name, " flags"));
        assertEq(s.crossGas, num(string.concat(e, ".cross_gas")), string.concat(name, " cross gas"));
    }

    /// The size swapped through the pools, each hop on the one before's output.
    function swapAll(string memory name, string memory e, Hop3[] memory hops, address start, Sized memory s) internal {
        string[] memory outs = vm.parseJsonStringArray(json, string.concat(e, ".outs"));
        assertEq(outs.length, hops.length, string.concat(name, " outs"));
        LeanToken(start).mint(address(swapper), s.size);
        (uint256 amount, address tokenIn) = (s.size, start);
        for (uint256 i; i < hops.length; i++) {
            amount = swapper.swap(hops[i], tokenIn, amount);
            assertEq(amount, vm.parseUint(outs[i]), string.concat(name, ": hop ", vm.toString(i), " paid its quote"));
            if (i == 0) assertEq(amount, s.mid, string.concat(name, ": the first pool paid the sizer's mid"));
            tokenIn = hops[i].tokenOut;
        }
        assertEq(amount, s.out, string.concat(name, ": the route paid the sizer's out"));
    }

    /// Cases `from` to `to` (exclusive, held to the count), each in a
    /// snapshot of its own: what each sized to, what its search cost (the loads
    /// left out), and the pools paid what the Rust quoted.
    function cases(uint256 from, uint256 to) internal returns (uint256 traded, uint256 most) {
        string[] memory names = vm.parseJsonStringArray(json, ".names");
        if (to > names.length) to = names.length;
        for (uint256 n = from; n < to; n++) {
            uint256 snap = vm.snapshotState();
            string memory c = string.concat(".cases.", names[n]);
            string memory e = string.concat(c, ".expected");
            (Hop3[] memory hops, address start) = route(c);
            Sized memory s = sized(c, hops, start);
            check(names[n], e, s);
            uint256 g = harness.gasOfSize(
                hops,
                start,
                vm.parseUint(str(string.concat(c, ".cap"))),
                vm.parseUint(str(string.concat(c, ".wei_per_gas"))),
                vm.parseUint(str(string.concat(c, ".rate"))),
                num(string.concat(c, ".max_steps"))
            );
            emit log_named_uint(string.concat(names[n], " search gas"), g);
            // The model holds the search under it, case by case.
            assertLe(g, modelled(e), string.concat(names[n], ": the search's gas is over the model of its work"));
            if (g > most) most = g;
            if (s.size != 0) {
                swapAll(names[n], e, hops, start, s);
                traded++;
            }
            vm.revertToState(snap);
        }
    }

    function testTheFixtureHoldsEnoughCases() public view {
        string[] memory names = vm.parseJsonStringArray(json, ".names");
        assertGt(names.length, 64);
        assertLe(names.length, 80, "a slice below would leave cases out");
    }

    // Sixteen cases a test: their pools' deployments would pass one test's gas.

    function testCases0To15EqualTheSearchAndThePoolsPayThem() public {
        (uint256 traded, uint256 most) = cases(0, 16);
        assertGe(traded, 12);
        // 24 evaluations of every leg is the most the search can take.
        assertLt(most, 1_500_000);
    }

    function testCases16To31EqualTheSearchAndThePoolsPayThem() public {
        (uint256 traded, uint256 most) = cases(16, 32);
        assertGe(traded, 8);
        assertLt(most, 1_500_000);
    }

    function testCases32To47EqualTheSearchAndThePoolsPayThem() public {
        (uint256 traded, uint256 most) = cases(32, 48);
        assertGe(traded, 8);
        assertLt(most, 1_500_000);
    }

    function testCases48To63EqualTheSearchAndThePoolsPayThem() public {
        (uint256 traded, uint256 most) = cases(48, 64);
        assertGe(traded, 8);
        assertLt(most, 1_500_000);
    }

    function testCases64To79EqualTheSearchAndThePoolsPayThem() public {
        (uint256 traded, uint256 most) = cases(64, 80);
        assertGe(traded, 4);
        assertLt(most, 1_500_000);
    }
}
