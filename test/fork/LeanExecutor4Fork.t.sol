// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Test, console} from "forge-std/Test.sol";
import {Vm} from "forge-std/Vm.sol";
import {LeanExecutor3} from "../../contracts/lean/LeanExecutor3.sol";
import {LeanExecutor4} from "../../contracts/lean/LeanExecutor4.sol";
import {Sized} from "../../contracts/lean/LeanSizer3.sol";
import {Sizer4Harness} from "../lean/LeanExecutor4Run.t.sol";
import {ForkTrigger, IERC20Fork3} from "./LeanExecutor3Fork.t.sol";

interface IAeroFeeFork4 {
    function factory() external view returns (address);
    function getFee(address pool, bool stable) external view returns (uint256);
}

interface IHookedFork4 {
    function fee() external view returns (uint24);
}

interface IBlockFeeFork4 {
    function blockFee(address pool, uint256 blockNumber) external view returns (uint256);
}

interface IUniFactoryFork4 {
    function getPool(address a, address b, uint24 fee) external view returns (address);
}

/// Plans, gas and the checks every fork trade makes, for both forks below.
abstract contract LeanExecutor4ForkBase is Test {
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address constant CBBTC = 0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf;
    bytes32 constant TRADED = keccak256("Traded(address,address,uint256,uint256,uint256,uint8,uint8,uint8)");
    bytes32 constant NO_TRADE = keccak256("NoTrade(address,uint8,uint8)");
    uint256 constant PRICE = 10_000_000;
    /// `gasOverhead` with no lender: intrinsic gas, calldata, and the event
    /// after the floor.
    uint32 constant OVERHEAD = 40_000;

    struct H {
        uint8 kind;
        address pool;
        address tokenOut;
        uint24 fee;
        int24 spacing;
        uint16 crossGas;
    }

    struct Seen {
        bool traded;
        uint256 amountIn;
        uint256 out;
        uint256 costWei;
        uint8 steps;
        uint8 cached;
        bool noTrade;
        uint8 reason;
        uint256 callGas;
        uint256 txGas;
    }

    address recipient = address(0xCAFE);
    LeanExecutor4 lean;
    Sizer4Harness sizer;
    ForkTrigger trigger;

    /// The archive RPC: `BASE_FORK_URL` when set, else the public drpc one the
    /// other fork tests use.
    function fork(uint256 blockNumber) internal {
        vm.createSelectFork(vm.envOr("BASE_FORK_URL", string("https://base.drpc.org")), blockNumber);
    }

    function deploy() internal {
        lean = new LeanExecutor4(address(this), address(this), recipient);
        sizer = new Sizer4Harness();
        trigger = new ForkTrigger();
        vm.txGasPrice(PRICE);
    }

    function plan(H[] memory hs, uint128 cap, uint32 swapGas, uint32 hookSaving, uint8 maxSteps)
        internal
        view
        returns (bytes memory p)
    {
        p = abi.encodePacked(uint8(hs.length), WETH, cap, uint40(block.timestamp + 10), uint128(0), OVERHEAD);
        p = abi.encodePacked(p, swapGas, hookSaving, uint64(3e9), uint64(1), maxSteps);
        for (uint256 i; i < hs.length; i++) {
            p = abi.encodePacked(p, hs[i].kind, hs[i].pool, hs[i].tokenOut, hs[i].fee, hs[i].spacing, hs[i].crossGas);
        }
    }

    function two(H memory a, H memory b) internal pure returns (H[] memory hs) {
        hs = new H[](2);
        (hs[0], hs[1]) = (a, b);
    }

    /// The transaction's gas: the call's, plus the intrinsic 21,000 and the
    /// calldata (4 a zero byte, 16 any other) of `run(plan)`.
    function txGasOf(uint256 callGas, bytes memory p) internal pure returns (uint256 g) {
        bytes memory data = abi.encodeCall(LeanExecutor4.run, (p));
        g = callGas + 21_000;
        for (uint256 i; i < data.length; i++) {
            g += data[i] == 0 ? 4 : 16;
        }
    }

    function run(bytes memory p, uint256 gasLimit) internal returns (Seen memory s) {
        vm.recordLogs();
        // Isolated, each call is its own transaction: the price is this one's.
        vm.txGasPrice(PRICE);
        if (gasLimit == 0) {
            lean.run(p);
        } else {
            (bool ok,) = address(lean).call{gas: gasLimit}(abi.encodeCall(LeanExecutor4.run, (p)));
            assertTrue(ok, "ran within the gas limit");
        }
        s.callGas = vm.lastCallGas().gasTotalUsed;
        s.txGas = txGasOf(s.callGas, p);
        Vm.Log[] memory logs = vm.getRecordedLogs();
        for (uint256 i; i < logs.length; i++) {
            if (logs[i].emitter != address(lean)) continue;
            if (logs[i].topics[0] == TRADED) {
                s.traded = true;
                uint8 flags;
                (, s.amountIn, s.out, s.costWei, s.steps, flags, s.cached) =
                    abi.decode(logs[i].data, (address, uint256, uint256, uint256, uint8, uint8, uint8));
            } else if (logs[i].topics[0] == NO_TRADE) {
                s.noTrade = true;
                (s.reason, s.steps) = abi.decode(logs[i].data, (uint8, uint8));
            }
        }
    }

    /// Traded at the size and quote the executor's own sizer gives from the
    /// pools as they stood, the gross paid to the recipient, nothing kept.
    function check(Seen memory s, Sized memory want, address[] memory tokens, uint256 recipientBefore) internal view {
        assertTrue(s.traded, "traded");
        assertEq(s.amountIn, want.size, "the executor's size is the sizer's");
        assertEq(s.out, want.out, "the pools paid the sizer's quote");
        assertEq(IERC20Fork3(WETH).balanceOf(recipient) - recipientBefore, want.out - want.size, "the gross");
        for (uint256 i; i < tokens.length; i++) {
            assertEq(IERC20Fork3(tokens[i]).balanceOf(address(lean)), 0, "nothing kept");
        }
        assertEq(address(lean).balance, 0, "no ETH kept");
    }

    function tokens2(address a, address b) internal pure returns (address[] memory t) {
        t = new address[](2);
        (t[0], t[1]) = (a, b);
    }
}

