// SPDX-License-Identifier: BSD-3-Clause-Clear
pragma solidity 0.8.26;

// Fork suites pin this block. Hosted RPCs keep limited state history (Lava serves roughly the
// last ten thousand blocks), so a pin rots out of the archive window in about a day and fork
// tests start failing in setUp with "insufficient changesets". Repin to a live block, or override
// per run without editing: FORK_BLOCK=<block> forge test (see test/Fork.t.sol vm.envOr).
uint256 constant FORK_BLOCK = 26696500;
