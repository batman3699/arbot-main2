// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Test, Vm} from "forge-std/Test.sol";
import {FullMath} from "../../contracts/libraries/FullMath.sol";
import {TickMath} from "../../contracts/libraries/TickMath.sol";
import {LeanExecutor4} from "../../contracts/lean/LeanExecutor4.sol";
import {BadPlan} from "../../contracts/lean/LeanPlanCodec.sol";
import {LeanPlan4Codec} from "../../contracts/lean/LeanPlan4Codec.sol";
import {Leg} from "../../contracts/lean/LeanPools3.sol";
import {LeanPools4} from "../../contracts/lean/LeanPools4.sol";
import {LeanSizer3, Sized} from "../../contracts/lean/LeanSizer3.sol";
import {ChainAt, LeanSizerN} from "../../contracts/lean/LeanSizerN.sol";
import {LeanToken} from "./LeanMocks.sol";
import {MockAero3Pool, MockAeroFactory3, MockCl3Pool, MockPoolKey3, MockPoolManager3, MockWeth3} from "./Lean3Mocks.sol";
import {HostileCl4Pool, MockHooked4Pool, MockSwapHook4} from "./Lean4Mocks.sol";

/// What `run` sizes a plan at, computed as `run` computes it: the same loads,
/// and on two hops `LeanSizer3`, the reference `run`'s `LeanSizer4` must
/// equal. Every test that checks a trade against it, here and on the Base
/// fork, checks the two agree. Read before the trade, in the same block.
contract Sizer4Harness {
    function size(bytes calldata plan, uint256 weiPerGas) external view returns (Sized memory s, uint256 cached) {
        Leg[] memory legs;
        (legs, cached) = _load(plan);
        uint256 cap = LeanPlan4Codec.cap(plan);
        uint256 rate = LeanPlan4Codec.rate(plan);
        uint256 maxSteps = LeanPlan4Codec.maxSteps(plan);
        if (legs.length == 2) s = LeanSizer3.size(legs[0], legs[1], cap, weiPerGas, rate, maxSteps);
        else s = LeanSizerN.size(legs, cap, weiPerGas, rate, maxSteps);
    }

    /// The route's exact output at `x`, every leg walked, for a brute-force
    /// search of the best size.
    function chainAt(bytes calldata plan, uint256 x) external view returns (ChainAt memory) {
        (Leg[] memory legs,) = _load(plan);
        return LeanSizerN.evaluate(legs, x, LeanPlan4Codec.maxSteps(plan));
    }

    function _load(bytes calldata plan) private view returns (Leg[] memory legs, uint256 cached) {
        uint256 n = LeanPlan4Codec.check(plan);
        legs = new Leg[](n);
        address tokenIn = LeanPlan4Codec.start(plan);
        for (uint256 i; i < n; ++i) {
            (bool ok, bool stored) = LeanPools4.load(plan, i, tokenIn, legs[i]);
            require(ok, "unsupported");
            if (stored) cached |= 1 << i;
            tokenIn = LeanPlan4Codec.tokenOut(plan, i);
        }
    }
}

