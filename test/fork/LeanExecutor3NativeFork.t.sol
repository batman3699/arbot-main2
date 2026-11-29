// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Test, console} from "forge-std/Test.sol";
import {Vm} from "forge-std/Vm.sol";
import {LeanExecutor3} from "../../contracts/lean/LeanExecutor3.sol";
import {Hop3} from "../../contracts/lean/LeanPlan3Codec.sol";
import {Sized} from "../../contracts/lean/LeanSizer3.sol";
import {Sizer3Harness} from "../lean/LeanSizer3.t.sol";
import {ForkTrigger, IERC20Fork3} from "./LeanExecutor3Fork.t.sol";

interface IExtsloadNative3 {
    function extsload(bytes32 slot) external view returns (bytes32);
}

interface IWethNative3 {
    function deposit() external payable;
    function withdraw(uint256 wad) external;
}

/// What WETH9's two calls cost a contract whose `receive` is as cheap as the
/// executor's: the gas a native leg adds (`apex_runtime::live::gas::NATIVE_WRAP`).
contract WrapProbe {
    address constant WETH = 0x4200000000000000000000000000000000000006;

    receive() external payable {}

    function unwrap(uint256 wad) external returns (uint256 used) {
        uint256 g = gasleft();
        IWethNative3(WETH).withdraw(wad);
        used = g - gasleft();
    }

    function wrap(uint256 wad) external returns (uint256 used) {
        uint256 g = gasleft();
        IWethNative3(WETH).deposit{value: wad}();
        used = g - gasleft();
    }
}

