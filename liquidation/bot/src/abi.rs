//! The contract ABI the bot uses: `Position` and `LiqPlan` of `contracts/src/LiqTypes.sol`,
//! the `LiquidationSolver` compute input and the `LiquidationExecutor` function and event,
//! and the custom errors the bot names.
use alloy::sol;

sol! {
    struct Position { address user; uint256 debtToCover; }

    struct LiqPlan {
        address pool;
        address debtAsset;
        bool zeroForOne;
        uint256 debtAmount;
        uint160 sqrtPriceLimitX96;
        Position[] positions;
        uint256 minProfit;
        uint256 builderShareBps;
        address recipient;
        bytes32 tag;
    }

    /// Mirrors `SolveParams` in `contracts/src/LiquidationSolver.sol`, field for field.
    struct SolveParams {
        address[] users;
        address pool;
        address debtAsset;
        bool zeroForOne;
        uint256 debtDecimals;
        uint256 bonusBps;
        uint256 conversionBps;
        uint160 sqrtPriceLimitX96;
        uint256 minProfitWei;
        uint256 weiPerGas;
        uint256 executeGas;
        uint256 maxCoverAmount;
        uint16 builderShareBps;
        address recipient;
        bytes32 tag;
    }

    error NoProfit();
    error BadParams();
    error ProfitBelowPlan();
    error RepayImpossible();
    error InclusionBarUnpayable();

    interface ILiquidationSolver {
        function solve(SolveParams params) external view returns (LiqPlan memory);
    }

    interface ILiquidationExecutor {
        function execute(LiqPlan plan) external;
        /// `tag`: the sender's self-declared label (`request::tag`), not authenticated.
        event BatchLiquidated(bytes32 indexed tag, uint256 positionsTried, uint256 positionsCleared, uint256 profit, uint256 paidToCoinbase);
    }
}
