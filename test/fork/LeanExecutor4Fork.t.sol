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

/// `tx.gasprice` as a call of the test's own sees it. Under `isolate` forge
/// runs each such call as a transaction priced at zero, and the executor
/// sizes at that price, so the harness must too.
contract GasPriceProbe4 {
    event Price(uint256 weiPerGas);

    function price() external returns (uint256) {
        emit Price(tx.gasprice);
        return tx.gasprice;
    }
}

/// Plans, gas and the checks every fork trade makes, for both forks below.
abstract contract LeanExecutor4ForkBase is Test {
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address constant CBBTC = 0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf;
    bytes32 constant TRADED = keccak256("Traded(address,address,uint256,uint256,uint256,uint8,uint8,uint8)");
    bytes32 constant NO_TRADE = keccak256("NoTrade(address,uint8,uint8)");
    uint256 constant PRICE = 10_000_000;
    uint256 constant L1_BOUND = 3e9;
    /// `gasOverhead` with no lender: the intrinsic gas and calldata (about
    /// 23k), and the tail after the floor.
    uint32 constant OVERHEAD = 40_000;

    struct H {
        uint8 kind;
        address pool;
        address tokenOut;
        uint24 fee;
        int24 spacing;
        uint16 crossGas;
    }

    /// What a run did, and its gas as the receipt counts it: intrinsic gas
    /// and calldata in, the EIP-3529 refund out (`refund`, already taken off).
    struct Seen {
        bool traded;
        uint256 amountIn;
        uint256 out;
        uint256 costWei;
        uint8 steps;
        uint8 cached;
        bool noTrade;
        uint8 reason;
        uint256 gas;
        uint256 refund;
    }

    address recipient = address(0xCAFE);
    LeanExecutor4 lean;
    Sizer4Harness sizer;
    ForkTrigger trigger;
    GasPriceProbe4 probe;
    /// Whether each call of the test's is its own transaction (the fork
    /// profile's `isolate`). Forge then reports its receipt's gas, and prices
    /// it at zero.
    bool isolated;

    /// The archive RPC: the public drpc one the other fork tests use. It is
    /// not read from the environment: B-13 keeps `script/Deploy.s.sol` the
    /// only reader (`scripts/ci/no_shared_env_keys.sh`). When drpc's public
    /// limit bites, point this at another archive RPC locally:
    /// https://base-rpc.publicnode.com serves both blocks these tests fork.
    string constant RPC = "https://base.drpc.org";

    function fork(uint256 blockNumber) internal {
        vm.createSelectFork(RPC, blockNumber);
    }

    function deploy() internal {
        lean = new LeanExecutor4(address(this), address(this), recipient);
        sizer = new Sizer4Harness();
        trigger = new ForkTrigger();
        probe = new GasPriceProbe4();
        probe.price();
        isolated = vm.lastCallGas().gasTotalUsed >= 21_000;
        // The recipient holds WETH, as it does after its first trade: the
        // profit's transfer writes its balance from non-zero, as in
        // production, not from zero (17,100 gas more, once).
        deal(WETH, recipient, 1);
        vm.txGasPrice(PRICE);
    }

    /// The gas price the executor sees in its own call.
    function weiPerGas() internal returns (uint256) {
        vm.txGasPrice(PRICE);
        return probe.price();
    }

    function plan(H[] memory hs, uint128 cap, uint32 swapGas, uint32 hookSaving, uint8 maxSteps)
        internal
        view
        returns (bytes memory p)
    {
        p = abi.encodePacked(uint8(hs.length), WETH, cap, uint40(block.timestamp + 10), uint128(0), OVERHEAD);
        p = abi.encodePacked(p, swapGas, hookSaving, uint64(L1_BOUND), uint64(1), maxSteps);
        for (uint256 i; i < hs.length; i++) {
            p = abi.encodePacked(p, hs[i].kind, hs[i].pool, hs[i].tokenOut, hs[i].fee, hs[i].spacing, hs[i].crossGas);
        }
    }

    function two(H memory a, H memory b) internal pure returns (H[] memory hs) {
        hs = new H[](2);
        (hs[0], hs[1]) = (a, b);
    }

    /// The last call's gas as its transaction's receipt counts it. Isolated,
    /// forge reports exactly that: a no-op call reads 21,189, and a slot set
    /// and cleared again reads its refund already taken off. Otherwise it
    /// reports the call's own gas: the intrinsic gas and calldata are added,
    /// and the refund, capped at a fifth, taken off.
    function gasOf(bytes memory data) internal view returns (uint256 gas, uint256 refund) {
        Vm.Gas memory g = vm.lastCallGas();
        refund = g.gasRefunded > 0 ? uint256(int256(g.gasRefunded)) : 0;
        if (isolated) return (g.gasTotalUsed, refund);
        uint256 used = g.gasTotalUsed + 21_000;
        for (uint256 i; i < data.length; i++) {
            used += data[i] == 0 ? 4 : 16;
        }
        if (refund > used / 5) refund = used / 5;
        gas = used - refund;
    }

    function run(bytes memory p, uint256 gasLimit) internal returns (Seen memory s) {
        bytes memory data = abi.encodeCall(LeanExecutor4.run, (p));
        vm.recordLogs();
        vm.txGasPrice(PRICE);
        if (gasLimit == 0) {
            lean.run(p);
        } else {
            (bool ok,) = address(lean).call{gas: gasLimit}(data);
            assertTrue(ok, "ran within the gas limit");
        }
        (s.gas, s.refund) = gasOf(data);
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
    /// pools as they stood, the gross paid to the recipient, nothing kept, and
    /// the floor charged the gas.
    function check(Seen memory s, Sized memory want, address[] memory tokens, uint256 recipientBefore) internal view {
        assertTrue(s.traded, "traded");
        assertEq(s.amountIn, want.size, "the executor's size is the sizer's");
        assertEq(s.out, want.out, "the pools paid the sizer's quote");
        assertEq(IERC20Fork3(WETH).balanceOf(recipient) - recipientBefore, want.out - want.size, "the gross");
        for (uint256 i; i < tokens.length; i++) {
            assertEq(IERC20Fork3(tokens[i]).balanceOf(address(lean)), 0, "nothing kept");
        }
        assertEq(address(lean).balance, 0, "no ETH kept");
        if (isolated) {
            assertEq(s.costWei, L1_BOUND, "isolated, the call is priced at zero");
        } else {
            // Priced, the floor charged every unit of gas the receipt counts.
            assertGe(s.costWei, s.gas * PRICE + L1_BOUND, "the floor charged all the gas");
        }
    }

    function tokens2(address a, address b) internal pure returns (address[] memory t) {
        t = new address[](2);
        (t[0], t[1]) = (a, b);
    }
}

/// P0-1, on a fork of Base at block 58,230,400 (2026-11-16): `LeanExecutor4`
/// on real pools, the hooked Slipstream pool among them. Each test opens a gap
/// by buying WETH on the first pool, then runs the executor: it must trade
/// exactly the size its own sizer computes from the pools as they then stand,
/// and the pools must pay exactly its quote.
///
/// Gas is the receipt's: under `isolate` (the profile's default) each call is
/// a transaction, and forge reports its gas used, the intrinsic gas and
/// calldata in and the EIP-3529 refund out. The recipient already holds WETH,
/// as it does after its first profit.
///
/// P0-1g's figures, as this block measured them. Each test logs MET or
/// MISSED against the audit's figure and asserts the measured bound, so a
/// regression fails and a miss is never passed off as met:
///
/// - two v3 hops within 300k: met by PancakeSwap then Uniswap inside both
///   pools' ranges (259k), missed by Uniswap then PancakeSwap (312k). A gap
///   taken whole crosses several ticks on PancakeSwap's spacing-1 pool: 597k
///   at six boundaries, 610k at eight.
/// - one hooked hop within 450k: met second in its block (379k), missed first
///   in it (502k). The hook's first swap alone, a one-hop transaction with
///   nothing else in it, is 361k: 450k leaves 89k for Uniswap's hop and the
///   executor, which take 141k.
///
/// With `LeanSizer3` (as first committed) the deep gaps were 648k and 652k.
/// A copy of `run` with gas checkpoints (not kept) on the six-boundary gap
/// then put `LeanSizer3` at 235k: about 40k, then 33.5k a boundary, its tick
/// read and 24k of arithmetic. `LeanSizer4` returns the same sizes for 42k to
/// 51k less on those gaps, 5k to 8k less inside the pools' ranges. What is
/// left of a boundary is mostly the pool's own crossing, which every
/// executor's swap pays.
///
///   FOUNDRY_PROFILE=fork FOUNDRY_COMPUTE_UNITS_PER_SECOND=25 FOUNDRY_FORK_RETRIES=12 \
///   FOUNDRY_FORK_RETRY_BACKOFF=4000 forge test --match-path test/fork/LeanExecutor4Fork.t.sol -vv --threads 1
///
/// The RPC is `LeanExecutor4ForkBase.RPC`; see there when drpc's public limit
/// bites.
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
    /// what a hooked hop saves when it is not (P0-7: the R44 fork's 365,911
    /// and 228,218 for the swap alone).
    uint32 constant SWAP_GAS = 330_000;
    uint32 constant HOOK_SAVING = 137_693;
    /// The least gross a gap is opened to: about a two-hop trade's gas at
    /// 0.01 gwei.
    uint256 constant MIN_GROSS = 3e12;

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
        return pool == AERO ? 2 : 0;
    }

    /// Buy WETH with USDC on `pool`, doubling from 20,000 USDC until the
    /// route grosses `minGross`: the smallest such gap.
    function openGap(address pool, bytes memory p, uint256 minGross) internal returns (Sized memory s) {
        uint256 usdcIn = 20_000e6;
        uint256 snap = vm.snapshotState();
        while (true) {
            deal(USDC, address(trigger), usdcIn);
            trigger.buy(triggerKind(pool), pool, USDC, WETH, usdcIn);
            (s,) = sizer.size(p, weiPerGas());
            if (s.size != 0 && s.out > s.size + minGross) return s;
            require(usdcIn < 40_000_000e6, "no gap opened");
            vm.revertToState(snap);
            snap = vm.snapshotState();
            usdcIn *= 2;
        }
    }

    function tradeAndLog(address first, address second, H memory b, uint8 maxSteps)
        internal
        returns (Seen memory s, Sized memory want)
    {
        bytes memory p = plan(two(hop(first, USDC), b), 5e18, SWAP_GAS, HOOK_SAVING, maxSteps);
        want = openGap(first, p, MIN_GROSS);
        uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
        s = run(p, 0);
        check(s, want, tokens2(WETH, USDC), before);
        console.log("pair %s -> %s", first, second);
        console.log("  size %s, steps %s, cached %s", want.size, want.steps, s.cached);
        console.log("  gas %s (its refund of %s already off)", s.gas, s.refund);
    }

    /// The audit's figure against the measured gas, said plainly.
    function verdict(string memory what, uint256 gas, uint256 target) internal pure {
        if (gas <= target) console.log("  P0-1g, %s: MET, %s of %s", what, gas, target);
        else console.log("  P0-1g, %s: MISSED, %s over %s", what, gas - target, target);
    }

    function tradeAndLog(address first, address second, uint8 maxSteps)
        internal
        returns (Seen memory s, Sized memory want)
    {
        return tradeAndLog(first, second, hop(second, WETH), maxSteps);
    }

    // ---- P0-1g: two v3 hops ----

    /// Uniswap's and PancakeSwap's pools both ways, the trade held inside both
    /// pools' current ranges (maxSteps 1: a boundary reached, none crossed):
    /// the executor's own work and two swaps. P0-1g's 300k: met one way (259k),
    /// missed the other (312k).
    function testV3PairInRange() public {
        address[2][2] memory pairs = [[UNI, CAKE], [CAKE, UNI]];
        uint256[2] memory measured = [uint256(315_000), 263_000];
        for (uint256 i; i < 2; i++) {
            uint256 snap = vm.snapshotState();
            (Seen memory s, Sized memory want) = tradeAndLog(pairs[i][0], pairs[i][1], 1);
            assertLe(want.steps, 1);
            verdict("two v3 hops", s.gas, 300_000);
            assertLe(s.gas, measured[i], "the measured bound");
            vm.revertToState(snap);
        }
    }

    /// The same pair, the gap the doubling trigger opens taken whole (up to
    /// eight boundaries): the size worth trading crosses ticks, and each one
    /// costs the pool's crossing and the sizer's step. P0-1g's 300k: missed.
    function testV3PairAcrossTicks() public {
        address[2][2] memory pairs = [[UNI, CAKE], [CAKE, UNI]];
        for (uint256 i; i < 2; i++) {
            uint256 snap = vm.snapshotState();
            (Seen memory s,) = tradeAndLog(pairs[i][0], pairs[i][1], 8);
            verdict("two v3 hops", s.gas, 300_000);
            assertLe(s.gas, 615_000, "the measured bound");
            vm.revertToState(snap);
        }
    }

    /// Slipstream's swap is dearer than Uniswap's (its gauge's accounting).
    function testUniThenSlip() public {
        (Seen memory s,) = tradeAndLog(UNI, SLIP, 8);
        verdict("two v3 hops", s.gas, 300_000);
        assertLe(s.gas, 377_000, "the measured bound");
    }

    /// Aerodrome as hop 0: it pays out, calls `hook`, and is paid inside it.
    function testAeroThenUni() public {
        tradeAndLog(AERO, UNI, 8);
    }

    /// Aerodrome as hop 1: Uniswap pays its USDC straight into the pool.
    function testUniThenAero() public {
        tradeAndLog(UNI, AERO, 8);
    }

    // ---- P0-1g: one hooked hop, first and second in its block ----

    /// The hooked hop with the fee the hook will charge in the plan, as the
    /// runtime's book prices it (P0-1d): the executor reads `blockFee` and
    /// nothing more.
    function hookedWithFee(address tokenOut) internal view returns (H memory h) {
        h = hop(HOOKED, tokenOut);
        h.fee = IHookedFork4(HOOKED).fee();
    }

    /// The hooked pool's first swap of the block, alone, as a transaction of
    /// its own: what any executor's hooked hop costs at least.
    function hookedSwapAlone() internal returns (uint256 gas) {
        deal(USDC, address(trigger), 10_000e6);
        bytes memory data = abi.encodeCall(ForkTrigger.buy, (0, HOOKED, USDC, WETH, 10_000e6));
        trigger.buy(0, HOOKED, USDC, WETH, 10_000e6);
        (gas,) = gasOf(data);
    }

    /// The trigger is on Uniswap: ours is the hooked pool's first swap of the
    /// block, and the hook computes the block's fee from its TWAP in it.
    /// P0-1g's 450k: missed. The hook's first swap alone, a one-hop
    /// transaction with nothing else in it, is measured beside the trade:
    /// what is left of 450k after it is less than Uniswap's hop and this
    /// executor's sizing take.
    function testHookedAsTheBlocksFirstSwap() public {
        assertEq(IBlockFeeFork4(SWAP_HOOK).blockFee(HOOKED, block.number), 0, "no swap on it yet this block");
        bytes memory p = plan(two(hop(UNI, USDC), hookedWithFee(WETH)), 5e18, SWAP_GAS, HOOK_SAVING, 8);
        Sized memory want = openGap(UNI, p, MIN_GROSS);
        uint256 gapped = vm.snapshotState();
        uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
        Seen memory s = run(p, 0);
        check(s, want, tokens2(WETH, USDC), before);
        assertEq(s.cached, 0);
        assertGt(IBlockFeeFork4(SWAP_HOOK).blockFee(HOOKED, block.number), 0, "our swap fixed the block's fee");
        vm.revertToState(gapped);
        uint256 alone = hookedSwapAlone();
        console.log("uni -> hooked, the hooked swap first in its block: size %s, steps %s", want.size, want.steps);
        console.log("  gas %s (its refund of %s already off)", s.gas, s.refund);
        console.log("  the hooked swap alone %s; the trade beyond it %s", alone, s.gas - alone);
        verdict("one hooked hop, first in its block", s.gas, 450_000);
        assertLe(s.gas, 505_000, "the measured bound");
    }

    /// The same, with no fee in the plan: the executor reads `fee()`, which
    /// runs the hook's fee computation once more before the swap does. What
    /// the plan's fee saves (P0-1d).
    function testHookedAsTheBlocksFirstSwapReadingFee() public {
        (Seen memory s,) = tradeAndLog(UNI, HOOKED, 8);
        assertEq(s.cached, 0);
        verdict("one hooked hop, first in its block", s.gas, 450_000);
        assertLe(s.gas, 545_000, "the measured bound");
    }

    /// The trigger swaps on the hooked pool first: the hook has stored the
    /// block's fee, the executor reads it in one call (P0-1d) and prices the
    /// hop at the second swap's gas (P0-7). The plan names no fee: none is
    /// read.
    function testHookedAfterTheBlocksFirstSwap() public {
        (Seen memory s,) = tradeAndLog(HOOKED, UNI, 8);
        assertEq(s.cached, 1, "hop 0's fee was stored");
        assertGt(IBlockFeeFork4(SWAP_HOOK).blockFee(HOOKED, block.number), 0);
        verdict("one hooked hop, second in its block", s.gas, 450_000);
        assertLe(s.gas, 450_000, "P0-1g: one hooked hop, second in its block");
    }

    /// P0-7 on real gas: the same trade on the same gap, first in the hooked
    /// pool's block, then after a one-USDC swap has fixed the block's fee.
    /// The difference is what `hookSaving` should be.
    function testHookSavingOnTheSameGap() public {
        bytes memory p = plan(two(hop(UNI, USDC), hookedWithFee(WETH)), 5e18, SWAP_GAS, HOOK_SAVING, 8);
        openGap(UNI, p, MIN_GROSS);
        uint256 gapped = vm.snapshotState();
        Seen memory first = run(p, 0);
        assertTrue(first.traded);
        assertEq(first.cached, 0);
        vm.revertToState(gapped);
        deal(USDC, address(trigger), 1e6);
        trigger.buy(0, HOOKED, USDC, WETH, 1e6);
        Seen memory second = run(p, 0);
        assertTrue(second.traded);
        assertEq(second.cached, 2, "hop 1's fee was stored");
        uint256 saving = first.gas - second.gas;
        console.log("uni -> hooked: first in the block %s, after it %s", first.gas, second.gas);
        console.log("  saving %s; the plan's hookSaving %s", saving, HOOK_SAVING);
        // The plan's figure lowers the predicted floor: it must not exceed
        // what the trade saves by much, or the floor admits trades the real
        // gas then refuses.
        assertApproxEqRel(saving, HOOK_SAVING, 0.05e18, "hookSaving within 5% of the measured saving");
    }

    /// The hook's `afterSwap` wants 250,000 gas to spare. At the sized arms'
    /// limit the trade still runs, and pays the same.
    function testHookedAtTheGasLimit() public {
        bytes memory p = plan(two(hop(HOOKED, USDC), hop(UNI, WETH)), 5e18, SWAP_GAS, HOOK_SAVING, 8);
        Sized memory want = openGap(HOOKED, p, MIN_GROSS);
        uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
        Seen memory s = run(p, 1_000_000);
        check(s, want, tokens2(WETH, USDC), before);
    }

    // ---- what a NoTrade costs (P2 targets 25k with its probe) ----

    function testNoTradeGas() public {
        address[5] memory firsts = [UNI, CAKE, UNI, UNI, HOOKED];
        address[5] memory seconds_ = [CAKE, UNI, AERO, HOOKED, UNI];
        for (uint256 i; i < 5; i++) {
            bytes memory p = plan(two(hop(firsts[i], USDC), hop(seconds_[i], WETH)), 5e18, SWAP_GAS, HOOK_SAVING, 8);
            Seen memory s = run(p, 0);
            assertTrue(s.noTrade, "no gap at the fork");
            assertEq(s.reason, 0);
            console.log("no trade %s -> %s: gas %s", firsts[i], seconds_[i], s.gas);
        }
        // The plan carrying the hooked pool's fee, no `fee()` is read (P0-1d).
        Seen memory t = run(plan(two(hop(UNI, USDC), hookedWithFee(WETH)), 5e18, SWAP_GAS, HOOK_SAVING, 8), 0);
        assertTrue(t.noTrade);
        console.log("no trade uni -> hooked, the fee in the plan: gas %s", t.gas);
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
            Sized memory want = openGap(first, p4, MIN_GROSS);
            uint256 gapped = vm.snapshotState();
            // v3 borrows from Morpho (lender 1), its plan as the v3 fork test's.
            bytes memory p3 =
                abi.encodePacked(uint8(1), uint8(0), uint128(5e18), uint40(block.timestamp + 10), uint128(0));
            p3 = abi.encodePacked(p3, uint32(110_000), uint32(330_000), uint64(L1_BOUND), uint64(1), uint8(8));
            p3 = abi.encodePacked(p3, a.kind, a.pool, a.tokenOut, a.kind == 2 ? uint24(0) : a.fee, a.spacing, a.crossGas);
            p3 = abi.encodePacked(p3, b.kind, b.pool, b.tokenOut, b.fee, b.spacing, b.crossGas);
            vm.txGasPrice(PRICE);
            v3.run(p3);
            (uint256 gas3,) = gasOf(abi.encodeCall(LeanExecutor3.run, (p3)));
            vm.revertToState(gapped);
            uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
            Seen memory s = run(p4, 0);
            check(s, want, tokens2(WETH, USDC), before);
            console.log("pair %s -> %s, steps %s", first, second, want.steps);
            console.log("  gas: LeanExecutor3 %s, LeanExecutor4 %s", gas3, s.gas);
            assertLt(s.gas, gas3, "no lender, less gas");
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
        Sized memory want = openGap(UNI, p, MIN_GROSS);
        uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
        Seen memory s = run(p, 0);
        address[] memory t = new address[](3);
        (t[0], t[1], t[2]) = (WETH, USDC, CBBTC);
        check(s, want, t, before);
        console.log("three hops: size %s, steps %s", want.size, want.steps);
        console.log("  gas %s (its refund of %s already off)", s.gas, s.refund);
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
            (want,) = sizer.size(p, weiPerGas());
            if (want.size != 0 && want.out > want.size + 1e14) break;
            require(wethIn < 2_000e18, "no gap opened");
            vm.revertToState(snap);
            snap = vm.snapshotState();
            wethIn *= 2;
        }
        uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
        Seen memory s = run(p, 0);
        check(s, want, tokens2(WETH, CBBTC), before);
        console.log("native first %s: size %s wei, steps %s", nativeFirst, want.size, want.steps);
        console.log("  gas %s (its refund of %s already off)", s.gas, s.refund);
    }

    function testNativeThenV3() public {
        trade(true);
    }

    function testV3ThenNative() public {
        trade(false);
    }
}
