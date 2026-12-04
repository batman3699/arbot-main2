// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Test, console} from "forge-std/Test.sol";
import {FullMath} from "../../contracts/libraries/FullMath.sol";
import {TickMath} from "../../contracts/libraries/TickMath.sol";
import {Hop3} from "../../contracts/lean/LeanPlan3Codec.sol";
import {Leg, LeanPools3} from "../../contracts/lean/LeanPools3.sol";
import {LeanSizer3, Sized} from "../../contracts/lean/LeanSizer3.sol";
import {LeanSizer4} from "../../contracts/lean/LeanSizer4.sol";
import {LeanToken} from "./LeanMocks.sol";
import {MockAero3Pool, MockAeroFactory3, MockCl3Pool, MockPoolKey3, MockPoolManager3} from "./Lean3Mocks.sol";
import {Sizer3Harness, Swapper3} from "./LeanSizer3.t.sol";

/// `Sizer3Harness` with `LeanSizer4` in place of `LeanSizer3`: the same
/// loads, the same call.
contract Sizer4OnHops {
    function size(Hop3 memory a, Hop3 memory b, address start, uint256 cap, uint256 weiPerGas, uint256 rate, uint256 maxSteps)
        external
        view
        returns (Sized memory)
    {
        Leg memory la;
        Leg memory lb;
        require(LeanPools3.load(a, start, la), "leg a");
        require(LeanPools3.load(b, a.tokenOut, lb), "leg b");
        return LeanSizer4.size(la, lb, cap, weiPerGas, rate, maxSteps);
    }

    /// The gas of the sizing alone, the loads left out.
    function gasOfSize(
        Hop3 memory a,
        Hop3 memory b,
        address start,
        uint256 cap,
        uint256 weiPerGas,
        uint256 rate,
        uint256 maxSteps
    ) external view returns (uint256) {
        Leg memory la;
        Leg memory lb;
        require(LeanPools3.load(a, start, la), "leg a");
        require(LeanPools3.load(b, a.tokenOut, lb), "leg b");
        uint256 g = gasleft();
        LeanSizer4.size(la, lb, cap, weiPerGas, rate, maxSteps);
        return g - gasleft();
    }
}

/// `Sizer3Harness`'s sizing gas, the loads left out, for the comparison.
contract Sizer3Gas {
    function gasOfSize(
        Hop3 memory a,
        Hop3 memory b,
        address start,
        uint256 cap,
        uint256 weiPerGas,
        uint256 rate,
        uint256 maxSteps
    ) external view returns (uint256) {
        Leg memory la;
        Leg memory lb;
        require(LeanPools3.load(a, start, la), "leg a");
        require(LeanPools3.load(b, a.tokenOut, lb), "leg b");
        uint256 g = gasleft();
        LeanSizer3.size(la, lb, cap, weiPerGas, rate, maxSteps);
        return g - gasleft();
    }
}


