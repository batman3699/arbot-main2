// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Test} from "forge-std/Test.sol";
import {BadPlan} from "../../contracts/lean/LeanPlanCodec.sol";
import {LeanPlan4Codec} from "../../contracts/lean/LeanPlan4Codec.sol";

struct Hop4View {
    uint8 kind;
    address pool;
    address tokenIn;
    address tokenOut;
    uint24 fee;
    int24 tickSpacing;
    uint16 crossGas;
}

struct Plan4View {
    uint256 n;
    address start;
    uint256 cap;
    uint256 deadline;
    uint256 rate;
    uint256 gasOverhead;
    uint256 swapGas;
    uint256 hookSaving;
    uint256 l1Bound;
    uint256 minNet;
    uint256 maxSteps;
    Hop4View[] hops;
}

/// The fourth executor's codec, over calldata as `run` reads it: `check`, then
/// every getter.
contract Codec4Harness {
    function read(bytes calldata p) external pure returns (Plan4View memory v) {
        v.n = LeanPlan4Codec.check(p);
        assert(v.n == LeanPlan4Codec.hops(p));
        v.start = LeanPlan4Codec.start(p);
        v.cap = LeanPlan4Codec.cap(p);
        v.deadline = LeanPlan4Codec.deadline(p);
        v.rate = LeanPlan4Codec.rate(p);
        v.gasOverhead = LeanPlan4Codec.gasOverhead(p);
        v.swapGas = LeanPlan4Codec.swapGas(p);
        v.hookSaving = LeanPlan4Codec.hookSaving(p);
        v.l1Bound = LeanPlan4Codec.l1Bound(p);
        v.minNet = LeanPlan4Codec.minNet(p);
        v.maxSteps = LeanPlan4Codec.maxSteps(p);
        v.hops = new Hop4View[](v.n);
        for (uint256 i; i < v.n; i++) {
            v.hops[i] = Hop4View(
                LeanPlan4Codec.kind(p, i),
                LeanPlan4Codec.pool(p, i),
                LeanPlan4Codec.tokenIn(p, i),
                LeanPlan4Codec.tokenOut(p, i),
                LeanPlan4Codec.fee(p, i),
                LeanPlan4Codec.tickSpacing(p, i),
                LeanPlan4Codec.crossGas(p, i)
            );
        }
    }
}