/// R60, on a fork of Base at block 63,570,000 (2026-11-28, through
/// https://base.drpc.org): target route #36, Uniswap v3's WETH/cbBTC pool
/// 0x7aea against Uniswap v4's pool of native ETH and cbBTC (a 500 fee, tick
/// spacing 10, no hook). The plan names ETH as WETH (hop kind 5). Each test
/// opens a gap on the v3 pool, then runs the executor under PoolManager's loan
/// of WETH: it must trade exactly the size `LeanSizer3` computes, the pools
/// must pay exactly its quote, and no ETH or WETH may stay behind. The gas is
/// logged.
///
///   FOUNDRY_PROFILE=fork FOUNDRY_COMPUTE_UNITS_PER_SECOND=25 FOUNDRY_FORK_RETRIES=12 \
///   FOUNDRY_FORK_RETRY_BACKOFF=4000 forge test --match-path test/fork/LeanExecutor3NativeFork.t.sol -vv --threads 1
contract LeanExecutor3NativeForkTest is Test {
    uint256 constant BLOCK = 63_570_000;
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant CBBTC = 0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf;
    address constant V3 = 0x7AeA2E8A3843516afa07293a10Ac8E49906dabD1;
    address constant POOL_MANAGER = 0x498581fF718922c3f8e6A244956aF099B2652b2b;
    bytes32 constant POOL_ID = 0x2fbe93bf7177596c5d04675bdcef7bacaf98bd954dc26829fcda39f122239459;
    bytes32 constant TRADED =
        keccak256("Traded(address,uint8,uint256,uint256,uint256,uint256,uint8,uint8)");
    uint256 constant PRICE = 10_000_000;
    uint128 constant CAP = 40e18;
    uint256 constant OVERHEAD = 110_000;

    address recipient = address(0xCAFE);
    LeanExecutor3 lean;
    Sizer3Harness sizer;
    ForkTrigger trigger;

    function setUp() public {
        vm.createSelectFork("https://base.drpc.org", BLOCK);
        lean = new LeanExecutor3(address(this), address(this), recipient);
        sizer = new Sizer3Harness();
        trigger = new ForkTrigger();
        vm.txGasPrice(PRICE);
    }

    /// The pool is the one the inventory records: native ETH as currency0,
    /// its key hashing to the ID, and liquidity in range.
    function testThePoolIsNativeEthAndCbBtc() public view {
        assertEq(keccak256(abi.encode(address(0), CBBTC, uint24(500), int24(10), address(0))), POOL_ID);
        bytes32 state = keccak256(abi.encode(POOL_ID, uint256(6)));
        assertGt(uint160(uint256(IExtsloadNative3(POOL_MANAGER).extsload(state))), 0, "initialized");
        assertGt(uint128(uint256(IExtsloadNative3(POOL_MANAGER).extsload(bytes32(uint256(state) + 3)))), 0, "in range");
    }

    function nativeHop(address tokenOut) internal pure returns (Hop3 memory) {
        return Hop3(5, address(0), tokenOut, 500, 10, 25_000);
    }

    function v3Hop(address tokenOut) internal pure returns (Hop3 memory) {
        return Hop3(0, V3, tokenOut, 500, 10, 30_000);
    }

    /// Native first sells ETH for cbBTC on v4 and cbBTC on v3, so cbBTC must be
    /// dearer on v3: buy it there. v3 first, the opposite. The trigger doubles
    /// until the route pays.
    function openGap(bool nativeFirst, Hop3 memory a, Hop3 memory b) internal returns (Sized memory s) {
        uint256 wethIn = 1e18;
        uint256 snap = vm.snapshotState();
        while (true) {
            if (nativeFirst) {
                deal(WETH, address(trigger), wethIn);
                trigger.buy(0, V3, WETH, CBBTC, wethIn);
            } else {
                // About 3.2 cbBTC (8 decimals) to 100 WETH.
                uint256 btcIn = wethIn * 32e5 / 1e18;
                deal(CBBTC, address(trigger), btcIn);
                trigger.buy(0, V3, CBBTC, WETH, btcIn);
            }
            s = sizer.size(a, b, WETH, CAP, PRICE, 0, 16);
            if (s.size != 0 && s.out > s.size + 1e14) return s;
            require(wethIn < 2_000e18, "no gap opened");
            vm.revertToState(snap);
            snap = vm.snapshotState();
            wethIn *= 2;
        }
    }

    function trade(bool nativeFirst) internal {
        (Hop3 memory a, Hop3 memory b) =
            nativeFirst ? (nativeHop(CBBTC), v3Hop(WETH)) : (v3Hop(CBBTC), nativeHop(WETH));
        Sized memory s = openGap(nativeFirst, a, b);
        bytes memory p = abi.encodePacked(uint8(2), uint8(0), CAP, uint40(block.timestamp + 10), uint128(0));
        p = abi.encodePacked(p, uint32(OVERHEAD), uint32(380_000), uint64(3e9), uint64(1), uint8(16));
        p = abi.encodePacked(p, a.kind, a.pool, a.tokenOut, a.fee, a.tickSpacing, a.crossGas);
        p = abi.encodePacked(p, b.kind, b.pool, b.tokenOut, b.fee, b.tickSpacing, b.crossGas);
        uint256 before = IERC20Fork3(WETH).balanceOf(recipient);
        vm.recordLogs();
        vm.txGasPrice(PRICE);
        lean.run(p);
        uint256 gas = vm.lastCallGas().gasTotalUsed;
        Vm.Log[] memory logs = vm.getRecordedLogs();
        bool traded;
        for (uint256 i; i < logs.length; i++) {
            if (logs[i].emitter == address(lean) && logs[i].topics[0] == TRADED) {
                (, uint256 amountIn, uint256 out,,,,) =
                    abi.decode(logs[i].data, (uint8, uint256, uint256, uint256, uint256, uint8, uint8));
                assertEq(amountIn, s.size, "the executor's size is the sizer's");
                assertEq(out, s.out, "the pools paid the sizer's quote");
                traded = true;
            }
        }
        assertTrue(traded, "traded");
        assertEq(IERC20Fork3(WETH).balanceOf(recipient) - before, s.out - s.size, "the gross, in WETH, to the recipient");
        assertEq(IERC20Fork3(WETH).balanceOf(address(lean)), 0, "no WETH left");
        assertEq(IERC20Fork3(CBBTC).balanceOf(address(lean)), 0, "no cbBTC left");
        assertEq(address(lean).balance, 0, "no ETH left: every wei wrapped");
        console.log("native first %s: size %s wei, gas %s", nativeFirst, s.size, gas);
        console.log("  steps %s, gross %s", s.steps, s.out - s.size);
    }

    function testNativeThenV3() public {
        trade(true);
    }

    function testV3ThenNative() public {
        trade(false);
    }

    /// The two calls a native leg adds, one of them a leg: WETH9's
    /// `withdraw` (with the executor's `receive`) and `deposit`.
    function testWhatWrappingCosts() public {
        WrapProbe probe = new WrapProbe();
        deal(WETH, address(probe), 10e18);
        uint256 unwrap = probe.unwrap(5e18);
        uint256 wrap = probe.wrap(5e18);
        console.log("withdraw %s gas, deposit %s gas", unwrap, wrap);
        assertLt(unwrap, 40_000);
        assertLt(wrap, 40_000);
    }
}