/// P0-1, on a fork of Base at block 58,230,400 (2026-11-16, through
/// https://base.drpc.org): `LeanExecutor4` on real pools, the hooked
/// Slipstream pool among them. Each test opens a gap by buying WETH on the
/// first pool, then runs the executor: it must trade exactly the size its own
/// sizer computes from the pools as they then stand, and the pools must pay
/// exactly its quote. P0-1g's gas bounds are asserted on the transaction's gas:
/// the call's, the intrinsic 21,000, and the calldata.
///
///   FOUNDRY_PROFILE=fork FOUNDRY_COMPUTE_UNITS_PER_SECOND=25 FOUNDRY_FORK_RETRIES=12 \
///   FOUNDRY_FORK_RETRY_BACKOFF=4000 forge test --match-path test/fork/LeanExecutor4Fork.t.sol -vv --threads 1
///
/// `BASE_FORK_URL` names another archive RPC when drpc's public limit bites.
contract LeanExecutor4ForkTest is LeanExecutor4ForkBase {
    uint256 constant BLOCK = 58_230_400;
    /// WETH/USDC: Uniswap v3 500, PancakeSwap v3 100, Slipstream CL100,
    /// Aerodrome v2 volatile, and the hook factory's pool at spacing 50.
    address constant UNI = 0xd0b53D9277642d899DF5C87A3966A349A798F224;
    address constant CAKE = 0x72AB388E2E2F6FaceF59E3C3FA2C4E29011c2D38;
    address constant SLIP = 0xb2cc224c1c9feE385f8ad6a55b4d94E92359DC59;
    address constant AERO = 0xcDAC0d6c6C59727a65F871236188350531885C43;
    address constant HOOKED = 0x4A7af46bC8aBc00048c6c7920a1488DAF568366c;
    address constant SWAP_HOOK = 0xC0ed888AfE87ed1AcF01D9f19bB850159e3ce434;
    address constant UNI_FACTORY = 0x33128a8fC17869897dcE68Ed026d694621f6FDfD;
    /// `swapGas` for two hops, each hooked hop as its block's first swap, and
    /// what a hooked hop saves when it is not (P0-7: measured 365,911 and
    /// 228,218 for the swap alone).
    uint32 constant SWAP_GAS = 330_000;
    uint32 constant HOOK_SAVING = 137_693;

    uint24 aeroFee;

    function setUp() public {
        fork(BLOCK);
        deploy();
        // The plan carries Aerodrome's fee, the factory's in ppm (P0-1c).
        aeroFee = uint24(IAeroFeeFork4(IAeroFeeFork4(AERO).factory()).getFee(AERO, false) * 100);
    }

    function hop(address pool, address tokenOut) internal view returns (H memory) {
        if (pool == UNI) return H(0, UNI, tokenOut, 500, 10, 45_000);
        if (pool == CAKE) return H(1, CAKE, tokenOut, 100, 1, 45_000);
        if (pool == SLIP) return H(4, SLIP, tokenOut, 0, 100, 45_000);
        if (pool == HOOKED) return H(6, HOOKED, tokenOut, 0, 50, 45_000);
        return H(2, AERO, tokenOut, aeroFee, 0, 0);
    }

    function triggerKind(address pool) internal pure returns (uint8) {
        if (pool == AERO) return 2;
        if (pool == CAKE) return 1;
        return 0;
    }

    /// Buy WETH with USDC on `pool`, doubling from 20,000 USDC until the
    /// route pays: the smallest gap the executor trades.
    function openGap(address pool, bytes memory p) internal returns (Sized memory s) {
        uint256 usdcIn = 20_000e6;
        uint256 snap = vm.snapshotState();
        while (true) {
            deal(USDC, address(trigger), usdcIn);
            trigger.buy(triggerKind(pool), pool, USDC, WETH, usdcIn);
            (s,) = sizer.size(p, PRICE);
            if (s.size != 0 && s.out > s.size + 1e13) return s;
            require(usdcIn < 40_000_000e6, "no gap opened");
            vm.revertToState(snap);
            snap = vm.snapshotState();
            usdcIn *= 2;
        }
    }

    function tradeAndCheck(address first, address second) internal returns (Seen memory s) {
        bytes memory p = plan(two(hop(first, USDC), hop(second, WETH)), 5e18, SWAP_GAS, HOOK_SAVING, 8);
        Sized memory want = openGap(first, p);
        uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
        s = run(p, 0);
        check(s, want, tokens2(WETH, USDC), before);
        console.log("pair %s -> %s", first, second);
        console.log("  size %s, steps %s", want.size, want.steps);
        console.log("  call gas %s, transaction gas %s, cached %s", s.callGas, s.txGas, s.cached);
    }

    // ---- P0-1g: two v3-style hops ----

    function testUniThenCakeWithin300k() public {
        Seen memory s = tradeAndCheck(UNI, CAKE);
        assertLe(s.txGas, 300_000, "P0-1g: a two-hop v3/v3 trade");
    }

    function testCakeThenUniWithin300k() public {
        Seen memory s = tradeAndCheck(CAKE, UNI);
        assertLe(s.txGas, 300_000, "P0-1g: a two-hop v3/v3 trade");
    }

    function testUniThenSlip() public {
        tradeAndCheck(UNI, SLIP);
    }

    /// Aerodrome as hop 0: it pays out, calls `hook`, and is paid inside it.
    function testAeroThenUni() public {
        tradeAndCheck(AERO, UNI);
    }

    /// Aerodrome as hop 1: Uniswap pays its USDC straight into the pool.
    function testUniThenAero() public {
        tradeAndCheck(UNI, AERO);
    }

    // ---- P0-1g: one hooked hop, first and second in its block ----

    /// The trigger is on Uniswap: our hooked swap is the pool's first of the
    /// block, the hook computes the block's fee from its TWAP, and the plan's
    /// fee of 0 has the executor read `fee()`.
    function testHookedAsTheBlocksFirstSwap() public {
        assertEq(IBlockFeeFork4(SWAP_HOOK).blockFee(HOOKED, block.number), 0, "no swap on it yet this block");
        Seen memory s = tradeAndCheck(UNI, HOOKED);
        assertEq(s.cached, 0);
        assertGt(IBlockFeeFork4(SWAP_HOOK).blockFee(HOOKED, block.number), 0, "our swap fixed the block's fee");
        assertLe(s.txGas, 450_000, "P0-1g: one hooked leg, first in its block");
    }

    /// The trigger swaps on the hooked pool first: the hook has cached the
    /// block's fee, the executor reads it in one call (P0-1d) and prices the
    /// hop at the second swap's gas (P0-7).
    function testHookedAfterTheBlocksFirstSwap() public {
        Seen memory s = tradeAndCheck(HOOKED, UNI);
        assertEq(s.cached, 1, "hop 0's fee was cached");
        assertGt(IBlockFeeFork4(SWAP_HOOK).blockFee(HOOKED, block.number), 0);
        assertLe(s.txGas, 450_000, "P0-1g: one hooked leg, second in its block");
    }

    /// The hook's `afterSwap` wants 250,000 gas to spare. At the sized arms'
    /// limit the trade still runs, and pays the same.
    function testHookedAtTheGasLimit() public {
        bytes memory p = plan(two(hop(HOOKED, USDC), hop(UNI, WETH)), 5e18, SWAP_GAS, HOOK_SAVING, 8);
        Sized memory want = openGap(HOOKED, p);
        uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
        Seen memory s = run(p, 1_000_000);
        check(s, want, tokens2(WETH, USDC), before);
    }

    // ---- what a NoTrade costs ----

    function testNoTradeGas() public {
        address[5] memory firsts = [UNI, CAKE, UNI, UNI, HOOKED];
        address[5] memory seconds_ = [CAKE, UNI, AERO, HOOKED, UNI];
        for (uint256 i; i < 5; i++) {
            bytes memory p = plan(two(hop(firsts[i], USDC), hop(seconds_[i], WETH)), 5e18, SWAP_GAS, HOOK_SAVING, 8);
            Seen memory s = run(p, 0);
            assertTrue(s.noTrade, "no gap at the fork");
            console.log("no trade %s -> %s", firsts[i], seconds_[i]);
            console.log("  call gas %s, transaction gas %s, reason %s", s.callGas, s.txGas, s.reason);
        }
        // With the plan carrying the hooked pool's fee, no `fee()` is read.
        uint24 fee = IHookedFork4(HOOKED).fee();
        H memory h = hop(HOOKED, WETH);
        h.fee = fee;
        Seen memory t = run(plan(two(hop(UNI, USDC), h), 5e18, SWAP_GAS, HOOK_SAVING, 8), 0);
        console.log("no trade uni -> hooked, plan fee %s: call gas %s", fee, t.callGas);
    }

    // ---- against LeanExecutor3, on the same gap ----

    function testAgainstLeanExecutor3OnTheSameGap() public {
        LeanExecutor3 v3 = new LeanExecutor3(address(this), address(this), recipient);
        address[2][3] memory pairs = [[UNI, CAKE], [CAKE, UNI], [AERO, UNI]];
        for (uint256 i; i < 3; i++) {
            (address first, address second) = (pairs[i][0], pairs[i][1]);
            H memory a = hop(first, USDC);
            H memory b = hop(second, WETH);
            bytes memory p4 = plan(two(a, b), 5e18, SWAP_GAS, HOOK_SAVING, 8);
            uint256 snap = vm.snapshotState();
            Sized memory want = openGap(first, p4);
            uint256 gapped = vm.snapshotState();
            // v3 borrows from Morpho (lender 1), its plan as the v3 fork test's.
            uint8 kindA = a.kind == 2 ? 2 : a.kind;
            bytes memory p3 = abi.encodePacked(uint8(1), uint8(0), uint128(5e18), uint40(block.timestamp + 10), uint128(0));
            p3 = abi.encodePacked(p3, uint32(110_000), uint32(330_000), uint64(3e9), uint64(1), uint8(8));
            p3 = abi.encodePacked(p3, kindA, a.pool, a.tokenOut, a.kind == 2 ? uint24(0) : a.fee, a.spacing, a.crossGas);
            p3 = abi.encodePacked(p3, b.kind, b.pool, b.tokenOut, b.fee, b.spacing, b.crossGas);
            vm.txGasPrice(PRICE);
            v3.run(p3);
            uint256 gas3 = vm.lastCallGas().gasTotalUsed;
            vm.revertToState(gapped);
            uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
            Seen memory s = run(p4, 0);
            check(s, want, tokens2(WETH, USDC), before);
            console.log("pair %s -> %s", first, second);
            console.log("  LeanExecutor3 call gas %s, LeanExecutor4 call gas %s", gas3, s.callGas);
            assertLt(s.callGas, gas3, "fewer calls, less gas");
            vm.revertToState(snap);
        }
    }

    // ---- three hops on real pools (P0-1b) ----

    /// WETH sold dear on Uniswap's USDC pool, the USDC sold for cbBTC, the
    /// cbBTC sold back for WETH: both on Uniswap pools the factory names.
    function testThreeHopsThroughCbBtc() public {
        address usdcBtc = IUniFactoryFork4(UNI_FACTORY).getPool(USDC, CBBTC, 500);
        address btcWeth = IUniFactoryFork4(UNI_FACTORY).getPool(CBBTC, WETH, 500);
        if (usdcBtc == address(0) || btcWeth == address(0)) {
            console.log("a cbBTC pool is missing at this block: skipped");
            vm.skip(true);
        }
        H[] memory hs = new H[](3);
        hs[0] = hop(UNI, USDC);
        hs[1] = H(0, usdcBtc, CBBTC, 500, 10, 45_000);
        hs[2] = H(0, btcWeth, WETH, 500, 10, 45_000);
        bytes memory p = plan(hs, 5e18, 450_000, 0, 8);
        Sized memory want = openGap(UNI, p);
        uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
        Seen memory s = run(p, 0);
        address[] memory t = new address[](3);
        (t[0], t[1], t[2]) = (WETH, USDC, CBBTC);
        check(s, want, t, before);
        console.log("three hops: size %s, steps %s", want.size, want.steps);
        console.log("  call gas %s, transaction gas %s", s.callGas, s.txGas);
    }
}

