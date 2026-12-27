// SPDX-License-Identifier: BSD-3-Clause-Clear
pragma solidity 0.8.26;

import {ForkTest, IAaveOracle, IAavePool, IDebtToken} from "./ForkTest.sol";
import {LiquidationSolver, NoProfit} from "../src/LiquidationSolver.sol";
import {LiqPlan} from "../src/LiqTypes.sol";

/// Solver tests on the same fabrication harness as the executor's: real borrowed positions,
/// mocked crash, deterministic fork. The solver never sees a real cascade in testing either —
/// it does not need to, for the same reason: health is health.
contract LiquidationSolverTest is ForkTest {
    LiquidationSolver solver;
    address user1 = address(0x1111);
    address user2 = address(0x2222);
    address user3 = address(0x3333);

    function setUp() public override {
        super.setUp();
        solver = new LiquidationSolver(AAVE_POOL, AAVE_ORACLE, WETH, USDC_VARIABLE_DEBT, A_WETH);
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
            maxCoverAmount: type(uint256).max, // uncapped in the base harness; cap tests override
            builderShareBps: 8_500,
            recipient: address(0xB0B),
            tag: bytes32("solver-test")
        });
    }

    function testSolveAssemblesFullCloseBatch() public {
        _borrowMax(user1, 100 ether);
        _borrowMax(user2, 100 ether);
        _crashOracle(1, 2); // 50% — deep underwater, full close territory
        assertLt(_hf(user1), 0.95e18, "in full-close band");

        address[] memory users = new address[](2);
        users[0] = user1;
        users[1] = user2;
        LiqPlan memory plan = solver.solve(_params(users));

        assertEq(plan.positions.length, 2, "both positions assembled");
        uint256 d1 = IDebtToken(USDC_VARIABLE_DEBT).balanceOf(user1);
        // the fabricated positions hold ~100 WETH each: at the halved oracle the collateral
        // cap binds long before the full-close debt does - cover is the discounted cap
        assertTrue(plan.positions[0].debtToCover < d1, "collateral cap binds");
        assertTrue(plan.positions[0].debtToCover > d1 / 2, "cap still deep in the position");
        assertEq(plan.debtAmount, plan.positions[0].debtToCover + plan.positions[1].debtToCover, "total matches");
        assertGt(plan.minProfit, 0, "floor set");
    }

    function testSolveSkipsHealthyAndUnpriced() public {
        _borrowMax(user1, 100 ether);
        _crashOracle(1, 2);
        address[] memory users = new address[](3);
        users[0] = user3; // never borrowed — unpriced, skipped
        users[1] = user1; // underwater — assembled
        users[2] = user2; // never borrowed either
        LiqPlan memory plan = solver.solve(_params(users));
        assertEq(plan.positions.length, 1, "only the dying");
        assertEq(plan.positions[0].user, user1);
    }

    function testNoProfitWithoutCrash() public {
        _borrowMax(user1, 100 ether);
        address[] memory users = new address[](1);
        users[0] = user1;
        vm.expectRevert(NoProfit.selector);
        solver.solve(_params(users));
    }

    function testHalfCloseInMildBand() public {
        _borrowMax(user1, 100 ether);
        // land the crash precisely in the half-close band: target hf 0.97e18
        uint256 hf0 = _hf(user1);
        require(hf0 > 1e18, "starts healthy");
        // hf scales linearly in the collateral price: crash price ratio = 0.97e18 / hf0
        uint256 real = IAaveOracle(AAVE_ORACLE).getAssetPrice(WETH);
        vm.mockCall(
            AAVE_ORACLE,
            abi.encodeWithSelector(IAaveOracle.getAssetPrice.selector, WETH),
            abi.encode(real * 97e16 / hf0)
        );
        uint256 hf = _hf(user1);
        assertGt(hf, 0.95e18, "above full-close threshold");
        assertLt(hf, 1e18, "below water");

        address[] memory users = new address[](1);
        users[0] = user1;
        LiqPlan memory plan = solver.solve(_params(users));
        uint256 debt = IDebtToken(USDC_VARIABLE_DEBT).balanceOf(user1);
        assertEq(plan.positions[0].debtToCover, (debt + 1) / 2, "half close in the mild band");
    }

    function testCoverCapBinds() public {
        _borrowMax(user1, 100 ether);
        _crashOracle(1, 2);
        address[] memory users = new address[](1);
        users[0] = user1;
        LiquidationSolver.SolveParams memory params = _params(users);
        uint256 debt = IDebtToken(USDC_VARIABLE_DEBT).balanceOf(user1);
        uint256 cap = debt / 4;
        params.maxCoverAmount = cap;
        LiqPlan memory plan = solver.solve(params);
        assertEq(plan.positions[0].debtToCover, cap, "cover is the cap, not the close factor");
        assertEq(plan.debtAmount, cap, "batch total is the capped cover");
    }

    function testCoverCapAboveCloseFactorIsInert() public {
        _borrowMax(user1, 100 ether);
        _crashOracle(1, 2);
        address[] memory users = new address[](1);
        users[0] = user1;
        LiquidationSolver.SolveParams memory params = _params(users);
        uint256 debt = IDebtToken(USDC_VARIABLE_DEBT).balanceOf(user1);
        params.maxCoverAmount = debt * 2; // never binds
        LiqPlan memory plan = solver.solve(params);
        assertTrue(plan.positions[0].debtToCover < debt * 2, "uncapped outcome unchanged");
    }

    function testZeroCoverCapYieldsNoBatch() public {
        _borrowMax(user1, 100 ether);
        _crashOracle(1, 2);
        address[] memory users = new address[](1);
        users[0] = user1;
        LiquidationSolver.SolveParams memory params = _params(users);
        params.maxCoverAmount = 0;
        vm.expectRevert(NoProfit.selector);
        solver.solve(params);
    }
}