/// `LeanSizer4` is `LeanSizer3`, integer for integer:
///
/// - on every case of `crates/apex-exec/tests/fixtures/sizer3_cases.json`,
///   which `apex_math::walk` wrote, and the pools pay its quote;
/// - on random pairs of pools of every kind the walk reads (Uniswap v3,
///   PancakeSwap, Slipstream, Uniswap v4, Aerodrome v2), with random ticks,
///   liquidity nets, fees, caps, gas prices, rates and step limits: the same
///   `Sized`, or a revert where `LeanSizer3` reverts.
contract LeanSizer4Test is Test {
    address constant POOL_MANAGER = 0x498581fF718922c3f8e6A244956aF099B2652b2b;
    string json;
    Sizer3Harness three;
    Sizer4OnHops four;
    Sizer3Gas threeGas;
    Swapper3 swapper;
    MockAeroFactory3 factory;
    MockPoolManager3 manager;
    address t0;
    address t1;

    function setUp() public {
        json = vm.readFile("./crates/apex-exec/tests/fixtures/sizer3_cases.json");
        three = new Sizer3Harness();
        four = new Sizer4OnHops();
        threeGas = new Sizer3Gas();
        swapper = new Swapper3();
        factory = new MockAeroFactory3();
        vm.etch(POOL_MANAGER, address(new MockPoolManager3()).code);
        manager = MockPoolManager3(POOL_MANAGER);
        address a = address(new LeanToken());
        address b = address(new LeanToken());
        (t0, t1) = a < b ? (a, b) : (b, a);
        LeanToken(t0).mint(POOL_MANAGER, 1e40);
        LeanToken(t1).mint(POOL_MANAGER, 1e40);
    }

    // ---- the Rust walk's cases ----

    function str(string memory path) internal view returns (string memory) {
        return vm.parseJsonString(json, path);
    }

    function num(string memory path) internal view returns (uint256) {
        return vm.parseJsonUint(json, path);
    }

    function build(string memory c, uint256 i, address tokenIn, address tokenOut) internal returns (Hop3 memory) {
        string memory p = string.concat(c, ".pools[", vm.toString(i), "]");
        uint8 kind = uint8(num(string.concat(p, ".kind")));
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

    function testEveryCaseEqualsTheWalkAndThePoolsPayItsQuote() public {
        string[] memory names = vm.parseJsonStringArray(json, ".names");
        assertGt(names.length, 40);
        uint256 gas3;
        uint256 gas4;
        for (uint256 n; n < names.length; n++) {
            uint256 snap = vm.snapshotState();
            (uint256 g3, uint256 g4) = oneCase(names[n]);
            gas3 += g3;
            gas4 += g4;
            vm.revertToState(snap);
        }
        console.log("the walk's cases, sizing gas: LeanSizer3 %s, LeanSizer4 %s", gas3, gas4);
        assertLt(gas4, gas3);
    }

    /// One case: `LeanSizer4` equals the Rust walk, the pools pay its quote,
    /// and the sizing gas of both sizers.
    function oneCase(string memory name) internal returns (uint256 g3, uint256 g4) {
        string memory c = string.concat(".cases.", name);
        Draw memory d;
        bool zeroForOne = vm.parseJsonBool(json, string.concat(c, ".zero_for_one"));
        address mid;
        (d.start, mid) = zeroForOne ? (t0, t1) : (t1, t0);
        d.a = build(c, 0, d.start, mid);
        d.b = build(c, 1, mid, d.start);
        d.cap = vm.parseUint(str(string.concat(c, ".cap")));
        d.weiPerGas = vm.parseUint(str(string.concat(c, ".wei_per_gas")));
        d.rate = vm.parseUint(str(string.concat(c, ".rate")));
        d.maxSteps = num(string.concat(c, ".max_steps"));
        Sized memory s = four.size(d.a, d.b, d.start, d.cap, d.weiPerGas, d.rate, d.maxSteps);
        expectCase(s, string.concat(c, ".expected"), name);
        g3 = threeGas.gasOfSize(d.a, d.b, d.start, d.cap, d.weiPerGas, d.rate, d.maxSteps);
        g4 = four.gasOfSize(d.a, d.b, d.start, d.cap, d.weiPerGas, d.rate, d.maxSteps);
        if (s.size != 0) {
            LeanToken(d.start).mint(address(swapper), s.size);
            uint256 got = swapper.swap(d.a, d.start, s.size);
            assertEq(got, s.mid, string.concat(name, ": the first pool paid its quote"));
            assertEq(swapper.swap(d.b, mid, got), s.out, string.concat(name, ": the second pool paid its quote"));
        }
    }

    function expectCase(Sized memory s, string memory e, string memory name) internal view {
        assertEq(s.size, vm.parseUint(str(string.concat(e, ".size"))), string.concat(name, " size"));
        assertEq(s.mid, vm.parseUint(str(string.concat(e, ".mid"))), string.concat(name, " mid"));
        assertEq(s.out, vm.parseUint(str(string.concat(e, ".out"))), string.concat(name, " out"));
        assertEq(s.steps, num(string.concat(e, ".steps")), string.concat(name, " steps"));
        assertEq(s.flags, num(string.concat(e, ".flags")), string.concat(name, " flags"));
        assertEq(s.crossGas, num(string.concat(e, ".cross_gas")), string.concat(name, " cross gas"));
    }

    // ---- random pools ----

    /// What one random draw built, and what to compare on it.
    struct Draw {
        Hop3 a;
        Hop3 b;
        address start;
        uint256 cap;
        uint256 weiPerGas;
        uint256 rate;
        uint256 maxSteps;
    }

    function r(uint256 seed, uint256 i) internal pure returns (uint256) {
        return uint256(keccak256(abi.encode(seed, i)));
    }

    /// A pool of a random kind near `center`, trading `tokenIn` for
    /// `tokenOut`, with up to 15 initialized ticks around its price.
    function randomPool(uint256 seed, uint256 salt, address tokenIn, address tokenOut, int24 center)
        internal
        returns (Hop3 memory)
    {
        uint256 kind = r(seed, salt) % 5;
        int24 tick = center + int24(int256(r(seed, salt + 1) % 4001)) - 2000;
        if (kind == 2) {
            uint256 rIn = 10 ** (6 + r(seed, salt + 2) % 24) + r(seed, salt + 3) % 1e6;
            uint160 sp = TickMath.getSqrtRatioAtTick(tick);
            // Reserves at the tick's price: token1 per token0 is sp^2 / 2^192.
            uint256 rOut = tokenIn < tokenOut
                ? FullMath.mulDiv(FullMath.mulDiv(rIn, sp, 1 << 96), sp, 1 << 96)
                : FullMath.mulDiv(FullMath.mulDiv(rIn, 1 << 96, sp), 1 << 96, sp);
            if (rOut == 0) rOut = 1;
            (uint256 r0, uint256 r1) = tokenIn < tokenOut ? (rIn, rOut) : (rOut, rIn);
            MockAero3Pool pool = new MockAero3Pool(tokenIn, tokenOut, factory, r0, r1);
            factory.setFee(address(pool), 1 + r(seed, salt + 4) % 100);
            return Hop3(2, address(pool), tokenOut, 0, 0, 0);
        }
        int24[4] memory spacings = [int24(1), 10, 60, 200];
        int24 s = spacings[r(seed, salt + 5) % 4];
        uint128 liquidity = uint128(10 ** (8 + r(seed, salt + 6) % 18) + r(seed, salt + 7) % 1e8);
        uint24 fee = uint24(r(seed, salt + 8) % 4 == 0 ? r(seed, salt + 9) % 100_000 : [100, 500, 3000, 10_000][r(seed, salt + 9) % 4]);
        uint16 crossGas = uint16(r(seed, salt + 10) % 60_000);
        uint256 count = r(seed, salt + 11) % 16;
        int24[] memory ticks = new int24[](count);
        int128[] memory nets = new int128[](count);
        for (uint256 k; k < count; k++) {
            int24 compressed = tick / s + int24(int256(r(seed, salt + 20 + k) % 601)) - 300;
            ticks[k] = compressed * s;
            // Nets mostly under a quarter of the liquidity, sometimes past it:
            // a crossing that would leave the pool negative must revert in both.
            uint256 m = r(seed, salt + 40 + k);
            uint256 mag = m % 16 == 0 ? m % (uint256(liquidity) * 2 + 1) : m % (uint256(liquidity) / 4 + 1);
            nets[k] = (m >> 128) % 2 == 0 ? int128(int256(mag)) : -int128(int256(mag));
        }
        if (kind == 3) {
            address hooks = address(uint160(r(seed, salt + 12)) & ~uint160(0xffff));
            MockPoolKey3 memory key = MockPoolKey3(t0, t1, fee, s, hooks);
            manager.initialize(key, tick, liquidity);
            for (uint256 k; k < count; k++) {
                if (ticks[k] >= TickMath.MIN_TICK && ticks[k] <= TickMath.MAX_TICK) manager.setTick(key, ticks[k], nets[k]);
            }
            return Hop3(3, hooks, tokenOut, fee, s, crossGas);
        }
        uint8 shape = kind == 1 ? 1 : kind == 4 ? 2 : 0;
        uint8 hopKind = uint8(kind);
        MockCl3Pool cl = new MockCl3Pool(t0, t1, shape, tick, liquidity, fee, s);
        for (uint256 k; k < count; k++) {
            if (ticks[k] >= TickMath.MIN_TICK && ticks[k] <= TickMath.MAX_TICK) cl.setTick(ticks[k], nets[k]);
        }
        return Hop3(hopKind, address(cl), tokenOut, hopKind == 4 ? 0 : fee, s, crossGas);
    }

    function draw(uint256 seed) internal returns (Draw memory d) {
        bool zeroForOne = r(seed, 1) % 2 == 0;
        (address start, address mid) = zeroForOne ? (t0, t1) : (t1, t0);
        int24 center = int24(int256(r(seed, 2) % 1_600_001)) - 800_000;
        d.a = randomPool(seed, 100, start, mid, center);
        d.b = randomPool(seed, 200, mid, start, center);
        d.start = start;
        uint256 capScale = r(seed, 3) % 32;
        d.cap = r(seed, 4) % 8 == 0 ? type(uint128).max : 10 ** capScale + r(seed, 5) % 1e9;
        d.weiPerGas = r(seed, 6) % 3 == 0 ? 0 : r(seed, 7) % 1e12;
        d.rate = r(seed, 8) % 2 == 0 ? 0 : 1 + r(seed, 9) % 1e24;
        d.maxSteps = 1 + r(seed, 10) % 16;
    }

    /// Returns the steps `LeanSizer3` took, or 99 when it reverted.
    function compare(Draw memory d) internal view returns (uint256) {
        bytes memory call =
            abi.encodeCall(Sizer3Harness.size, (d.a, d.b, d.start, d.cap, d.weiPerGas, d.rate, d.maxSteps));
        (bool ok3, bytes memory r3) = address(three).staticcall(call);
        (bool ok4, bytes memory r4) = address(four).staticcall(call);
        assertEq(ok4, ok3, "LeanSizer4 reverts where LeanSizer3 does, and only there");
        if (!ok3) return 99;
        Sized memory s3 = abi.decode(r3, (Sized));
        Sized memory s4 = abi.decode(r4, (Sized));
        assertEq(s4.size, s3.size, "size");
        assertEq(s4.mid, s3.mid, "mid");
        assertEq(s4.out, s3.out, "out");
        assertEq(s4.crossGas, s3.crossGas, "crossGas");
        assertEq(s4.steps, s3.steps, "steps");
        assertEq(s4.flags, s3.flags, "flags");
        return s3.steps;
    }

    /// forge-config: default.fuzz.runs = 2000
    function testFuzz_SameAsLeanSizer3(uint256 seed) public {
        compare(draw(seed));
    }

    /// The same, over a fixed spread of seeds, counted: the random pools must
    /// reach the walk's deep paths, not only its early exits.
    function testRandomPoolsReachEveryPath() public {
        // 600 draws pass a test's 2^30 gas; the gas is not what is tested here.
        vm.pauseGasMetering();
        uint256 traded;
        uint256 multi;
        uint256 reverted;
        uint256 deepest;
        for (uint256 seed; seed < 600; seed++) {
            uint256 snap = vm.snapshotState();
            uint256 steps = compare(draw(seed));
            vm.revertToState(snap);
            if (steps == 99) {
                reverted++;
                continue;
            }
            if (steps > 0) traded++;
            if (steps >= 2) multi++;
            if (steps > deepest) deepest = steps;
        }
        console.log("600 draws: %s walked a boundary, %s two or more, %s reverted in both", traded, multi, reverted);
        console.log("  deepest walk %s boundaries", deepest);
        assertGt(traded, 60, "boundaries reached");
        assertGt(multi, 20, "multi-boundary walks");
        assertGe(deepest, 5, "a deep walk");
    }
}
