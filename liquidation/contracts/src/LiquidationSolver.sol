// SPDX-License-Identifier: BSD-3-Clause-Clear
pragma solidity 0.8.26;

import {Position, LiqPlan} from "./LiqTypes.sol";

error NoProfit();
error BadParams();

interface IAavePoolView {
    function getUserAccountData(address user)
        external
        view
        returns (
            uint256 totalCollateralBase,
            uint256 totalDebtBase,
            uint256 availableBorrowsBase,
            uint256 currentLiquidationThreshold,
            uint256 ltv,
            uint256 healthFactor
        );
}

interface IDebtTokenView {
    function balanceOf(address) external view returns (uint256);
}

interface IAaveOracleView {
    function getAssetPrice(address asset) external view returns (uint256);
}

/// Compute-side batch assembly for the liquidation executor — the compute step of a BEX request.
/// The builder staticcalls it against the live state of the block under construction: positions
/// are evaluated on the prices the block actually holds, after whatever oracle update landed
/// earlier in it. That is the whole game. Every liquidator outside the builder predicts which
/// positions the next update will push under; this compute reads the update already placed and
/// knows. If nothing clears, it reverts and no execute is signed — the evaluation costs the
/// builder a staticcall and the operator nothing at all.
///
/// The assembly steps:
///   1. Health-check every watched user on the pool's own accounting. Positions at or above
///      water are skipped, not fatal: in a cascade the watch set always holds the merely sick
///      beside the dying.
///   2. For each liquidatable user, the exact debt from the variable-debt token, and the cover:
///      the full debt when the health factor is below Aave's full-close threshold, half of it
///      otherwise — mirroring the close factor the pool will enforce at settlement.
///   3. Profit is estimated honestly, because estimation is all a compute can do: seizure is
///      the covered debt's oracle value scaled by the liquidation bonus, the cost is the same
///      debt converted at the oracle price plus the pool fee and the operator's slippage
///      allowance. Oracle and pool part ways in a real cascade, so the estimate is deliberately
///      conservative and the executor's atomic floor is the enforcement that actually binds —
///      the solver's job is to keep obviously empty batches from costing evaluations, not to
///      be right to the wei.
///   4. The batch is capped: gas per liquidation is bounded, and the measured anatomy of the
///      production flow is per-pair sweeps of at most a few dozen positions.
///
/// The returned plan is the executor's LiqPlan encoding exactly, ready to be appended into the
/// execute calldata. Reads are confined to the pool, the oracle, and the debt token — all state
/// the builder can cache against until those words change.
///
/// What this solver deliberately does not do: no cross-asset batches (the executor is
/// homogeneous by design), no oracle-price sanity bounds (the floor covers it), no position
/// ordering inside the batch beyond input order (the operator curates the watch set by size,
/// and in a cascade everything pays). Craft in the open, alpha left to the operator.
contract LiquidationSolver {
    /// Aave closes half the debt of a position whose health factor sits at or above this, and
    /// all of it below — the CLOSE_FACTOR_HF_THRESHOLD of the pool, in ray-less 1e18 terms.
    uint256 internal constant FULL_CLOSE_HF = 0.95e18;
    /// Positions per batch at most: measured mainnet batches reach the mid-forties; cap lower,
    /// because the compute pays for every position it checks.
    uint256 internal constant MAX_BATCH = 32;

    address public immutable aavePool;
    address public immutable aaveOracle;
    address public immutable weth;
    address public immutable variableDebtToken;
    address public immutable aWeth;

    constructor(address _aavePool, address _aaveOracle, address _weth, address _variableDebtToken, address _aWeth) {
        if (
            _aavePool == address(0) || _aaveOracle == address(0) || _weth == address(0)
                || _variableDebtToken == address(0) || _aWeth == address(0)
        ) {
            revert BadParams();
        }
        aavePool = _aavePool;
        aaveOracle = _aaveOracle;
        weth = _weth;
        variableDebtToken = _variableDebtToken;
        aWeth = _aWeth;
    }

    struct SolveParams {
        address[] users; // the watch set, operator-curated, largest-first
        address pool; // the funding Uniswap V3 WETH/debtAsset venue
        address debtAsset; // the debt asset of the batch (its variable debt token is immutable)
        bool zeroForOne; // funding-swap direction, operator-verified against the pool
        uint256 debtDecimals; // the debt asset's decimals (6 for the majors): the estimate's unit conversion
        uint256 bonusBps; // liquidation bonus of the collateral, e.g. 500 for 5%
        uint256 conversionBps; // slippage allowance over oracle-value conversion, incl. pool fee
        uint160 sqrtPriceLimitX96; // conversion-cost bound passed to the plan verbatim; zero is unbounded
        uint256 minProfitWei; // the operator's floor: below it, no batch is worth a block slot
        uint256 weiPerGas; // gas-cost coverage the plan must clear, wei per modelled gas unit
        uint256 executeGas; // modelled execute gas for the batch at cap (operator-measured)
        uint256 maxCoverAmount; // the liquidity cap: the most debt one batch covers, in debt units
        uint16 builderShareBps;
        address recipient;
        bytes32 tag;
    }

    /// Evaluate the watch set on the block's own state and assemble the batch, or revert
    /// NoProfit. Returns the executor's LiqPlan itself: the builder appends this return data
    /// to the execute selector verbatim, so what the compute encodes is what the chain runs.
    function solve(SolveParams calldata p) external view returns (LiqPlan memory) {
        if (p.users.length == 0 || p.users.length > MAX_BATCH) revert BadParams();
        if (p.bonusBps > 2_000 || p.conversionBps > 2_000) revert BadParams();
        if (p.debtDecimals > 18) revert BadParams();

        uint256 wethPrice = IAaveOracleView(aaveOracle).getAssetPrice(weth); // 8dp USD per WETH
        uint256 debtPrice = IAaveOracleView(aaveOracle).getAssetPrice(p.debtAsset);

        Position[] memory positions = new Position[](p.users.length);
        uint256 totalCover;
        uint256 n;
        for (uint256 i; i < p.users.length; ++i) {
            uint256 cover = _evaluateUser(p, p.users[i], wethPrice, debtPrice);
            if (cover == 0) continue;
            positions[n++] = Position(p.users[i], cover);
            totalCover += cover;
        }
        if (n == 0) revert NoProfit();

        // compact the array
        assembly {
            mstore(positions, n)
        }

        // Honest estimation, deliberately conservative. Debt amounts carry the asset's own
        // decimals; oracle prices are 8dp USD per whole token, so scaling to 18dp WETH units
        // runs through 10^(18 - debtDecimals). Both sides of the comparison scale alike, but
        // the profit magnitude depends on it absolutely, so the conversion is exact.
        uint256 scale = 10 ** (18 - p.debtDecimals);
        uint256 baseWeth = totalCover * scale * debtPrice / wethPrice;
        uint256 seizureWeth = baseWeth * (10_000 + p.bonusBps) / 10_000;
        uint256 costWeth = baseWeth * (10_000 + p.conversionBps) / 10_000;
        if (seizureWeth <= costWeth) revert NoProfit();
        uint256 profit = seizureWeth - costWeth;

        uint256 minProfit = p.minProfitWei;
        uint256 gasFloor = p.weiPerGas * p.executeGas;
        if (gasFloor > minProfit) minProfit = gasFloor;
        if (profit < minProfit) revert NoProfit();

        return LiqPlan({
            pool: p.pool,
            debtAsset: p.debtAsset,
            zeroForOne: p.zeroForOne,
            debtAmount: totalCover,
            sqrtPriceLimitX96: p.sqrtPriceLimitX96,
            positions: positions,
            minProfit: minProfit,
            builderShareBps: p.builderShareBps,
            recipient: p.recipient,
            tag: p.tag
        });
    }

    /// The cover for one user, or zero when the position does not belong in the batch:
    /// healthy, dust-trapped, unpriced, or collateral-less. All the Aave arithmetic of the
    /// batch lives here, one position at a time.
    function _evaluateUser(SolveParams calldata p, address user, uint256 wethPrice, uint256 debtPrice)
        internal
        view
        returns (uint256 cover)
    {
        uint256 hf;
        try IAavePoolView(aavePool).getUserAccountData(user) returns (
            uint256 cb, uint256 db, uint256 ab, uint256 lt, uint256 ltv, uint256 hfOut
        ) {
            (cb, db, ab, lt, ltv); // unused; the health factor is the whole question
            hf = hfOut;
        } catch {
            return 0; // a user the pool cannot even price is not this batch's problem
        }
        if (hf >= 1e18) return 0;
        uint256 debt = IDebtTokenView(variableDebtToken).balanceOf(user);
        if (debt == 0) return 0;

        // the cover mirrors the pool's close factor: everything below the full-close
        // threshold, half otherwise. That factor is a maximum, not a mandate: the funding
        // swap is also the conversion, and its price impact and tick-crossing gas are
        // superlinear in size. Measured on the canonical WETH/USDC pool (2026-12-27, QuoterV2):
        // negligible impact to ~$500k, +0.7% at $1M with swap gas 1.2M of the 2M execute cap,
        // +5% at $2M with 3.6M gas, unquotable beyond $4M. A max close past the cap cannot
        // land at all; a capped bite lands, and because a partial close leaves the position
        // underwater, the lane fragments whales across consecutive blocks for free.
        cover = hf < FULL_CLOSE_HF ? debt : debt / 2;
        if (cover > p.maxCoverAmount) cover = p.maxCoverAmount;

        // the cover discipline the live replays taught, in Aave's own arithmetic. First the
        // exact debt a full seizure of the collateral repays - the same inverse computation
        // LiquidationLogic performs:
        //   debtNeeded = ceil((collateralPrice * balance * debtUnit) / (debtPrice * collateralUnit) * 1e4 / bonus)
        uint256 debtUnit = 10 ** p.debtDecimals;
        uint256 balance = IDebtTokenView(aWeth).balanceOf(user);
        if (balance == 0) return 0;
        uint256 debtNeeded = (wethPrice * balance * debtUnit) / (debtPrice * 1e18);
        // percentDivCeil by the bonus: rounding up, mirroring percentDivCeil exactly
        debtNeeded = (debtNeeded * 10_000 + (10_000 + p.bonusBps) - 1) / (10_000 + p.bonusBps);

        if (cover == debt && cover < debtNeeded) {
            // the cleanest path there is: the debt dies completely, and the dust rule's first
            // prong is satisfied whatever the collateral remainder looks like
            return cover;
        }

        if (cover >= debtNeeded) {
            // collateral-bound. Exact full seizure is a rounding knife-edge: interest accrues
            // by the wei between solve and execute, and a remainder of one wei of collateral
            // trips MustNotLeaveDust. Margin is the answer, not exactness: consume at most 90%
            // of the collateral-backed cover, so both leftovers clear the dust floor by size,
            // and validate the floor arithmetic below like any partial.
            cover = debtNeeded * 90 / 100;
        }

        // the partial path answers to the dust rule: aave reverts unless both leftovers clear
        // 1000e8 base. A position the rules cannot take is skipped, not fudged.
        {
            uint256 debtLeft = (debt - cover) * debtPrice / debtUnit;
            uint256 seizedWeth = cover * debtPrice * 1e18 / debtUnit / wethPrice * (10_000 + p.bonusBps) / 10_000;
            uint256 colLeft = (balance - seizedWeth) * wethPrice / 1e18;
            if (debtLeft < 1_000e8 || colLeft < 1_000e8) return 0;
        }
    }
}
