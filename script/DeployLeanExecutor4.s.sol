// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Script, console2} from "forge-std/Script.sol";
import {LeanExecutor4} from "../contracts/lean/LeanExecutor4.sol";

/// P0-1: deploy the fourth lean executor on Base, owned by `owner`, trading for
/// `trader`, paying its profit to `owner`. It borrows from no lender, so it
/// grants no allowance: every pool and PoolManager is paid by transfer.
///
/// The runtime does not drive this executor yet (it signs plan 3 for
/// `armed.sized.executor3`): wire plan 4 before arming it, and pin the logged
/// code hash there as `executor3`'s is pinned.
///
/// `via_ir` bytecode depends on the compile set, so the owner deploys from a
/// clean build of this script alone and checks the printed hash:
///
///   forge clean && forge build script/DeployLeanExecutor4.s.sol
///   forge script script/DeployLeanExecutor4.s.sol --sig "run(address,address)" <owner> <trader> \
///     --rpc-url https://mainnet.base.org --sender <owner>                                   # dry run
///   (the same, with --broadcast --interactive)                                              # the owner
contract DeployLeanExecutor4 is Script {
    function run(address owner, address trader) external returns (LeanExecutor4 lean, bytes32 codeHash) {
        require(block.chainid == 8453, "Base only");
        vm.startBroadcast();
        lean = new LeanExecutor4(owner, trader, owner);
        vm.stopBroadcast();
        // Forge simulates the whole script before it broadcasts anything, so a
        // failed check here stops the deploy as well as the dry run.
        require(lean.owner() == owner && lean.executors(trader) && lean.profitRecipient() == owner, "not configured");
        require(!lean.isCircuitOpen(), "circuit open");
        codeHash = keccak256(address(lean).code);
        console2.log("LeanExecutor4", address(lean));
        console2.log("runtime code hash");
        console2.logBytes32(codeHash);
    }
}
