// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Test} from "forge-std/Test.sol";
import {MockERC20} from "../../contracts/mocks/MockERC20.sol";
import {LeanExecutor3} from "../../contracts/lean/LeanExecutor3.sol";
import {DeployLeanExecutor3} from "../../script/DeployLeanExecutor3.s.sol";

/// Task 8.5 R40.1: the owner's deploy of the third lean executor. It is the
/// owner's, trades only for the trader, pays the owner, lets Morpho pull its
/// repayment in either start token, and is the code it logs. It is the owner's
/// transaction at the nonce the command names, so the same command run again
/// deploys no second copy.
contract DeployLeanExecutor3Test is Test {
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address constant MORPHO_BLUE = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    /// The owner's nonce at the deploy in use, 2026-11-29 (ARMED.md §6h).
    uint64 constant NONCE = 112;
    address owner = address(0xA11CE);
    address trader = address(0xB0B);

    function setUp() public {
        vm.chainId(8453);
        vm.etch(WETH, address(new MockERC20("Wrapped Ether", "WETH", 18)).code);
        vm.etch(USDC, address(new MockERC20("USD Coin", "USDC", 6)).code);
        vm.setNonce(owner, NONCE);
    }

    function testDeployScriptConfiguresTheExecutor() public {
        DeployLeanExecutor3 script = new DeployLeanExecutor3();
        (LeanExecutor3 lean, bytes32 codeHash) = script.run(owner, trader, NONCE);
        assertEq(address(lean), vm.computeCreateAddress(owner, NONCE), "the address the dry run prints");
        assertEq(vm.getNonce(owner), NONCE + 1, "the owner's transaction");
        assertEq(lean.owner(), owner);
        assertTrue(lean.executors(trader));
        assertFalse(lean.executors(owner), "the owner does not trade");
        assertEq(lean.profitRecipient(), owner);
        assertFalse(lean.isCircuitOpen());
        assertEq(MockERC20(WETH).allowance(address(lean), MORPHO_BLUE), type(uint256).max);
        assertEq(MockERC20(USDC).allowance(address(lean), MORPHO_BLUE), type(uint256).max, "Morpho pulls USDC too");
        assertEq(codeHash, keccak256(address(lean).code));
        assertEq(codeHash, address(lean).codehash);
    }

    function testTheDeployRefusesAnotherChain() public {
        vm.chainId(1);
        DeployLeanExecutor3 script = new DeployLeanExecutor3();
        vm.expectRevert(bytes("Base only"));
        script.run(owner, trader, NONCE);
    }

    /// A nonce the owner has already spent, or one it has not reached, sends
    /// nothing.
    function testTheDeployRefusesAnotherNonce() public {
        DeployLeanExecutor3 script = new DeployLeanExecutor3();
        vm.expectRevert(bytes(refusal(NONCE, NONCE - 1)));
        script.run(owner, trader, NONCE - 1);
        vm.expectRevert(bytes(refusal(NONCE, NONCE + 1)));
        script.run(owner, trader, NONCE + 1);
        assertEq(vm.getNonce(owner), NONCE, "nothing sent");
    }

    /// 2026-11-29: four and five minutes after the deploy at nonce 112, the
    /// owner's nonces 113 and 114 deployed two more copies (ARMED.md §5k). The
    /// same command, run again once its broadcast is mined, now refuses and
    /// names the copy it already deployed.
    function testTheSameCommandRunTwiceDeploysOneCopy() public {
        DeployLeanExecutor3 script = new DeployLeanExecutor3();
        (LeanExecutor3 lean,) = script.run(owner, trader, NONCE);
        vm.expectRevert(bytes(refusal(NONCE + 1, NONCE)));
        script.run(owner, trader, NONCE);
        assertEq(vm.getNonce(owner), NONCE + 1, "one deploy");
        assertGt(address(lean).code.length, 0, "the copy the refusal names");
        assertEq(vm.computeCreateAddress(owner, NONCE + 1).code.length, 0, "no second copy");
    }

    /// The script's refusal, when the owner's nonce is `next` and the command
    /// names `nonce`.
    function refusal(uint64 next, uint64 nonce) internal view returns (string memory) {
        return string.concat(
            "the owner's nonce is ",
            vm.toString(uint256(next)),
            ", not ",
            vm.toString(uint256(nonce)),
            ": code at ",
            vm.toString(vm.computeCreateAddress(owner, nonce)),
            " means this deploy went out at nonce ",
            vm.toString(uint256(nonce)),
            "; do not run it again"
        );
    }
}
