// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {LeanPlan4Codec} from "./LeanPlan4Codec.sol";
import {Leg} from "./LeanPools3.sol";
import {LeanPools4} from "./LeanPools4.sol";
import {Sized} from "./LeanSizer3.sol";
import {LeanSizer4} from "./LeanSizer4.sol";
import {LeanSizerN} from "./LeanSizerN.sol";
import {LeanSwapMath4} from "./LeanSwapMath4.sol";

interface IERC20Min4 {
    function transfer(address to, uint256 amount) external returns (bool);
}

/// Uniswap v3, PancakeSwap v3 and every Slipstream factory share it.
interface IV3Pool4 {
    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimitX96, bytes calldata data)
        external
        returns (int256 amount0, int256 amount1);
}

/// Aerodrome v2: pays out first, calls `hook` on `to` when `data` is not
/// empty, then checks its product.
interface IAeroSwap4 {
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}

/// Base's WETH9 predeploy. `withdraw` pays with `transfer`: 2,300 gas.
interface IWeth4 {
    function deposit() external payable;
    function withdraw(uint256 wad) external;
}

/// Uniswap v4's PoolKey and SwapParams, as PoolManager takes them.
struct PoolKey4 {
    address currency0;
    address currency1;
    uint24 fee;
    int24 tickSpacing;
    address hooks;
}

struct SwapParams4 {
    bool zeroForOne;
    int256 amountSpecified;
    uint160 sqrtPriceLimitX96;
}

/// The five PoolManager calls a trade makes, and nothing else.
interface IPoolManager4 {
    function unlock(bytes calldata data) external returns (bytes memory);
    function swap(PoolKey4 memory key, SwapParams4 memory params, bytes calldata hookData) external returns (int256);
    function sync(address currency) external;
    function settle() external payable returns (uint256);
    function take(address currency, address to, uint256 amount) external;
}