/// P0-1: the fourth lean executor's run path, against pools that price as the
/// venues do. No lender: hop 0's pool pays first and is paid back from what
/// the route returns, inside its own callback (or, for v4, inside one unlock).
/// Each trade is checked against the size and output the executor's own
/// sizer predicts, and the executor keeps nothing.
contract LeanExecutor4RunTest is Test {
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address constant POOL_MANAGER = 0x498581fF718922c3f8e6A244956aF099B2652b2b;
    address constant SWAP_HOOK = 0xC0ed888AfE87ed1AcF01D9f19bB850159e3ce434;
    uint256 constant Q96 = 1 << 96;

    bytes32 constant TRADED = keccak256("Traded(address,address,uint256,uint256,uint256,uint8,uint8,uint8)");
    bytes32 constant NO_TRADE = keccak256("NoTrade(address,uint8,uint8)");

    uint128 constant L = 1e21;
    uint128 constant CAP = 5e18;
    /// The tail after the floor, and the mocks' first writes.
    uint32 constant OVERHEAD = 40_000;
    uint32 constant SWAP_GAS = 300_000;
    uint64 constant L1_BOUND = 3e9;

    address owner = address(0xA11CE);
    address trader = address(0xB0B);
    address recipient = address(0xCAFE);
    LeanToken weth;
    LeanToken usdc;
    LeanToken x;
    LeanToken y;
    LeanToken z;
    MockPoolManager3 manager;
    MockSwapHook4 hook;
    MockAeroFactory3 factory = new MockAeroFactory3();
    Sizer4Harness sizer = new Sizer4Harness();
    LeanExecutor4 lean;

    struct Terms {
        address start;
        uint128 cap;
        uint128 rate;
        uint32 overhead;
        uint32 swapGas;
        uint32 hookSaving;
        uint64 l1Bound;
        uint64 minNet;
        uint8 maxSteps;
    }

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
        address start;
        uint256 amountIn;
        uint256 out;
        uint256 costWei;
        uint8 steps;
        uint8 flags;
        uint8 cached;
        bool noTrade;
        uint8 reason;
    }

    function setUp() public {
        vm.etch(WETH, address(new MockWeth3()).code);
        vm.etch(USDC, address(new LeanToken()).code);
        weth = LeanToken(WETH);
        usdc = LeanToken(USDC);
        x = new LeanToken();
        y = new LeanToken();
        z = new LeanToken();
        vm.etch(POOL_MANAGER, address(new MockPoolManager3()).code);
        manager = MockPoolManager3(POOL_MANAGER);
        vm.etch(SWAP_HOOK, address(new MockSwapHook4()).code);
        hook = MockSwapHook4(SWAP_HOOK);
        LeanToken[5] memory all = [weth, usdc, x, y, z];
        for (uint256 i; i < 5; i++) {
            all[i].mint(POOL_MANAGER, 1e40);
        }
        // The ETH behind the WETH minted, and PoolManager's native holdings.
        vm.deal(WETH, 1e30);
        vm.deal(POOL_MANAGER, 1e30);
        lean = new LeanExecutor4(owner, trader, recipient);
        vm.txGasPrice(10_000_000);
    }

    // ---- building routes ----

    function terms() internal pure returns (Terms memory) {
        return Terms(WETH, CAP, 0, OVERHEAD, SWAP_GAS, 0, L1_BOUND, 1, 8);
    }

    function encode(Terms memory t, H[] memory hs) internal view returns (bytes memory p) {
        p = abi.encodePacked(uint8(hs.length), t.start, t.cap, uint40(block.timestamp + 10), t.rate, t.overhead);
        p = abi.encodePacked(p, t.swapGas, t.hookSaving, t.l1Bound, t.minNet, t.maxSteps);
        for (uint256 i; i < hs.length; i++) {
            p = abi.encodePacked(p, hs[i].kind, hs[i].pool, hs[i].tokenOut, hs[i].fee, hs[i].spacing, hs[i].crossGas);
        }
    }

    function two(H memory a, H memory b) internal pure returns (H[] memory hs) {
        hs = new H[](2);
        (hs[0], hs[1]) = (a, b);
    }

    /// A concentrated pool of `shape` (0 Uniswap, 1 Pancake) on which `a` is
    /// priced at 1.0001^t in `b`.
    function cl(LeanToken a, LeanToken b, int24 t, uint8 shape, uint24 fee, int24 spacing)
        internal
        returns (MockCl3Pool p)
    {
        p = new MockCl3Pool(address(a), address(b), shape, address(a) < address(b) ? t : -t, L, fee, spacing);
        a.mint(address(p), 1e40);
        b.mint(address(p), 1e40);
    }

    /// An Aerodrome volatile pool holding 1e24 of `a`, which it prices at
    /// 1.0001^t in `b`, charging `bps`.
    function aero(LeanToken a, LeanToken b, int24 t, uint256 bps) internal returns (MockAero3Pool p) {
        uint160 s = TickMath.getSqrtRatioAtTick(t);
        uint256 ra = 1e24;
        uint256 rb = FullMath.mulDiv(FullMath.mulDiv(ra, s, Q96), s, Q96);
        (uint256 r0, uint256 r1) = address(a) < address(b) ? (ra, rb) : (rb, ra);
        p = new MockAero3Pool(address(a), address(b), factory, r0, r1);
        factory.setFee(address(p), bps);
        a.mint(address(p), ra);
        b.mint(address(p), rb);
    }

    /// A Slipstream pool under the hook, `a` at 1.0001^t in `b`, its block's
    /// first swap paying `twapFee`.
    function hooked(LeanToken a, LeanToken b, int24 t, uint24 twapFee, int24 spacing)
        internal
        returns (MockHooked4Pool p)
    {
        p = new MockHooked4Pool(address(a), address(b), hook, address(a) < address(b) ? t : -t, L, spacing);
        hook.setTwapFee(address(p), twapFee);
        a.mint(address(p), 1e40);
        b.mint(address(p), 1e40);
    }

    /// A v4 pool, `a` at 1.0001^t in `b`. `native`: WETH is native ETH,
    /// always currency0.
    function v4(LeanToken a, LeanToken b, int24 t, uint24 fee, int24 spacing, bool native)
        internal
        returns (MockPoolKey3 memory key)
    {
        if (native) {
            bool aIsEth = address(a) == WETH;
            key = MockPoolKey3(address(0), aIsEth ? address(b) : address(a), fee, spacing, address(0));
            manager.initialize(key, aIsEth ? t : -t, L);
        } else {
            bool aFirst = address(a) < address(b);
            key = MockPoolKey3(aFirst ? address(a) : address(b), aFirst ? address(b) : address(a), fee, spacing, address(0));
            manager.initialize(key, aFirst ? t : -t, L);
        }
    }

    /// WETH sold dear for x on Uniswap v3, bought back cheap on Pancake.
    function clRoute() internal returns (MockCl3Pool sell, MockCl3Pool buy, H[] memory hs) {
        sell = cl(weth, x, 6_120, 0, 500, 60);
        buy = cl(weth, x, 6_000, 1, 100, 60);
        hs = two(H(0, address(sell), address(x), 500, 60, 30_000), H(1, address(buy), WETH, 100, 60, 30_000));
    }

    // ---- running and checking ----

    function run(bytes memory p) internal returns (Seen memory s) {
        vm.recordLogs();
        vm.prank(trader);
        lean.run(p);
        Vm.Log[] memory logs = vm.getRecordedLogs();
        for (uint256 i; i < logs.length; i++) {
            if (logs[i].emitter != address(lean)) continue;
            assertEq(address(uint160(uint256(logs[i].topics[1]))), trader, "the sender is the trader");
            if (logs[i].topics[0] == TRADED) {
                s.traded = true;
                (s.start, s.amountIn, s.out, s.costWei, s.steps, s.flags, s.cached) =
                    abi.decode(logs[i].data, (address, uint256, uint256, uint256, uint8, uint8, uint8));
            } else if (logs[i].topics[0] == NO_TRADE) {
                s.noTrade = true;
                (s.reason, s.steps) = abi.decode(logs[i].data, (uint8, uint8));
            }
        }
    }

    function tryRun(bytes memory p) internal returns (bool ok, bytes memory why) {
        vm.prank(trader);
        (ok, why) = address(lean).call(abi.encodeCall(LeanExecutor4.run, (p)));
    }

    /// Traded at the size and output the sizer predicted, the gross paid to
    /// the recipient, nothing kept.
    function assertTradedAsSized(Seen memory s, Sized memory want, LeanToken start) internal view {
        assertTrue(s.traded, "traded");
        assertGt(want.size, 0, "a size");
        assertEq(s.start, address(start), "the start token");
        assertEq(s.amountIn, want.size, "the sizer's size");
        assertEq(s.out, want.out, "the swaps paid the sizer's quote");
        assertEq(start.balanceOf(recipient), want.out - want.size, "the gross, to the recipient");
        assertNothingHeld();
    }

    function assertNothingHeld() internal view {
        LeanToken[5] memory all = [weth, usdc, x, y, z];
        for (uint256 i; i < 5; i++) {
            assertEq(all[i].balanceOf(address(lean)), 0, "no token left");
        }
        assertEq(address(lean).balance, 0, "no ETH left: every wei wrapped");
        assertEq(manager.nonzeroDeltas(), 0, "PoolManager settled");
        assertFalse(manager.unlocked());
    }

    function expectNoTransferTo(LeanToken token, address to) internal {
        vm.expectCall(address(token), abi.encodeWithSelector(LeanToken.transfer.selector, to), 0);
    }

    // ---- two hops, no lender ----

    function testTwoClHopsFlashSwapAtTheSizersSize() public {
        (MockCl3Pool sell, MockCl3Pool buy, H[] memory hs) = clRoute();
        bytes memory p = encode(terms(), hs);
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
        assertEq(weth.balanceOf(address(sell)), 1e40 + want.size, "hop 0 was paid exactly the size");
        assertEq(sell.swaps() + buy.swaps(), 2, "two swaps, no loan");
    }

    function testAPancakeHopZeroFlashesThroughItsOwnCallback() public {
        MockCl3Pool sell = cl(weth, x, 6_120, 1, 500, 60);
        MockCl3Pool buy = cl(weth, x, 6_000, 0, 100, 60);
        bytes memory p =
            encode(terms(), two(H(1, address(sell), address(x), 500, 60, 30_000), H(0, address(buy), WETH, 100, 60, 30_000)));
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        vm.expectCall(address(lean), abi.encodeWithSelector(LeanExecutor4.pancakeV3SwapCallback.selector), 1);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
    }

    function testAnAerodromeHopZeroFlashesThroughItsHook() public {
        MockAero3Pool sell = aero(weth, x, 6_120, 30);
        MockCl3Pool buy = cl(weth, x, 6_000, 0, 100, 60);
        bytes memory p =
            encode(terms(), two(H(2, address(sell), address(x), 3_000, 0, 0), H(0, address(buy), WETH, 100, 60, 30_000)));
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        vm.expectCall(address(lean), abi.encodeWithSelector(LeanExecutor4.hook.selector, address(lean)), 1);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
        assertEq(weth.balanceOf(address(sell)), 1e24 + want.size, "the pool was paid the size inside its hook");
    }

    /// P0-1c: no `factory()`, no `getFee`, no `getAmountOut`: the out comes
    /// from the reserves `run` read and the plan's fee.
    function testAnAerodromeHopReadsOnlyItsReserves() public {
        MockCl3Pool sell = cl(weth, x, 6_120, 0, 500, 60);
        MockAero3Pool buy = aero(weth, x, 6_000, 30);
        bytes memory p =
            encode(terms(), two(H(0, address(sell), address(x), 500, 60, 30_000), H(2, address(buy), WETH, 3_000, 0, 0)));
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        vm.expectCall(address(buy), abi.encodeWithSignature("factory()"), 0);
        vm.expectCall(address(buy), abi.encodeWithSelector(MockAero3Pool.getAmountOut.selector), 0);
        vm.expectCall(address(factory), abi.encodeWithSelector(MockAeroFactory3.getFee.selector), 0);
        // And hop 0 pays its x straight into the Aerodrome pool.
        expectNoTransferTo(x, address(lean));
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
    }

    /// The plan's Aerodrome fee is trusted: below the pool's, the out asked
    /// for breaks its product; rounded up, the pool keeps the difference.
    function testTheAerodromeFeeMustBeRoundedUp() public {
        MockAero3Pool sell = aero(weth, x, 6_120, 30);
        MockCl3Pool buy = cl(weth, x, 6_000, 0, 100, 60);
        H memory b = H(0, address(buy), WETH, 100, 60, 30_000);
        (bool ok, bytes memory why) = tryRun(encode(terms(), two(H(2, address(sell), address(x), 2_999, 0, 0), b)));
        assertFalse(ok, "a fee under the pool's fails its K check");
        assertEq(keccak256(why), keccak256(abi.encodeWithSignature("Error(string)", "K")));
        bytes memory p = encode(terms(), two(H(2, address(sell), address(x), 3_001, 0, 0), b));
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
    }

    // ---- v4: one unlock, netted junctions ----

    function testTwoV4HopsInOneCurrencyNetInsidePoolManager() public {
        v4(weth, x, 6_120, 3_000, 60, false);
        v4(weth, x, 6_000, 500, 10, false);
        bytes memory p = encode(
            terms(), two(H(3, address(0), address(x), 3_000, 60, 25_000), H(3, address(0), WETH, 500, 10, 25_000))
        );
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        // x nets between the hops, and WETH between the last hop and hop 0:
        // nothing is settled, and only the profit is taken.
        vm.expectCall(POOL_MANAGER, abi.encodeWithSelector(MockPoolManager3.settle.selector), 0);
        vm.expectCall(POOL_MANAGER, abi.encodeWithSelector(MockPoolManager3.sync.selector), 0);
        vm.expectCall(POOL_MANAGER, abi.encodeWithSelector(MockPoolManager3.take.selector), 1);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
    }

    function testTwoNativeV4HopsNetAndOnlyTheProfitIsWrapped() public {
        v4(weth, x, 6_120, 3_000, 60, true);
        v4(weth, x, 6_000, 500, 10, true);
        bytes memory p = encode(
            terms(), two(H(5, address(0), address(x), 3_000, 60, 25_000), H(5, address(0), WETH, 500, 10, 25_000))
        );
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        uint256 managerEth = POOL_MANAGER.balance;
        vm.expectCall(POOL_MANAGER, abi.encodeWithSelector(MockPoolManager3.settle.selector), 0);
        vm.expectCall(POOL_MANAGER, abi.encodeWithSelector(MockPoolManager3.take.selector), 1);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
        assertEq(managerEth - POOL_MANAGER.balance, want.out - want.size, "only the profit left PoolManager, as ETH");
    }

    function testAV4HopZeroThenAClHopSettlesTheDebtOnce() public {
        v4(weth, x, 6_120, 3_000, 60, false);
        MockCl3Pool buy = cl(weth, x, 6_000, 0, 500, 60);
        bytes memory p = encode(
            terms(), two(H(3, address(0), address(x), 3_000, 60, 25_000), H(0, address(buy), WETH, 500, 60, 30_000))
        );
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        vm.expectCall(POOL_MANAGER, abi.encodeWithSelector(MockPoolManager3.settle.selector), 1);
        vm.expectCall(POOL_MANAGER, abi.encodeWithSelector(MockPoolManager3.take.selector), 1);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
    }

    function testAClHopZeroFlashesIntoAV4Hop() public {
        MockCl3Pool sell = cl(weth, x, 6_120, 1, 500, 60);
        v4(weth, x, 6_000, 3_000, 60, false);
        bytes memory p = encode(
            terms(), two(H(1, address(sell), address(x), 500, 60, 30_000), H(3, address(0), WETH, 3_000, 60, 25_000))
        );
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
        assertEq(weth.balanceOf(address(sell)), 1e40 + want.size, "hop 0 paid from the v4 hop's output");
    }

    function testAV4HopZeroPaysAnAerodromeHopStraightFromPoolManager() public {
        v4(weth, x, 6_120, 3_000, 60, false);
        MockAero3Pool buy = aero(weth, x, 6_000, 30);
        bytes memory p = encode(
            terms(), two(H(3, address(0), address(x), 3_000, 60, 25_000), H(2, address(buy), WETH, 3_000, 0, 0))
        );
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        expectNoTransferTo(x, address(lean));
        vm.expectCall(POOL_MANAGER, abi.encodeWithSelector(MockPoolManager3.take.selector, address(x), address(buy)), 1);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
    }

    function testANativeV4HopZeroSellsEthAndSettlesItAtTheEnd() public {
        v4(weth, x, 6_120, 3_000, 10, true);
        MockCl3Pool buy = cl(weth, x, 6_000, 0, 500, 60);
        bytes memory p = encode(
            terms(), two(H(5, address(0), address(x), 3_000, 10, 25_000), H(0, address(buy), WETH, 500, 60, 30_000))
        );
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        uint256 managerEth = POOL_MANAGER.balance;
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
        assertEq(POOL_MANAGER.balance, managerEth + want.size, "hop 0's debt settled in ETH");
    }

    function testANativeV4LastHopBuysEthAndWrapsIt() public {
        MockCl3Pool sell = cl(weth, x, 6_120, 0, 500, 60);
        v4(weth, x, 6_000, 3_000, 10, true);
        bytes memory p = encode(
            terms(), two(H(0, address(sell), address(x), 500, 60, 30_000), H(5, address(0), WETH, 3_000, 10, 25_000))
        );
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        uint256 managerEth = POOL_MANAGER.balance;
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
        assertEq(managerEth - POOL_MANAGER.balance, want.out, "the last hop paid in ETH, wrapped here");
    }

    function testAV4DeltaOfTheWrongSignReverts() public {
        v4(weth, x, 6_120, 3_000, 60, false);
        MockCl3Pool buy = cl(weth, x, 6_000, 0, 500, 60);
        bytes memory p = encode(
            terms(), two(H(3, address(0), address(x), 3_000, 60, 25_000), H(0, address(buy), WETH, 500, 60, 30_000))
        );
        manager.setFlipDelta(true);
        vm.expectRevert(LeanExecutor4.V4Delta.selector);
        vm.prank(trader);
        lean.run(p);
    }

    // ---- the hooked Slipstream pool (P0-1d, P0-7) ----

    function hookedRoute(Terms memory t, uint24 planFee) internal returns (MockHooked4Pool buy, bytes memory p) {
        MockCl3Pool sell = cl(weth, x, 6_120, 0, 500, 60);
        buy = hooked(weth, x, 6_000, 500, 50);
        p = encode(t, two(H(0, address(sell), address(x), 500, 60, 30_000), H(6, address(buy), WETH, planFee, 50, 45_000)));
    }

    function testAHookedHopAsItsBlocksFirstSwapReadsTheFee() public {
        (MockHooked4Pool buy, bytes memory p) = hookedRoute(terms(), 0);
        (Sized memory want, uint256 cached) = sizer.size(p, tx.gasprice);
        assertEq(cached, 0);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
        assertEq(s.cached, 0, "the block's first swap on the pool");
        assertEq(hook.blockFee(address(buy), block.number), 500, "which fixed the block's fee");
        assertEq(hook.firstSwaps(), 1);
    }

    function testAHookedHopAfterItsBlocksFirstSwapPaysTheCachedFee() public {
        (MockHooked4Pool buy, bytes memory p) = hookedRoute(terms(), 0);
        // An earlier swap this block fixed the fee at 100; the TWAP would now give 3,000.
        hook.setTwapFee(address(buy), 3_000);
        hook.setBlockFee(address(buy), block.number, 100);
        (Sized memory want, uint256 cached) = sizer.size(p, tx.gasprice);
        assertEq(cached, 2, "hop 1 cached");
        vm.expectCall(address(buy), abi.encodeWithSelector(MockHooked4Pool.fee.selector), 0);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
        assertEq(s.cached, 2, "reported");
        assertEq(hook.firstSwaps(), 0);
        // The cache is the block's: in the next, the pool is the first again.
        assertEq(hook.blockFee(address(buy), block.number + 1), 0);
    }

    function testAnUncachedHookedHopTakesThePlansFeeWithoutReadingIt() public {
        (, bytes memory p) = hookedRoute(terms(), 500);
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        vm.expectCall(address(0), abi.encodeWithSelector(MockHooked4Pool.fee.selector), 0);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
    }

    function testACachedFeeOfAMillionPipsIsUnsupported() public {
        (MockHooked4Pool buy, bytes memory p) = hookedRoute(terms(), 0);
        hook.setBlockFee(address(buy), block.number, 1_000_000);
        Seen memory s = run(p);
        assertTrue(s.noTrade);
        assertEq(s.reason, lean.UNSUPPORTED());
        assertEq(buy.swaps(), 0);
    }

    /// P0-7: the plan prices each hooked hop as its block's first swap; a hop
    /// whose fee the hook has already cached gets `hookSaving` off the gas the
    /// floor predicts. So at one bid, the same trade clears when cached and is
    /// refused before swapping when not.
    function testHookSavingClearsACachedHookedHopAtABidTheFirstSwapCannot() public {
        Terms memory t = terms();
        (MockHooked4Pool buy, bytes memory p) = hookedRoute(t, 500);
        hook.setBlockFee(address(buy), block.number, 500);
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        uint256 profit = want.out - want.size;
        uint256 snap = vm.snapshotState();
        run(p);
        uint256 used = vm.lastCallGas().gasTotalUsed;
        vm.revertToState(snap);

        // The first swap's figure is three times the gas really used, and the
        // saving all but half of that use.
        t.swapGas = uint32(used * 3);
        t.hookSaving = uint32(used * 5 / 2);
        t.l1Bound = 0;
        p = encode(t, two(
            H(0, LeanPlan4Codec_pool0(p), address(x), 500, 60, 30_000), H(6, address(buy), WETH, 500, 50, 45_000)
        ));
        uint256 price = profit / (used * 3 / 2 + OVERHEAD);

        snap = vm.snapshotState();
        vm.txGasPrice(price);
        Seen memory s = run(p);
        assertTrue(s.traded, "cached: the floor predicted the second swap's gas");
        assertEq(s.cached, 2);
        vm.revertToState(snap);

        hook.setBlockFee(address(buy), block.number, 0);
        vm.txGasPrice(price);
        s = run(p);
        assertTrue(s.noTrade, "uncached: the first swap's gas misses the floor");
        assertEq(s.reason, lean.BELOW_FLOOR());
        assertEq(buy.swaps(), 0);
    }

    /// Hop 0's pool, as a plan names it.
    function LeanPlan4Codec_pool0(bytes memory p) internal pure returns (address a) {
        assembly {
            a := shr(96, mload(add(p, add(32, 88))))
        }
    }

    // ---- three and four hops (P0-1b) ----

    function threeHops() internal returns (bytes memory) {
        MockCl3Pool a = cl(weth, x, 3_060, 0, 500, 60);
        MockAero3Pool b = aero(x, y, 3_060, 30);
        MockCl3Pool c = cl(y, weth, -6_000, 1, 100, 60);
        H[] memory hs = new H[](3);
        hs[0] = H(0, address(a), address(x), 500, 60, 30_000);
        hs[1] = H(2, address(b), address(y), 3_000, 0, 0);
        hs[2] = H(1, address(c), WETH, 100, 60, 30_000);
        return encode(terms(), hs);
    }

    function netAt(bytes memory p, uint256 at) internal view returns (int256) {
        ChainAt memory c = sizer.chainAt(p, at);
        if (!c.ok) return type(int256).min;
        return int256(c.out) - int256(at) - int256(c.crossGas * tx.gasprice);
    }

    /// A brute-force optimum: 64 points over the cap, then 64 around the best.
    function bestNet(bytes memory p, uint256 cap) internal view returns (int256 best) {
        uint256 bestX;
        for (uint256 k = 1; k <= 64; k++) {
            int256 n = netAt(p, cap * k / 64);
            if (n > best) (best, bestX) = (n, cap * k / 64);
        }
        uint256 lo = bestX > cap / 64 ? bestX - cap / 64 : 1;
        for (uint256 k; k <= 64; k++) {
            uint256 at = lo + (cap / 32) * k / 64;
            if (at > cap) break;
            int256 n = netAt(p, at);
            if (n > best) best = n;
        }
    }

    function testThreeHopsTradeWithinATenthOfAPercentOfTheBestNet() public {
        bytes memory p = threeHops();
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        int256 best = bestNet(p, CAP);
        int256 got = int256(want.out) - int256(want.size) - int256(want.crossGas * tx.gasprice);
        assertGt(best, 0);
        assertGe(got * 1000, best * 999, "the search's size nets within 0.1% of the brute-force best");
        // x goes from hop 0 straight into the Aerodrome pool.
        expectNoTransferTo(x, address(lean));
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
    }

    function testFourHopsOfEveryKindTradeInsideOneUnlock() public {
        v4(weth, x, 2_000, 3_000, 60, false);
        MockHooked4Pool h = hooked(x, y, 2_000, 500, 50);
        MockCl3Pool c = cl(y, z, 2_000, 1, 100, 60);
        MockAero3Pool a = aero(z, weth, -5_880, 30);
        H[] memory hs = new H[](4);
        hs[0] = H(3, address(0), address(x), 3_000, 60, 25_000);
        hs[1] = H(6, address(h), address(y), 0, 50, 45_000);
        hs[2] = H(1, address(c), address(z), 100, 60, 30_000);
        hs[3] = H(2, address(a), WETH, 3_000, 0, 0);
        bytes memory p = encode(terms(), hs);
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        int256 best = bestNet(p, CAP);
        int256 got = int256(want.out) - int256(want.size) - int256(want.crossGas * tx.gasprice);
        assertGe(got * 1000, best * 999, "within 0.1% of the best");
        // Pancake pays z straight into the Aerodrome pool.
        expectNoTransferTo(z, address(lean));
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
    }

    /// The search halves its bracket when a leg would walk past the step
    /// limit, and flags it.
    function testAThreeHopSizeHeldAtTheStepLimitIsFlagged() public {
        MockCl3Pool a = cl(weth, x, 3_060, 0, 500, 10);
        int24 near = address(weth) < address(x) ? int24(3_040) : int24(-3_040);
        a.setTick(near - (near % 10), 0);
        MockAero3Pool b = aero(x, y, 3_060, 30);
        MockCl3Pool c = cl(y, weth, -6_000, 1, 100, 60);
        H[] memory hs = new H[](3);
        hs[0] = H(0, address(a), address(x), 500, 10, 30_000);
        hs[1] = H(2, address(b), address(y), 3_000, 0, 0);
        hs[2] = H(1, address(c), WETH, 100, 60, 30_000);
        Terms memory t = terms();
        t.maxSteps = 1;
        bytes memory p = encode(t, hs);
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
        assertEq(s.flags & 2, 2, "truncated");
    }

    /// The step limit is the whole trade's, as `LeanSizer3`'s and as the
    /// runtime's gas limit counts it: with a boundary in reach on two hops and
    /// `maxSteps` 2, the trade crosses one, not one on each.
    function testTheStepLimitIsTheWholeTradesNotEachHops() public {
        MockCl3Pool a = cl(weth, x, 3_060, 0, 500, 10);
        MockAero3Pool b = aero(x, y, 3_060, 30);
        MockCl3Pool c = cl(y, weth, -6_000, 1, 100, 10);
        // An initialized boundary 20 ticks into each concentrated hop's move.
        a.setTick(address(weth) < address(x) ? int24(3_040) : int24(-3_040), 0);
        c.setTick(address(y) < address(weth) ? int24(-6_020) : int24(6_020), 0);
        H[] memory hs = new H[](3);
        hs[0] = H(0, address(a), address(x), 500, 10, 30_000);
        hs[1] = H(2, address(b), address(y), 3_000, 0, 0);
        hs[2] = H(1, address(c), WETH, 100, 10, 30_000);
        Terms memory t = terms();
        t.maxSteps = 2;
        bytes memory p = encode(t, hs);
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        assertLe(want.steps, 1, "one crossing in all");
        assertEq(want.flags & 2, 2, "held at the limit");
        // With a budget per hop, both boundaries would have been crossed.
        assertEq(sizer.chainAt(p, want.size * 2).ok, false, "past the limit is refused");
        Seen memory s = run(p);
        assertTradedAsSized(s, want, weth);
        assertLe(s.steps, 1);
    }

    // ---- the floor ----

    function testAUsdcStartChargesItsGasAtTheRateRoundedUp() public {
        MockCl3Pool sell = cl(usdc, x, 6_120, 1, 500, 60);
        MockCl3Pool buy = cl(usdc, x, 6_000, 0, 100, 60);
        Terms memory t = terms();
        (t.start, t.cap, t.rate) = (USDC, 12_000e6, 3_150_000_000);
        bytes memory p =
            encode(t, two(H(1, address(sell), address(x), 500, 60, 30_000), H(0, address(buy), USDC, 100, 60, 30_000)));
        vm.txGasPrice(1e9);
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        Seen memory s = run(p);
        assertTradedAsSized(s, want, usdc);
        assertEq(s.flags & 1, 1, "held at the cap");
        uint256 cost = (s.costWei * 3_150_000_000 + 1e18 - 1) / 1e18;
        assertGe(s.out - s.amountIn, cost + 1);
    }

    function testAFloorMissedOnTheRealGasReverts() public {
        (,, H[] memory hs) = clRoute();
        Terms memory t = terms();
        (t.overhead, t.swapGas, t.l1Bound, t.minNet) = (0, 0, 0, 0);
        bytes memory p = encode(t, hs);
        (Sized memory want,) = sizer.size(p, tx.gasprice);
        uint256 snap = vm.snapshotState();
        run(p);
        uint256 used = vm.lastCallGas().gasTotalUsed;
        vm.revertToState(snap);
        // At this bid the gas really used costs about 1.4 times the profit;
        // the plan predicted none of the swaps' share of it.
        vm.txGasPrice((want.out - want.size) * 7 / (used * 5));
        (bool ok, bytes memory why) = tryRun(p);
        assertFalse(ok, "the real gas misses the floor");
        assertEq(bytes4(why), LeanExecutor4.Floor.selector);
    }

    function testTheFloorCountsGasAtTheTransactionsPrice() public {
        (MockCl3Pool sell, MockCl3Pool buy, H[] memory hs) = clRoute();
        vm.txGasPrice(1e13);
        Seen memory s = run(encode(terms(), hs));
        assertTrue(s.noTrade);
        assertEq(s.reason, lean.BELOW_FLOOR());
        assertEq(sell.swaps() + buy.swaps(), 0, "nothing swapped");
    }

    /// Whatever the gas price, a trade let through nets at least its own
    /// cost, and that cost covers all the gas the call used, counting none
    /// that the 63/64 rule held back.
    function testFuzz_NetNeverBelowTheCostAtAnyGasPrice(uint64 price) public {
        price = uint64(bound(price, 1, 5e12));
        (,, H[] memory hs) = clRoute();
        bytes memory p = encode(terms(), hs);
        vm.txGasPrice(price);
        Seen memory s = run(p);
        uint256 used = vm.lastCallGas().gasTotalUsed;
        if (!s.traded) {
            assertEq(s.reason, lean.BELOW_FLOOR());
            return;
        }
        uint256 gross = s.out - s.amountIn;
        assertGe(gross, s.costWei + 1, "net of the floor's cost, and minNet");
        assertGe(s.costWei, uint256(price) * used + L1_BOUND, "the cost covers the gas the call used");
        assertLe(s.costWei, uint256(price) * (used + OVERHEAD) + L1_BOUND, "and counts no held-back gas");
        assertEq(weth.balanceOf(recipient), gross);
    }

    function testNoGapIsNoTradeAndSwapsNothing() public {
        MockCl3Pool one = cl(weth, x, 6_000, 0, 500, 60);
        MockCl3Pool other = cl(weth, x, 6_000, 1, 100, 60);
        Seen memory s = run(
            encode(terms(), two(H(0, address(one), address(x), 500, 60, 30_000), H(1, address(other), WETH, 100, 60, 30_000)))
        );
        assertTrue(s.noTrade);
        assertEq(s.reason, lean.NO_GAP());
        assertEq(one.swaps() + other.swaps(), 0);
    }

    function testAPoolPayingLessThanItReportsReverts() public {
        (,, H[] memory hs) = clRoute();
        bytes memory p = encode(terms(), hs);
        x.setShort(true);
        (bool ok,) = tryRun(p);
        assertFalse(ok);
    }

    // ---- callbacks ----

    function hostile(uint8 mode) internal returns (bytes memory) {
        HostileCl4Pool bad = new HostileCl4Pool(WETH, address(x), mode);
        x.mint(address(bad), 1e40);
        // x buys 1.0001^120 WETH here; the hostile pool trades about 1:1.
        MockCl3Pool buy = cl(weth, x, -120, 0, 100, 60);
        return encode(terms(), two(H(0, address(bad), address(x), 100, 60, 30_000), H(0, address(buy), WETH, 100, 60, 30_000)));
    }

    /// P0-1f: a hop 0 callback runs only the plan `run` was given.
    function testAPlanAlteredInTheCallbackIsRefused() public {
        bytes memory p = hostile(0);
        vm.expectRevert(LeanExecutor4.UnexpectedCallback.selector);
        vm.prank(trader);
        lean.run(p);
    }

    function testHopZeroCallingBackTwiceIsRefused() public {
        bytes memory p = hostile(1);
        vm.expectRevert(LeanExecutor4.UnexpectedCallback.selector);
        vm.prank(trader);
        lean.run(p);
    }

    function testHopZeroTakingLessThanTheSizeReverts() public {
        bytes memory p = hostile(2);
        vm.expectRevert(LeanExecutor4.PartialFill.selector);
        vm.prank(trader);
        lean.run(p);
    }

    function testEveryCallbackOutsideATradeReverts() public {
        (,, H[] memory hs) = clRoute();
        bytes memory p = encode(terms(), hs);
        vm.expectRevert(LeanExecutor4.UnexpectedCallback.selector);
        lean.uniswapV3SwapCallback(1, -1, p);
        vm.expectRevert(LeanExecutor4.UnexpectedCallback.selector);
        lean.pancakeV3SwapCallback(-1, 1, p);
        vm.expectRevert(LeanExecutor4.UnexpectedCallback.selector);
        lean.hook(address(lean), 0, 1, p);
        vm.expectRevert(LeanExecutor4.UnexpectedCallback.selector);
        vm.prank(POOL_MANAGER);
        lean.unlockCallback(p);
        vm.expectRevert(LeanExecutor4.UnexpectedCallback.selector);
        lean.unlockCallback(p);
    }

    /// ETH reaches the executor only from WETH's withdraw and PoolManager's
    /// take, and WETH9 pays with `transfer`'s 2,300 gas.
    function testOnlyWethAndPoolManagerMaySendEth() public {
        vm.deal(address(this), 3 ether);
        (bool ok,) = address(lean).call{value: 1}("");
        assertFalse(ok, "a stranger's ETH is refused");
        vm.prank(WETH);
        (ok,) = address(lean).call{value: 1, gas: 2_300}("");
        assertTrue(ok, "WETH's, under transfer's stipend");
        vm.prank(POOL_MANAGER);
        (ok,) = address(lean).call{value: 1}("");
        assertTrue(ok, "PoolManager's");
    }

    // ---- access ----

    function testExpiredRevertsBeforeAnyRead() public {
        (,, H[] memory hs) = clRoute();
        bytes memory p = encode(terms(), hs);
        vm.warp(block.timestamp + 11);
        vm.expectRevert(abi.encodeWithSelector(LeanExecutor4.Expired.selector, block.timestamp - 1, block.timestamp));
        vm.prank(trader);
        lean.run(p);
    }

    function testNotTraderAndCircuitRevert() public {
        (,, H[] memory hs) = clRoute();
        bytes memory p = encode(terms(), hs);
        vm.expectRevert(LeanExecutor4.NotTrader.selector);
        lean.run(p);
        vm.prank(owner);
        lean.tripCircuit();
        vm.expectRevert(LeanExecutor4.CircuitOpen.selector);
        vm.prank(trader);
        lean.run(p);
    }

    function testAPlanNotEndingInItsStartReverts() public {
        (,, H[] memory hs) = clRoute();
        Terms memory t = terms();
        t.start = USDC;
        vm.expectRevert(BadPlan.selector);
        vm.prank(trader);
        lean.run(encode(t, hs));
    }
}