/// P0-1, on a fork of Base at block 63,570,000 (2026-11-28): Uniswap v3's
/// WETH/cbBTC pool 0x7aea against Uniswap v4's pool of native ETH and cbBTC (a
/// 500 fee, tick spacing 10, no hook), on the real PoolManager. With no lender
/// the v4 hop runs inside the executor's own unlock: as hop 0 it owes ETH until
/// the v3 hop returns; as the last hop it pays ETH, wrapped here.
contract LeanExecutor4NativeForkTest is LeanExecutor4ForkBase {
    uint256 constant BLOCK = 63_570_000;
    address constant V3 = 0x7AeA2E8A3843516afa07293a10Ac8E49906dabD1;
    uint128 constant CAP = 40e18;

    function setUp() public {
        fork(BLOCK);
        deploy();
    }

    function trade(bool nativeFirst) internal {
        H memory native = H(5, address(0), nativeFirst ? CBBTC : WETH, 500, 10, 25_000);
        H memory v3 = H(0, V3, nativeFirst ? WETH : CBBTC, 500, 10, 30_000);
        bytes memory p = plan(nativeFirst ? two(native, v3) : two(v3, native), CAP, 380_000, 0, 16);
        uint256 wethIn = 1e18;
        Sized memory want;
        uint256 snap = vm.snapshotState();
        while (true) {
            if (nativeFirst) {
                deal(WETH, address(trigger), wethIn);
                trigger.buy(0, V3, WETH, CBBTC, wethIn);
            } else {
                uint256 btcIn = wethIn * 32e5 / 1e18;
                deal(CBBTC, address(trigger), btcIn);
                trigger.buy(0, V3, CBBTC, WETH, btcIn);
            }
            (want,) = sizer.size(p, PRICE);
            if (want.size != 0 && want.out > want.size + 1e14) break;
            require(wethIn < 2_000e18, "no gap opened");
            vm.revertToState(snap);
            snap = vm.snapshotState();
            wethIn *= 2;
        }
        uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
        Seen memory s = run(p, 0);
        check(s, want, tokens2(WETH, CBBTC), before);
        console.log("native first %s: size %s wei", nativeFirst, want.size);
        console.log("  call gas %s, transaction gas %s", s.callGas, s.txGas);
    }

    function testNativeThenV3() public {
        trade(true);
    }

    function testV3ThenNative() public {
        trade(false);
    }
}
