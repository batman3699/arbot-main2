// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {LeanToken, pay} from "./LeanMocks.sol";
import {IV3Callback3, MockClEngine} from "./Lean3Mocks.sol";

/// Test doubles for the fourth lean executor (P0-1). The concentrated and
/// Aerodrome pools of `Lean3Mocks` serve as they are: they hand the callback
/// its data back, as the venues do. Added here: the reviewed
/// `DynamicSwapFeeHook`'s block cache and a pool under it, and pools that
/// misbehave in their callbacks.

/// `DynamicSwapFeeHook` at its Base address, reduced to its block cache: the
/// first swap on a pool in a block stores the fee it computes (here, the one
/// set for the pool), and every later swap in that block pays the stored fee.
/// The real hook also applies a discount and an MEV tax to the later swaps;
/// this one does not (the executor assumes neither, P0-1d).
contract MockSwapHook4 {
    mapping(address => mapping(uint256 => uint256)) public blockFee;
    mapping(address => uint24) public twapFee;
    /// Gas the first swap in a block burns computing its fee, as the real
    /// hook's TWAP read does (about 137k on Base, P0-7).
    uint256 public firstSwapBurn;
    uint256 public firstSwaps;

    function setTwapFee(address pool, uint24 fee) external {
        twapFee[pool] = fee;
    }

    function setBlockFee(address pool, uint256 blockNumber, uint256 fee) external {
        blockFee[pool][blockNumber] = fee;
    }

    function setFirstSwapBurn(uint256 gas_) external {
        firstSwapBurn = gas_;
    }

    /// The fee the pool's swap pays now, stored on the block's first swap.
    function swapFee(address pool) external returns (uint24) {
        uint256 stored = blockFee[pool][block.number];
        if (stored != 0) return uint24(stored);
        uint256 start = gasleft();
        while (start - gasleft() < firstSwapBurn) {}
        firstSwaps++;
        blockFee[pool][block.number] = twapFee[pool];
        return twapFee[pool];
    }

    /// What `fee()` reports: the cached fee, else the one a swap would compute.
    function currentFee(address pool) external view returns (uint24) {
        uint256 stored = blockFee[pool][block.number];
        return stored != 0 ? uint24(stored) : twapFee[pool];
    }
}

/// A Slipstream pool under `MockSwapHook4` at `hook`: Slipstream's `slot0` and
/// `ticks`, its fee the hook's for each swap.
contract MockHooked4Pool is MockClEngine {
    address public immutable token0;
    address public immutable token1;
    MockSwapHook4 public immutable hook;
    uint256 public swaps;

    constructor(address a, address b, MockSwapHook4 hook_, int24 tick, uint128 liquidity, int24 spacing) {
        (token0, token1) = a < b ? (a, b) : (b, a);
        hook = hook_;
        _init(0, tick, liquidity, 0, spacing);
    }

    function setTick(int24 tick, int128 net) external {
        _setTick(0, tick, net);
    }

    function slot0() external view returns (bytes memory) {
        P memory p = pools[0];
        bytes memory words = abi.encode(p.sqrtP, p.tick, uint16(0), uint16(1), uint16(1), true);
        assembly {
            return(add(words, 0x20), mload(words))
        }
    }

    function liquidity() external view returns (uint128) {
        return pools[0].liquidity;
    }

    function fee() external view returns (uint24) {
        return hook.currentFee(address(this));
    }

    function tickSpacing() external view returns (int24) {
        return pools[0].spacing;
    }

    function tickBitmap(int16 wordPos) external view returns (uint256) {
        return bitmaps[0][wordPos];
    }

    function ticks(int24 tick) external view returns (bytes memory) {
        int128 net = nets[0][tick];
        uint128 gross = uint128(net < 0 ? -net : net);
        bytes memory words =
            abi.encode(gross, net, int128(0), uint256(0), uint256(0), uint256(0), int56(0), uint160(0), uint32(0), gross != 0);
        assembly {
            return(add(words, 0x20), mload(words))
        }
    }

    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 limit, bytes calldata data)
        external
        returns (int256 amount0, int256 amount1)
    {
        require(amountSpecified > 0, "exact input only");
        swaps++;
        pools[0].fee = hook.swapFee(address(this));
        (uint256 used, uint256 out) = _swap(0, zeroForOne, uint256(amountSpecified), limit);
        (address tokenIn, address tokenOut) = zeroForOne ? (token0, token1) : (token1, token0);
        pay(tokenOut, recipient, out);
        (amount0, amount1) = zeroForOne ? (int256(used), -int256(out)) : (-int256(out), int256(used));
        uint256 before = LeanToken(tokenIn).balanceOf(address(this));
        IV3Callback3(msg.sender).uniswapV3SwapCallback(amount0, amount1, data);
        require(LeanToken(tokenIn).balanceOf(address(this)) >= before + used, "IIA");
    }
}

/// A concentrated pool that, called with a plan, pays out and calls back
/// with something else: a plan altered by one byte (`tamper`), or the plan
/// twice (`twice`), or reports taking half the input it was given (`half`).
contract HostileCl4Pool {
    address public immutable token0;
    address public immutable token1;
    uint8 public immutable mode;
    uint8 public constant TAMPER = 0;
    uint8 public constant TWICE = 1;
    uint8 public constant HALF = 2;

    constructor(address a, address b, uint8 mode_) {
        (token0, token1) = a < b ? (a, b) : (b, a);
        mode = mode_;
    }

    /// The first two words of `slot0` at tick 0, and liquidity, so the
    /// executor loads it as a deep v3 pool trading 1:1, as it pays.
    function slot0() external pure returns (uint160, int24, uint16, uint16, uint16, uint8, bool) {
        return (79228162514264337593543950336, 0, 0, 1, 1, 0, true);
    }

    function liquidity() external pure returns (uint128) {
        return 1e24;
    }

    function tickBitmap(int16) external pure returns (uint256) {
        return 0;
    }

    function ticks(int24) external pure returns (uint128, int128, uint256, uint256, int56, uint160, uint32, bool) {}

    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160, bytes calldata data)
        external
        returns (int256 amount0, int256 amount1)
    {
        uint256 used = uint256(amountSpecified);
        if (mode == HALF) used /= 2;
        uint256 out = used;
        pay(zeroForOne ? token1 : token0, recipient, out);
        (amount0, amount1) = zeroForOne ? (int256(used), -int256(out)) : (-int256(out), int256(used));
        if (mode == TAMPER) {
            bytes memory altered = data;
            altered[altered.length - 1] ^= 0x01;
            IV3Callback3(msg.sender).uniswapV3SwapCallback(amount0, amount1, altered);
        } else {
            IV3Callback3(msg.sender).uniswapV3SwapCallback(amount0, amount1, data);
            if (mode == TWICE) IV3Callback3(msg.sender).uniswapV3SwapCallback(amount0, amount1, data);
        }
    }
}
