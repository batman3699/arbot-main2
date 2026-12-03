// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Test} from "forge-std/Test.sol";
import {MockERC20} from "../../contracts/mocks/MockERC20.sol";
import {LeanExecutor4} from "../../contracts/lean/LeanExecutor4.sol";
import {DeployLeanExecutor4} from "../../script/DeployLeanExecutor4.s.sol";

/// P0-1: the owner's deploy of the fourth lean executor. It is the owner's,
/// trades only for the trader, pays the owner, grants no allowance to anyone,
/// and is the code it logs.
contract DeployLeanExecutor4Test is Test {
    address constant WETH = 0x4200000000000000000000000000000000000006;
    address constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address constant MORPHO_BLUE = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    address constant POOL_MANAGER = 0x498581fF718922c3f8e6A244956aF099B2652b2b;
    address owner = address(0xA11CE);
    address trader = address(0xB0B);

    function setUp() public {
        vm.chainId(8453);
        vm.etch(WETH, address(new MockERC20("Wrapped Ether", "WETH", 18)).code);
        vm.etch(USDC, address(new MockERC20("USD Coin", "USDC", 6)).code);
    }

    function testDeployScriptConfiguresTheExecutor() public {
        DeployLeanExecutor4 script = new DeployLeanExecutor4();
        (LeanExecutor4 lean, bytes32 codeHash) = script.run(owner, trader);
        assertEq(lean.owner(), owner);
        assertTrue(lean.executors(trader));
        assertFalse(lean.executors(owner), "the owner does not trade");
        assertEq(lean.profitRecipient(), owner);
        assertFalse(lean.isCircuitOpen());
        for (uint256 i; i < 2; i++) {
            MockERC20 t = MockERC20(i == 0 ? WETH : USDC);
            assertEq(t.allowance(address(lean), MORPHO_BLUE), 0, "no lender");
            assertEq(t.allowance(address(lean), POOL_MANAGER), 0, "paid by transfer");
        }
        assertEq(codeHash, keccak256(address(lean).code));
        assertEq(codeHash, address(lean).codehash);
        assertLt(address(lean).code.length, 24_577, "EIP-170");
    }

    function testTheDeployRefusesAnotherChain() public {
        vm.chainId(1);
        DeployLeanExecutor4 script = new DeployLeanExecutor4();
        vm.expectRevert(bytes("Base only"));
        script.run(owner, trader);
    }
}
