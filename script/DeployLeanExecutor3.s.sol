// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {Script, console2} from "forge-std/Script.sol";
import {LeanExecutor3} from "../contracts/lean/LeanExecutor3.sol";

interface IAllowance {
    function allowance(address owner, address spender) external view returns (uint256);
}

/// R40.1: deploy the third lean executor on Base, owned by `owner`, trading for
/// `trader`, paying its profit to `owner`. Then authorize the armed senders in
/// one batch (`AuthorizeArmedSenders --sig "runBatch()"`). The logged code hash
/// is the configuration's `armed.sized.executor3.code_hash`.
///
/// `via_ir` bytecode depends on the compile set, so the owner deploys from a
/// clean build of this script alone and checks the printed hash.
///
/// The owner sends the deploy (the `--interactive` key must be the owner's),
/// at the nonce given (N). Read N once with `cast nonce`, before the dry run,
/// and type the same number into both runs. The dry run prints the address
/// the deploy lands at: set the senders file's `executor` to it before the
/// broadcast. Once the broadcast is mined the owner's nonce is past N, so the
/// same command run again reverts in simulation and sends nothing. Never
/// write `$(cast nonce …)` into the command: a re-run would read the next
/// nonce and deploy another copy, as every re-run did before this check
/// (the unused copies at the owner's nonces 113 and 114, ops/host/ARMED.md §5k).
///
///   cast nonce <owner> --rpc-url https://mainnet.base.org                                   # N
///   forge clean && forge build script/DeployLeanExecutor3.s.sol
///   forge script script/DeployLeanExecutor3.s.sol --sig "run(address,address,uint64)" <owner> <trader> <N> \
///     --rpc-url https://mainnet.base.org --sender <owner>                                   # dry run
///   (the same, with --broadcast --interactive)                                              # the owner
contract DeployLeanExecutor3 is Script {
    function run(address owner, address trader, uint64 nonce) external returns (LeanExecutor3 lean, bytes32 codeHash) {
        require(block.chainid == 8453, "Base only");
        address at = vm.computeCreateAddress(owner, nonce);
        uint64 next = vm.getNonce(owner);
        if (next != nonce) {
            revert(
                string.concat(
                    "the owner's nonce is ",
                    vm.toString(uint256(next)),
                    ", not ",
                    vm.toString(uint256(nonce)),
                    ": code at ",
                    vm.toString(at),
                    " means this deploy went out at nonce ",
                    vm.toString(uint256(nonce)),
                    "; do not run it again"
                )
            );
        }
        console2.log("LeanExecutor3 deploys to", at, "at the owner's nonce", uint256(nonce));
        vm.startBroadcast(owner);
        lean = new LeanExecutor3(owner, trader, owner);
        vm.stopBroadcast();
        // Forge simulates the whole script before it broadcasts anything, so a
        // failed check here stops the deploy as well as the dry run.
        require(address(lean) == at, "not at the owner's nonce");
        require(lean.owner() == owner && lean.executors(trader) && lean.profitRecipient() == owner, "not configured");
        require(
            IAllowance(lean.USDC()).allowance(address(lean), lean.MORPHO_BLUE()) == type(uint256).max,
            "Morpho cannot pull USDC"
        );
        codeHash = keccak256(address(lean).code);
        console2.log("LeanExecutor3", address(lean));
        console2.log("runtime code hash (armed.sized.executor3.code_hash)");
        console2.logBytes32(codeHash);
    }
}
