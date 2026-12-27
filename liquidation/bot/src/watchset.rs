//! `watchset.toml`: the positions the bot watches, and the constants of the batch's pair.
//!
//! The watch set is the operator's edge and the operator's responsibility, exactly like the
//! backrun recipe's cycles file: the recipe ships a small example, production means curating
//! your own. Discovery is a data problem - Aave `Borrow` events, position sizes, collateral
//! composition - and the README's evidence chapter covers what the forensic month taught about
//! which positions matter. What the bot needs here is the list itself, largest-first, plus the
//! pair constants every request shares.
use alloy::primitives::Address;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Clone, Debug, Deserialize)]
pub struct WatchSet {
    /// The Uniswap V3 WETH/debtAsset pool that funds and converts.
    pub pool: Address,
    /// The debt asset of the batch (the recipe ships the WETH/USDC pair).
    pub debt_asset: Address,
    /// The pool direction whose output leg is the debt asset.
    pub zero_for_one: bool,
    /// The debt asset's decimals.
    pub debt_decimals: u8,
    /// Liquidation bonus of the collateral, bps (500 for the canonical WETH pair).
    pub bonus_bps: u32,
    /// Slippage allowance over oracle-value conversion incl. pool fee, bps.
    pub conversion_bps: u32,
    /// Modelled execute gas per batch at the configured batch size.
    #[serde(with = "serde_u256")]
    pub execute_gas: alloy::primitives::U256,
    /// The liquidity cap: the most debt one position's cover reaches, in debt units.
    /// Aave's close factor is a maximum, not a mandate — past this size the funding
    /// swap's tick-crossing gas and price impact make the execute unlandable. Measured
    /// against the canonical pool with QuoterV2; see the solver source for the curve.
    #[serde(with = "serde_u256")]
    pub max_cover: alloy::primitives::U256,
    /// The positions, largest-first. Curated: positions whose collateral is the batch's and
    /// whose size pays for inclusion when they go.
    pub users: Vec<Address>,
}

pub fn load_watchset(path: &Path) -> Result<WatchSet> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let ws: WatchSet =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    if ws.users.is_empty() {
        anyhow::bail!("{}: users is empty", path.display());
    }
    if ws.users.len() > 256 {
        anyhow::bail!(
            "{}: {} users is beyond a sane watch set",
            path.display(),
            ws.users.len()
        );
    }
    Ok(ws)
}

/// Shard the watch set into batches of `size`, preserving order: the largest positions go in
/// the first requests, because under gas pressure the order matters.
pub fn shards(users: &[Address], size: usize) -> Vec<Vec<Address>> {
    users.chunks(size).map(|c| c.to_vec()).collect()
}

mod serde_u256 {
    use alloy::primitives::U256;
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<U256, D::Error> {
        let v = toml::Value::deserialize(d)?;
        let s = match v {
            toml::Value::String(s) => s,
            toml::Value::Integer(i) => i.to_string(),
            _ => {
                return Err(serde::de::Error::custom(
                    "execute_gas must be a decimal string",
                ))
            }
        };
        s.parse().map_err(serde::de::Error::custom)
    }
}