/// P0-1: `LeanPlan4Codec` reads every plan in
/// `crates/apex-exec/tests/fixtures/lean4_plans.json` back to its fields, as
/// `apex_exec::lean4` encodes them (`crates/apex-exec/tests/lean4_plan.rs`).
/// The fixture is read here, never written.
contract Lean4PlanFixtureTest is Test {
    Codec4Harness codec = new Codec4Harness();
    string json;

    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address constant CBBTC = 0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf;
    address constant EURC = 0x60a3E35Cc302bFA44Cb288Bc5a4F316Fdb1adb42;

    function setUp() public {
        json = vm.readFile("./crates/apex-exec/tests/fixtures/lean4_plans.json");
    }

    function field(string memory c, string memory name) internal view returns (uint256) {
        return vm.parseJsonUint(json, string.concat(c, ".", name));
    }

    function testEveryFixturePlanReadsToItsFields() public view {
        string[] memory names = vm.parseJsonStringArray(json, ".names");
        assertEq(names.length, 7);
        for (uint256 n; n < names.length; n++) {
            string memory c = string.concat(".cases.", names[n]);
            bytes memory raw = vm.parseJsonBytes(json, string.concat(c, ".encoded"));
            Plan4View memory p = codec.read(raw);
            assertEq(raw.length, 87 + 49 * p.n, names[n]);
            assertEq(p.start, vm.parseJsonAddress(json, string.concat(c, ".start")), names[n]);
            assertEq(p.cap, field(c, "cap"), names[n]);
            assertEq(p.deadline, field(c, "deadline"), names[n]);
            assertEq(p.rate, field(c, "rate"), names[n]);
            assertEq(p.gasOverhead, field(c, "gas_overhead"), names[n]);
            assertEq(p.swapGas, field(c, "swap_gas"), names[n]);
            assertEq(p.hookSaving, field(c, "hook_saving"), names[n]);
            assertEq(p.l1Bound, field(c, "l1_bound"), names[n]);
            assertEq(p.minNet, field(c, "min_net"), names[n]);
            assertEq(p.maxSteps, field(c, "max_steps"), names[n]);
            address tokenIn = p.start;
            for (uint256 i; i < p.n; i++) {
                string memory h = string.concat(c, ".hops[", vm.toString(i), "]");
                assertEq(p.hops[i].kind, field(h, "kind"), names[n]);
                assertEq(p.hops[i].pool, vm.parseJsonAddress(json, string.concat(h, ".pool")), names[n]);
                assertEq(p.hops[i].tokenIn, tokenIn, names[n]);
                assertEq(p.hops[i].tokenOut, vm.parseJsonAddress(json, string.concat(h, ".token_out")), names[n]);
                assertEq(p.hops[i].fee, field(h, "fee"), names[n]);
                assertEq(int256(p.hops[i].tickSpacing), vm.parseJsonInt(json, string.concat(h, ".tick_spacing")), names[n]);
                assertEq(p.hops[i].crossGas, field(h, "cross_gas"), names[n]);
                tokenIn = p.hops[i].tokenOut;
            }
            assertEq(tokenIn, p.start, names[n]);
        }
    }

    function encoded(string memory name) internal view returns (bytes memory) {
        return vm.parseJsonBytes(json, string.concat(".cases.", name, ".encoded"));
    }

    function expectBad(bytes memory p) internal {
        vm.expectRevert(BadPlan.selector);
        codec.read(p);
    }

    function header(uint8 n, address start) internal pure returns (bytes memory) {
        return abi.encodePacked(
            n, start, uint128(1e18), uint40(2e9), uint128(0), uint32(1), uint32(1), uint32(0), uint64(0), uint64(0), uint8(8)
        );
    }

    function hop(uint8 kind, address pool, address out) internal pure returns (bytes memory) {
        return abi.encodePacked(kind, pool, out, uint24(500), int24(10), uint16(30_000));
    }

    function testALengthOffItsHopCountIsRefused() public {
        bytes memory p = encoded("weth_v3_then_hooked");
        assertEq(p.length, 185);
        bytes memory short = new bytes(184);
        bytes memory long = new bytes(186);
        for (uint256 i; i < 184; i++) {
            short[i] = p[i];
            long[i] = p[i];
        }
        long[184] = p[184];
        expectBad(short);
        expectBad(long);
        expectBad(new bytes(86));
        // Three hops' worth of length under a count of two, and the reverse.
        bytes memory three = encoded("weth_aero_pancake_slipstream");
        three[0] = 0x02;
        expectBad(three);
        p[0] = 0x03;
        expectBad(p);
    }

    function testTwoToFourHopsOnly() public {
        address a = address(0xA1);
        address b = address(0xB2);
        address c = address(0xC3);
        address d = address(0xD4);
        // One hop cannot close a route; five do here, and are still refused.
        expectBad(abi.encodePacked(header(1, WETH), hop(0, a, USDC)));
        bytes memory four = abi.encodePacked(
            header(4, WETH), hop(0, a, USDC), hop(1, b, CBBTC), hop(4, c, EURC), hop(0, d, WETH)
        );
        assertEq(codec.read(four).n, 4);
        expectBad(
            abi.encodePacked(
                header(5, WETH),
                hop(0, a, USDC),
                hop(1, b, CBBTC),
                hop(4, c, EURC),
                hop(0, d, USDC),
                hop(0, address(0xE5), WETH)
            )
        );
        expectBad(abi.encodePacked(header(0, WETH)));
    }

    function testMaxStepsOutOfRangeIsRefused() public {
        bytes memory p = encoded("weth_v3_then_hooked");
        p[86] = 0x00;
        expectBad(p);
        p[86] = 0x11;
        expectBad(p);
        p[86] = 0x10;
        assertEq(codec.read(p).maxSteps, 16);
        p[86] = 0x01;
        assertEq(codec.read(p).maxSteps, 1);
    }

    function testAnUnknownKindIsRefused() public {
        bytes memory p = encoded("weth_v3_then_hooked");
        p[87] = 0x07;
        expectBad(p);
        p = encoded("weth_v3_then_hooked");
        p[87 + 49] = 0xff;
        expectBad(p);
        p[87 + 49] = 0x06;
        assertEq(codec.read(p).hops[1].kind, 6);
    }

    function testARouteMustCloseAtItsStart() public {
        expectBad(abi.encodePacked(header(2, WETH), hop(0, address(0xA1), USDC), hop(1, address(0xB2), CBBTC)));
        // Any start token closes its own route.
        Plan4View memory v =
            codec.read(abi.encodePacked(header(2, CBBTC), hop(0, address(0xA1), USDC), hop(1, address(0xB2), CBBTC)));
        assertEq(v.start, CBBTC);
        assertEq(v.hops[1].tokenIn, USDC);
    }

    function testAHopMustChangeTokenAndBuyARealOne() public {
        expectBad(abi.encodePacked(header(2, WETH), hop(0, address(0xA1), WETH), hop(1, address(0xB2), WETH)));
        expectBad(abi.encodePacked(header(2, WETH), hop(0, address(0xA1), address(0)), hop(1, address(0xB2), WETH)));
    }

    function testANonV4PoolMustBeRealAndUsedOnce() public {
        expectBad(abi.encodePacked(header(2, WETH), hop(0, address(0), USDC), hop(1, address(0xB2), WETH)));
        expectBad(abi.encodePacked(header(2, WETH), hop(0, address(0xA1), USDC), hop(6, address(0xA1), WETH)));
        expectBad(
            abi.encodePacked(
                header(3, WETH), hop(2, address(0xA1), USDC), hop(1, address(0xB2), CBBTC), hop(4, address(0xA1), WETH)
            )
        );
        // A v4 hop's pool field is its key's hooks: none, or the same twice.
        Plan4View memory v =
            codec.read(abi.encodePacked(header(2, WETH), hop(5, address(0), USDC), hop(3, address(0), WETH)));
        assertEq(v.hops[0].pool, address(0));
        v = codec.read(abi.encodePacked(header(2, WETH), hop(3, address(0xA1), USDC), hop(0, address(0xA1), WETH)));
        assertEq(v.hops[1].pool, address(0xA1));
    }

    function testIsV4IsKindsThreeAndFive() public pure {
        for (uint8 k; k <= 6; k++) {
            assertEq(LeanPlan4Codec.isV4(k), k == 3 || k == 5);
        }
    }
}
