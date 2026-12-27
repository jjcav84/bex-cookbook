// SPDX-License-Identifier: BSD-3-Clause-Clear
pragma solidity 0.8.26;

import {console} from "forge-std/Test.sol";
import {ForkTest, IAaveOracle} from "./ForkTest.sol";
import {LiquidationExecutor} from "../src/LiquidationExecutor.sol";
import {LiquidationSolver} from "../src/LiquidationSolver.sol";
import {Position, LiqPlan} from "../src/LiqTypes.sol";

/// The cascade simulation: the recipe's end-to-end proof, and the closest thing to watching the
/// production machine work without a builder in the loop. Three acts, one block.
///
///   ACT 1 - calm market. Three real positions borrowed near max LTV on forked mainnet state.
///           The solver is invoked exactly as the builder's compute lane would invoke it, and
///           correctly refuses: nothing to liquidate, no execute signed, nothing burned. This
///           is the quiet-day behavior - the machine doing nothing, correctly, for weeks.
///   ACT 2 - the cascade. The oracle price update lands (mocked - the fabrication harness the
///           whole suite uses, because the executor cannot tell a real crash from a written one).
///           The same solver call now assembles the batch and returns the executor's plan itself.
///   ACT 3 - the execute. The solver's return feeds the executor verbatim, exactly as the BEX
///           wire carries it: compute returndata appended to the execute selector. One
///           transaction: flash-swap borrow, three liquidations, seizure, conversion, repayment,
///           coinbase paid the builder share, remainder to the recipient.
///
/// The profit magnitude is inflated by the fabrication: seizure is priced at the crashed oracle
/// while conversion runs at the pool's pre-crash liquidity. In a real cascade the pool leads the
/// oracle down and the margin is thinner - the README's evidence chapter is honest about this.
/// What the simulation proves exactly is the machinery: discovery, assembly, atomic execution,
/// and the payment discipline, against real Aave state, real Uniswap liquidity, real tokens.
contract CascadeSimulationTest is ForkTest {
    LiquidationExecutor executor;
    LiquidationSolver solver;
    address recipient = address(0xB0B);

    // specimen-scaled positions: the forensic month's ordinary sweep sizes
    address u1 = address(0x1111); // ~60k USDC debt
    address u2 = address(0x2222); // ~110k
    address u3 = address(0x3333); // ~170k

    function setUp() public override {
        super.setUp();
        executor = new LiquidationExecutor(AAVE_POOL, WETH);
        solver = new LiquidationSolver(AAVE_POOL, AAVE_ORACLE, WETH, USDC_VARIABLE_DEBT, A_WETH);
    }

    function _watchSet() internal view returns (address[] memory users) {
        users = new address[](3);
        users[0] = u1;
        users[1] = u2;
        users[2] = u3;
    }

    function _params(address[] memory users) internal view returns (LiquidationSolver.SolveParams memory) {
        return LiquidationSolver.SolveParams({
            users: users,
            pool: USDC_WETH_POOL,
            debtAsset: USDC,
            zeroForOne: false,
            sqrtPriceLimitX96: 0,
            debtDecimals: 6,
            bonusBps: 500,
            conversionBps: 100,
            minProfitWei: 0.001 ether,
            weiPerGas: 0,
            executeGas: 2_500_000,
            maxCoverAmount: type(uint256).max, // cascade harness tests mechanics, not sizing
            builderShareBps: 8_500,
            recipient: recipient,
            tag: bytes32("cascade-sim")
        });
    }

    function testCascadeEndToEnd() public {
        // ---- ACT 1: calm market ------------------------------------------------
        _borrowMax(u1, 50 ether);
        _borrowMax(u2, 100 ether);
        _borrowMax(u3, 150 ether);

        console.log("=== ACT 1: the calm market ===");
        console.log("u1 health factor (1e18 = waterline):", _hf(u1));
        console.log("u2 health factor:", _hf(u2));
        console.log("u3 health factor:", _hf(u3));

        // the compute lane runs the solve every block and correctly refuses, for weeks
        try solver.solve(_params(_watchSet())) {
            revert("solver should refuse a healthy watch set");
        } catch {
            console.log("solver: NoProfit - nothing to do, no execute signed, nothing burned");
        }

        // ---- ACT 2: the cascade ------------------------------------------------
        uint256 real = IAaveOracle(AAVE_ORACLE).getAssetPrice(WETH);
        console.log("=== ACT 2: the price update lands ===");
        console.log("WETH oracle before:", real);
        _crashOracle(60, 100); // -40%: the shape of a real cascade print
        console.log("WETH oracle after: ", IAaveOracle(AAVE_ORACLE).getAssetPrice(WETH));
        console.log("u1 hf now:", _hf(u1));
        console.log("u2 hf now:", _hf(u2));
        console.log("u3 hf now:", _hf(u3));

        // the same solve call, same calldata shape, now assembles the batch into the plan itself
        LiqPlan memory plan = solver.solve(_params(_watchSet()));
        console.log("solver: batch assembled - positions:", plan.positions.length);
        console.log("total cover (USDC, 6dp):", plan.debtAmount);
        console.log("profit floor (wei):", plan.minProfit);
        for (uint256 i; i < plan.positions.length; ++i) {
            console.log("  position", i, "cover:", plan.positions[i].debtToCover);
        }

        // ---- ACT 3: the execute ------------------------------------------------
        console.log("=== ACT 3: one transaction ===");
        // the plan the compute returned is the execute argument, verbatim: that is the wire
        uint256 coinbaseBefore = block.coinbase.balance;
        uint256 recipientBefore = recipient.balance;
        uint256 u1debtBefore = _usdcDebt(u1);

        vm.prank(block.coinbase);
        executor.execute(plan);

        console.log("coinbase (builder) paid:", block.coinbase.balance - coinbaseBefore);
        console.log("recipient (operator) remainder:", recipient.balance - recipientBefore);
        console.log("u1 debt before:", u1debtBefore, " after:", _usdcDebt(u1));
        assertGt(recipient.balance - recipientBefore, 0, "operator paid");
        assertGt(block.coinbase.balance - coinbaseBefore, 0, "builder paid");
        // the margin discipline leaves a sliver by design: the 90% collateral path never
        // touches the rounding knife-edge, so the position survives reduced, not closed
        assertLt(_usdcDebt(u1), u1debtBefore / 2, "u1 debt mostly swept");
        assertGt(_usdcDebt(u1), 0, "margin sliver remains, as designed");
    }
}