/// The fourth lean executor (P0-1, P0-7): `LeanExecutor3`'s safety model on
/// fewer calls. It sizes the trade itself at execution, as v3 does, and:
///
/// - **borrows from no lender** (P0-1a). Hop 0's pool pays its output before
///   it is paid: in its callback (`uniswapV3SwapCallback`,
///   `pancakeV3SwapCallback`, or Aerodrome's `hook`) the rest of the route runs,
///   and hop 0 is paid from what it returns. A route with a v4 hop runs inside
///   one `unlock`, and consecutive v4 hops in the same currency net in
///   PoolManager: only what leaves it is taken, only what enters it settled.
/// - **trades two to four hops** (P0-1b), from any start token: two by
///   `LeanSizer3`'s closed-form walk, in `LeanSizer4` (the same sizes at less
///   gas), three or four by `LeanSizerN`'s search.
/// - **reads an Aerodrome v2 fee from the plan** and computes the out from the
///   reserves it loaded (P0-1c), and **reads a hooked Slipstream pool's fee
///   from the hook's block cache** when the pool has swapped this block
///   (P0-1d): `LeanPools4`.
/// - **reads the plan in place** (P0-1f): from calldata in `run`, and from the
///   copy the pool or PoolManager hands back to the callback, after checking it
///   is the plan `run` was given.
/// - **prices a hooked hop that is not the block's first swap at its own gas**
///   (P0-7): the plan's `swapGas` is the first swap's figure, and
///   `hookSaving` comes off it for each kind 6 hop whose fee the hook has
///   cached. The gas limit, set off chain, stays at the first swap's.
///
/// The floor is checked twice. Before trading, on the quote and the gas
/// predicted. After, in `run` once every swap has returned, on what the route
/// actually returned and the gas `run` actually used: one `gasleft()` in one
/// frame, so no gas the 63/64 rule held back is counted, and nothing is
/// estimated but the plan's `gasOverhead` (intrinsic gas, calldata, and the
/// event after the check). A route that misses it reverts, so a trade that
/// lands nets above zero after its gas, bid and L1 fee, unless the L1 bound is
/// exceeded, which the receipt shows. The profit is paid out inside the route
/// and undone by that revert.
///
/// Kept from v3: trader-only access, the owner's circuit breaker, the
/// deadline. Not upgradeable.
contract LeanExecutor4 {
    address public constant WETH = 0x4200000000000000000000000000000000000006;
    address public constant POOL_MANAGER = 0x498581fF718922c3f8e6A244956aF099B2652b2b;

    /// Why `run` traded nothing, in `NoTrade`.
    uint8 public constant NO_GAP = 0;
    uint8 public constant BELOW_FLOOR = 1;
    uint8 public constant UNSUPPORTED = 2;

    /// No price limit: the floor is the bound (`MIN_SQRT_RATIO + 1`,
    /// `MAX_SQRT_RATIO - 1`; v4's bounds are v3's).
    uint160 private constant MIN_LIMIT = 4295128740;
    uint160 private constant MAX_LIMIT = 1461446703485210103287273052203988822378723970341;
    uint256 private constant PPM = 1_000_000;

    /// Transient slots (EIP-1153): live only inside one transaction.
    /// The pool being swapped with, until its callback pays it. `FLASH` marks
    /// hop 0, whose callback runs the rest of the route.
    uint256 private constant T_POOL = 1;
    uint256 private constant FLASH = 1 << 160;
    /// What that pool is paid in.
    uint256 private constant T_TOKEN_IN = 2;
    /// The size `run` chose.
    uint256 private constant T_SIZE = 3;
    /// What the route returned, in the start token.
    uint256 private constant T_OUT = 4;
    /// The plan's hash: a hop 0 callback runs only the route `run` was given.
    uint256 private constant T_PLAN = 5;
    /// The unlock `run` started and PoolManager has not yet called back.
    uint256 private constant T_UNLOCK = 6;
    /// An Aerodrome hop's reserves as `run` loaded them, `in << 128 | out`,
    /// at `T_RESERVES + i`.
    uint256 private constant T_RESERVES = 8;

    address public owner;
    mapping(address => bool) public executors;
    /// Read with the circuit on every trade: one slot, one cold read.
    address public profitRecipient;
    bool private circuitOpen;

    /// A trade: the size and what the route returned, both in the start
    /// token, the cost the floor charged in wei, the boundaries crossed, the
    /// sizer's flags (1 held at the cap, 2 at the step limit), and a bit per
    /// hop whose hooked fee was already cached this block (P0-7).
    event Traded(
        address indexed sender,
        address start,
        uint256 amountIn,
        uint256 out,
        uint256 costWei,
        uint8 steps,
        uint8 flags,
        uint8 cached
    );
    /// Nothing traded, nothing swapped.
    event NoTrade(address indexed sender, uint8 reason, uint8 steps);

    error NotOwner();
    error ZeroAddress();
    error NotTrader();
    error CircuitOpen();
    error Expired(uint256 deadline, uint256 timestamp);
    /// A swap or unlock callback this executor did not ask for.
    error UnexpectedCallback();
    error Floor(uint256 out, uint256 required);
    error TransferFailed();
    /// A v4 swap whose deltas are not an input owed and an output credited.
    error V4Delta();
    /// Hop 0 took less than the size: its pool ran out of price.
    error PartialFill();

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner();
        _;
    }

    constructor(address owner_, address trader_, address profitRecipient_) {
        if (owner_ == address(0) || trader_ == address(0) || profitRecipient_ == address(0)) revert ZeroAddress();
        owner = owner_;
        executors[trader_] = true;
        profitRecipient = profitRecipient_;
    }

    /// ETH comes only from WETH's `withdraw` and PoolManager's `take`, and a
    /// trade wraps every wei of it before it ends. WETH9 sends with
    /// `transfer`'s 2,300 gas: this reads no storage.
    receive() external payable {
        if (msg.sender != WETH && msg.sender != POOL_MANAGER) revert UnexpectedCallback();
    }

    /// The owner's stop, read by the runtime and by every trade.
    function isCircuitOpen() external view returns (bool) {
        return circuitOpen;
    }

    function setExecutor(address account, bool allowed) external onlyOwner {
        if (account == address(0)) revert ZeroAddress();
        executors[account] = allowed;
    }

    /// Every sender at once: one owner transaction for the whole set.
    function setExecutors(address[] calldata accounts, bool allowed) external onlyOwner {
        for (uint256 i; i < accounts.length; ++i) {
            if (accounts[i] == address(0)) revert ZeroAddress();
            executors[accounts[i]] = allowed;
        }
    }

    function setProfitRecipient(address recipient) external onlyOwner {
        if (recipient == address(0)) revert ZeroAddress();
        profitRecipient = recipient;
    }

    function tripCircuit() external onlyOwner {
        circuitOpen = true;
    }

    function resetCircuit() external onlyOwner {
        circuitOpen = false;
    }

    function transferOwnership(address newOwner) external onlyOwner {
        if (newOwner == address(0)) revert ZeroAddress();
        owner = newOwner;
    }

    function sweep(address token, address to, uint256 amount) external onlyOwner {
        _transfer(token, to, amount);
    }

    /// One trade, sized here. The cheap checks first, then the pools, then
    /// the size and its exact quote, then the predicted floor: any of those
    /// failing returns before anything is swapped. Then the route, and the
    /// floor on what it returned and the gas it used.
    function run(bytes calldata plan) external {
        uint256 gasStart = gasleft();
        if (!executors[msg.sender]) revert NotTrader();
        if (circuitOpen) revert CircuitOpen();
        uint256 n = LeanPlan4Codec.check(plan);
        {
            uint256 deadline = LeanPlan4Codec.deadline(plan);
            if (block.timestamp > deadline) revert Expired(deadline, block.timestamp);
        }

        Leg[] memory legs = new Leg[](n);
        uint256 cached;
        bool v4;
        {
            address tokenIn = LeanPlan4Codec.start(plan);
            for (uint256 i; i < n; ++i) {
                (bool ok, bool stored) = LeanPools4.load(plan, i, tokenIn, legs[i]);
                if (!ok) {
                    emit NoTrade(msg.sender, UNSUPPORTED, 0);
                    return;
                }
                if (stored) cached |= 1 << i;
                if (LeanPlan4Codec.isV4(legs[i].kind)) v4 = true;
                tokenIn = LeanPlan4Codec.tokenOut(plan, i);
            }
        }
        Sized memory s = _size(plan, legs);
        if (s.size == 0) {
            emit NoTrade(msg.sender, NO_GAP, uint8(s.steps));
            return;
        }
        uint256 gasAhead = _gasAhead(plan, s.crossGas, cached);
        uint256 predicted = s.size
            + _toStart((gasStart - gasleft() + gasAhead) * tx.gasprice + LeanPlan4Codec.l1Bound(plan), LeanPlan4Codec.rate(plan))
            + LeanPlan4Codec.minNet(plan);
        if (s.out < predicted) {
            emit NoTrade(msg.sender, BELOW_FLOOR, uint8(s.steps));
            return;
        }

        _tstore(T_SIZE, s.size);
        _tstore(T_PLAN, uint256(keccak256(plan)));
        for (uint256 i; i < n; ++i) {
            if (legs[i].kind == 2) _tstore(T_RESERVES + i, (legs[i].reserveIn << 128) | legs[i].reserveOut);
        }
        if (v4) {
            _tstore(T_UNLOCK, 1);
            IPoolManager4(POOL_MANAGER).unlock(plan);
        } else {
            _route(plan, n, s.size);
        }

        uint256 out = _tload(T_OUT);
        uint256 costWei =
            (gasStart - gasleft() + LeanPlan4Codec.gasOverhead(plan)) * tx.gasprice + LeanPlan4Codec.l1Bound(plan);
        uint256 required = s.size + _toStart(costWei, LeanPlan4Codec.rate(plan)) + LeanPlan4Codec.minNet(plan);
        if (out < required) revert Floor(out, required);
        emit Traded(
            msg.sender, LeanPlan4Codec.start(plan), s.size, out, costWei, uint8(s.steps), s.flags, uint8(cached)
        );
    }

    /// PoolManager's unlock, for a route with a v4 hop: the whole route runs
    /// here. Only PoolManager, and only the unlock `run` started.
    function unlockCallback(bytes calldata plan) external returns (bytes memory) {
        if (msg.sender != POOL_MANAGER || _tload(T_UNLOCK) == 0) revert UnexpectedCallback();
        _tstore(T_UNLOCK, 0);
        _route(plan, LeanPlan4Codec.hops(plan), _tload(T_SIZE));
        return "";
    }

    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _clCallback(amount0Delta, amount1Delta, data);
    }

    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _clCallback(amount0Delta, amount1Delta, data);
    }

    /// Aerodrome v2's callback, for an Aerodrome hop 0: it has paid out
    /// `amount0` or `amount1`, and checks its product once this returns.
    function hook(address sender, uint256 amount0, uint256 amount1, bytes calldata data) external {
        uint256 t = _tload(T_POOL);
        if (msg.sender != address(uint160(t)) || t & FLASH == 0 || sender != address(this)) {
            revert UnexpectedCallback();
        }
        _tstore(T_POOL, 0);
        _flashed(data, _tload(T_SIZE), amount0 + amount1);
    }

    /// The pool being swapped with, and only it, once. An intermediate hop
    /// is paid from what the executor holds. Hop 0 has paid out first: the
    /// rest of the route runs here and pays it.
    function _clCallback(int256 a0, int256 a1, bytes calldata data) private {
        uint256 t = _tload(T_POOL);
        if (msg.sender != address(uint160(t))) revert UnexpectedCallback();
        _tstore(T_POOL, 0);
        (uint256 owed, int256 paidOut) = a0 > 0 ? (uint256(a0), a1) : (uint256(a1), a0);
        if (t & FLASH == 0) {
            _transfer(address(uint160(_tload(T_TOKEN_IN))), msg.sender, owed);
            return;
        }
        _flashed(data, owed, uint256(-paidOut));
    }

    /// The route at `size`, from hop 0. A v4 hop 0 owes PoolManager until the
    /// route returns; any other is paid from its own callback.
    function _route(bytes calldata p, uint256 n, uint256 size) private {
        uint8 k = LeanPlan4Codec.kind(p, 0);
        if (LeanPlan4Codec.isV4(k)) {
            (uint256 paid, uint256 got) = _v4Swap(p, 0, size);
            if (paid != size) revert PartialFill();
            (address to, bool net) = _junction(p, n, 0);
            if (!net) _take(k, LeanPlan4Codec.tokenOut(p, 0), got, to);
            _closeV4(p, n, size, _rest(p, n, got));
            return;
        }
        address pool = LeanPlan4Codec.pool(p, 0);
        bool zeroForOne = LeanPlan4Codec.start(p) < LeanPlan4Codec.tokenOut(p, 0);
        _tstore(T_POOL, uint160(pool) | FLASH);
        if (k == 2) {
            uint256 out = _aeroOut(p, 0, size);
            // The hook is called on `to`: hop 0's output comes here.
            IAeroSwap4(pool).swap(zeroForOne ? 0 : out, zeroForOne ? out : 0, address(this), p);
        } else {
            (address to,) = _junction(p, n, 0);
            IV3Pool4(pool).swap(to, zeroForOne, int256(size), zeroForOne ? MIN_LIMIT : MAX_LIMIT, p);
        }
        // The pool paid itself through its callback, or it was not paid.
        if (_tload(T_POOL) != 0) revert UnexpectedCallback();
    }

    /// Inside hop 0's callback: its pool paid out `got` and is owed `owed`.
    /// Hops 1 onward run on `got`; hop 0 and the profit are paid from what
    /// they return.
    function _flashed(bytes calldata p, uint256 owed, uint256 got) private {
        if (uint256(keccak256(p)) != _tload(T_PLAN)) revert UnexpectedCallback();
        uint256 size = _tload(T_SIZE);
        if (owed != size) revert PartialFill();
        uint256 out = _rest(p, LeanPlan4Codec.hops(p), got);
        if (out < size) revert Floor(out, size);
        address start = LeanPlan4Codec.start(p);
        _transfer(start, msg.sender, size);
        _transfer(start, profitRecipient, out - size);
        _tstore(T_OUT, out);
    }

    /// A v4 hop 0 owes PoolManager `size` of the start token; the last hop
    /// returned `out` of it. In the same currency the two net, and only the
    /// profit is taken; else the debt is settled from what the last hop paid.
    function _closeV4(bytes calldata p, uint256 n, uint256 size, uint256 out) private {
        if (out < size) revert Floor(out, size);
        address start = LeanPlan4Codec.start(p);
        uint8 k = LeanPlan4Codec.kind(p, 0);
        (, bool net) = _junction(p, n, n - 1);
        if (net) {
            _take(k, start, out - size, profitRecipient);
        } else {
            _settle(k, start, size);
            _transfer(start, profitRecipient, out - size);
        }
        _tstore(T_OUT, out);
    }

    /// Hops 1 to n − 1, each on the last one's output. Returns the last's.
    function _rest(bytes calldata p, uint256 n, uint256 amount) private returns (uint256) {
        for (uint256 i = 1; i < n; ++i) {
            amount = _hop(p, n, i, amount);
        }
        return amount;
    }

    /// Hop `i` on `amountIn`, which hop i − 1 left where `_junction` says;
    /// its own output delivered where `_junction` says. Returns that output.
    function _hop(bytes calldata p, uint256 n, uint256 i, uint256 amountIn) private returns (uint256 out) {
        uint8 k = LeanPlan4Codec.kind(p, i);
        address tokenIn = LeanPlan4Codec.tokenOut(p, i - 1);
        address tokenOut = LeanPlan4Codec.tokenOut(p, i);
        bool held;
        {
            (address at, bool net) = _junction(p, n, i - 1);
            held = !net && at == address(this);
        }
        (address to, bool netOut) = _junction(p, n, i);
        if (LeanPlan4Codec.isV4(k)) {
            uint256 paid;
            (paid, out) = _v4Swap(p, i, amountIn);
            // Else the previous hop's credit pays it.
            if (held) _settle(k, tokenIn, paid);
            if (!netOut) _take(k, tokenOut, out, to);
            return out;
        }
        address pool = LeanPlan4Codec.pool(p, i);
        bool zeroForOne = tokenIn < tokenOut;
        if (k == 2) {
            // Paid first; else the previous hop paid it directly.
            if (held) _transfer(tokenIn, pool, amountIn);
            out = _aeroOut(p, i, amountIn);
            IAeroSwap4(pool).swap(zeroForOne ? 0 : out, zeroForOne ? out : 0, to, "");
            return out;
        }
        _tstore(T_POOL, uint160(pool));
        _tstore(T_TOKEN_IN, uint160(tokenIn));
        (int256 a0, int256 a1) =
            IV3Pool4(pool).swap(to, zeroForOne, int256(amountIn), zeroForOne ? MIN_LIMIT : MAX_LIMIT, "");
        if (_tload(T_POOL) != 0) revert UnexpectedCallback();
        out = uint256(-(zeroForOne ? a1 : a0));
    }

    /// Where hop `j`'s output goes. `net`: it stays in PoolManager as a credit
    /// the next v4 hop's debt in the same currency nets (for the last hop: hop
    /// 0's debt). Else to `to`: the next hop's Aerodrome pool, which is paid
    /// before it swaps, or this executor. Not to an Aerodrome pool when hop `j`
    /// is the Aerodrome hop 0 (its output comes here, with the hook) or pays
    /// native ETH (wrapped here first).
    function _junction(bytes calldata p, uint256 n, uint256 j) private view returns (address to, bool net) {
        uint8 k = LeanPlan4Codec.kind(p, j);
        uint256 next = j + 1 == n ? 0 : j + 1;
        uint8 kNext = LeanPlan4Codec.kind(p, next);
        address token = LeanPlan4Codec.tokenOut(p, j);
        if (LeanPlan4Codec.isV4(k) && LeanPlan4Codec.isV4(kNext) && _currency(k, token) == _currency(kNext, token)) {
            return (address(0), true);
        }
        if (next != 0 && kNext == 2 && !(j == 0 && k == 2) && _currency(k, token) == token) {
            return (LeanPlan4Codec.pool(p, next), false);
        }
        return (address(this), false);
    }

    /// The currency a hop of kind `k` names `token` by in PoolManager: native
    /// ETH, `address(0)`, for kind 5's WETH side.
    function _currency(uint8 k, address token) private pure returns (address) {
        return k == 5 && token == WETH ? address(0) : token;
    }

    /// One exact-input v4 swap of hop `i`: what it owes PoolManager and what
    /// PoolManager credits it. A kind 5 pool's currency0 is native ETH, which
    /// the plan names WETH.
    function _v4Swap(bytes calldata p, uint256 i, uint256 amountIn) private returns (uint256 paid, uint256 got) {
        address tokenIn = LeanPlan4Codec.tokenIn(p, i);
        address tokenOut = LeanPlan4Codec.tokenOut(p, i);
        bool zeroForOne;
        PoolKey4 memory key;
        if (LeanPlan4Codec.kind(p, i) == 5) {
            zeroForOne = tokenIn == WETH;
            key.currency1 = zeroForOne ? tokenOut : tokenIn;
        } else {
            zeroForOne = tokenIn < tokenOut;
            (key.currency0, key.currency1) = zeroForOne ? (tokenIn, tokenOut) : (tokenOut, tokenIn);
        }
        key.fee = LeanPlan4Codec.fee(p, i);
        key.tickSpacing = LeanPlan4Codec.tickSpacing(p, i);
        key.hooks = LeanPlan4Codec.pool(p, i);
        int256 delta = IPoolManager4(POOL_MANAGER).swap(
            key, SwapParams4(zeroForOne, -int256(amountIn), zeroForOne ? MIN_LIMIT : MAX_LIMIT), ""
        );
        int128 amount0 = int128(delta >> 128);
        int128 amount1 = int128(delta);
        (int128 owed, int128 credited) = zeroForOne ? (amount0, amount1) : (amount1, amount0);
        if (owed > 0 || credited <= 0) revert V4Delta();
        (paid, got) = (uint256(int256(-owed)), uint256(int256(credited)));
    }

    /// Pay PoolManager `amount` of `token` against what is owed it: native
    /// ETH, unwrapped, for kind 5's WETH side. No currency is synced when ETH
    /// is settled by value (each ERC-20 settle clears it).
    function _settle(uint8 k, address token, uint256 amount) private {
        if (_currency(k, token) == address(0)) {
            IWeth4(WETH).withdraw(amount);
            IPoolManager4(POOL_MANAGER).settle{value: amount}();
            return;
        }
        IPoolManager4(POOL_MANAGER).sync(token);
        _transfer(token, POOL_MANAGER, amount);
        IPoolManager4(POOL_MANAGER).settle();
    }

    /// Take `amount` of `token` from PoolManager to `to`: native ETH is taken
    /// here and wrapped first.
    function _take(uint8 k, address token, uint256 amount, address to) private {
        if (_currency(k, token) != address(0)) {
            IPoolManager4(POOL_MANAGER).take(token, to, amount);
            return;
        }
        IPoolManager4(POOL_MANAGER).take(address(0), address(this), amount);
        IWeth4(WETH).deposit{value: amount}();
        if (to != address(this)) _transfer(WETH, to, amount);
    }

    /// What an Aerodrome v2 hop pays for `amountIn`: the plan's fee off the
    /// input, then the product on the reserves `run` loaded (P0-1c). The
    /// sizers quote the same expression, so with the input they quoted it is
    /// the output they quoted.
    function _aeroOut(bytes calldata p, uint256 i, uint256 amountIn) private view returns (uint256) {
        uint256 r = _tload(T_RESERVES + i);
        uint256 afterFee = amountIn - LeanSwapMath4.mulDiv(amountIn, LeanPlan4Codec.fee(p, i), PPM);
        return LeanSwapMath4.mulDiv(afterFee, uint128(r), (r >> 128) + afterFee);
    }

    function _size(bytes calldata p, Leg[] memory legs) private view returns (Sized memory) {
        uint256 cap = LeanPlan4Codec.cap(p);
        uint256 rate = LeanPlan4Codec.rate(p);
        uint256 maxSteps = LeanPlan4Codec.maxSteps(p);
        if (legs.length == 2) return LeanSizer4.size(legs[0], legs[1], cap, tx.gasprice, rate, maxSteps);
        return LeanSizerN.size(legs, cap, tx.gasprice, rate, maxSteps);
    }

    /// The gas still to come when `run` predicts the floor: the swaps, the
    /// overhead and the size's crossings, less `hookSaving` for each hooked
    /// hop that is not its pool's first swap this block (P0-7).
    function _gasAhead(bytes calldata p, uint256 crossGas, uint256 cached) private pure returns (uint256) {
        uint256 ahead = LeanPlan4Codec.swapGas(p) + LeanPlan4Codec.gasOverhead(p) + crossGas;
        uint256 hooked;
        for (; cached != 0; cached >>= 1) {
            hooked += cached & 1;
        }
        uint256 saving = hooked * LeanPlan4Codec.hookSaving(p);
        return ahead > saving ? ahead - saving : 0;
    }

    /// A wei amount in the start token, rounded up: 1:1 at rate 0 (WETH).
    function _toStart(uint256 wei_, uint256 rate) private pure returns (uint256) {
        return rate == 0 ? wei_ : LeanSwapMath4.mulDivUp(wei_, rate, 1e18);
    }

    /// A transfer that tolerates tokens returning nothing, and refuses one
    /// returning false.
    function _transfer(address token, address to, uint256 amount) private {
        (bool ok, bytes memory data) = token.call(abi.encodeWithSelector(IERC20Min4.transfer.selector, to, amount));
        if (!ok || (data.length != 0 && !abi.decode(data, (bool)))) revert TransferFailed();
    }

    function _tstore(uint256 slot, uint256 value) private {
        assembly {
            tstore(slot, value)
        }
    }

    function _tload(uint256 slot) private view returns (uint256 value) {
        assembly {
            value := tload(slot)
        }
    }
}
