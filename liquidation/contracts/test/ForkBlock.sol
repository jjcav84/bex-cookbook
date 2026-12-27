// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

// The pinned fork block for every suite in this recipe.
//
// Pinned for determinism. Must sit inside the node's state-retention window: on a default
// erigon changeset window (~10k blocks) refresh it monthly; on a full archive node it never
// needs touching. The fabricated positions make any recent block work, so moving it forward
// is safe; move it deliberately, in one commit, never casually.
uint256 constant FORK_BLOCK = 26_720_000;
