//! The sim gate of `bex-backrun run` (`sim_gate = true`): probe before you send.
//!
//! The legacy loop sends every group every block and lets the builder's compute decide; a group
//! whose cycles carry no profit reverts `NoProfit` in the builder's simulation, and a reverting
//! request can never be included. The gate evaluates the same `solveMany` the builder would run,
//! locally, at each new head, with the same floor the request would carry (`weiPerGas` of the
//! target block, `min_profit_wei`, the builder share). Only groups whose probe returns a plan are
//! sent, ranked by probed profit, at most the group budget of them.
//!
//! Gate survivors are keyed to fixed replacement slots, not to their names
//! (`request::build_group_request_keyed`): `replacementUuid = uuid5(signer, "gate-slot-<i>")`.
//! The builder admits at most `pending_cap` replacement streams per signer and drops anything
//! above it without an error. Name-keyed uuids under a rotating selection would proliferate
//! streams past the cap; slot-keyed uuids never exceed it, whatever the selection does.
//!
//! A probe that errors (node down, transport) counts the group as unprofitable: the gate fails
//! closed. The error count is logged per head so a dead node reads differently than a profitless
//! market.
use crate::abi::ICycleSolver;
use crate::config::BotConfig;
use crate::groups::Group;
use crate::request::solve_many_calldata;
use crate::sender::rpc;
use crate::status::solver_call;
use alloy::primitives::U256;
use alloy::sol_types::SolCall;
use futures::StreamExt;

/// One group's probe outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// `solveMany` returned a plan: the group clears the floor at the probe state. The wei value
    /// is `amountOut - amountIn` of the plan, for ranking only — the execution reprices itself.
    Profitable(U256),
    /// The compute reverted: sound group, no profit at the probe state.
    Reverted,
    /// The call itself failed (transport, undecodable answer): counted apart, so a dead node
    /// does not read as a profitless market.
    Errored,
}

/// What one head's probe pass produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeOut {
    /// Survivors with their probed profit, best first.
    pub survivors: Vec<(Group, U256)>,
    /// Groups whose compute reverted.
    pub reverted: usize,
    /// Groups whose probe call failed.
    pub errored: usize,
}

/// `eth_call solveMany(group cycles, minProfitWei, weiPerGas, share, recipient, tag)` at
/// `latest`, exactly the request's own compute with the request's own floor. `recipient` and
/// `tag` do not change profitability; the probe sends zeroes for both.
pub async fn probe_group(
    client: &reqwest::Client,
    cfg: &BotConfig,
    g: &Group,
    wei_per_gas: U256,
) -> Verdict {
    let data = solve_many_calldata(
        &g.cycles,
        cfg.min_profit_wei,
        wei_per_gas,
        cfg.builder_share_bps,
        alloy::primitives::Address::ZERO,
        alloy::primitives::B256::ZERO,
    );
    match rpc(client, &cfg.rpc_http, "eth_call", solver_call(cfg, &data)).await {
        Ok(v) => match v
            .as_str()
            .and_then(|s| s.parse::<alloy::primitives::Bytes>().ok())
            .and_then(|b| ICycleSolver::solveManyCall::abi_decode_returns(&b).ok())
        {
            Some(p) => Verdict::Profitable(p.amountOut.saturating_sub(p.amountIn)),
            None => Verdict::Errored,
        },
        Err(e) => {
            let is_revert = e
                .downcast_ref::<crate::sender::RpcError>()
                .and_then(|r| r.data.as_deref())
                .is_some_and(|d| d.starts_with("0x"));
            if is_revert {
                Verdict::Reverted
            } else {
                Verdict::Errored
            }
        }
    }
}

/// Probe every group once, `gate_concurrency` at a time. Copy expansion happens after selection,
/// not before: copies of one group are identical compute, so probing copies would buy nothing.
pub async fn probe_groups(
    client: &reqwest::Client,
    cfg: &BotConfig,
    groups: &[Group],
    wei_per_gas: U256,
) -> ProbeOut {
    let probes: Vec<_> = groups
        .iter()
        .map(|g| {
            let probe = probe_group(client, cfg, g, wei_per_gas);
            let owned = g.clone();
            async move { (owned, probe.await) }
        })
        .collect();
    let mut out = ProbeOut::default();
    let mut stream = futures::stream::iter(probes).buffer_unordered(cfg.gate_concurrency);
    while let Some((g, v)) = stream.next().await {
        match v {
            Verdict::Profitable(p) => out.survivors.push((g, p)),
            Verdict::Reverted => out.reverted += 1,
            Verdict::Errored => out.errored += 1,
        }
    }
    out.survivors.sort_by_key(|s| std::cmp::Reverse(s.1));
    out
}

/// The replacement-uuid key of gate slot `i`. Fixed per slot across heads and restarts, so the
/// signer never presents more than `pending_budget` streams no matter how the selection rotates.
/// The label cannot collide with a group name: cycle names are token and pool legs, never this.
pub fn slot_key(i: usize) -> String {
    format!("gate-slot-{i}")
}

/// Survivors truncated to the group budget, copies expanded, each copy paired with its slot key.
/// The slot count never exceeds `pending_budget`, matching what the ungated loop sends.
pub fn slotted(
    survivors: Vec<(Group, U256)>,
    group_budget: usize,
    request_copies: usize,
) -> Vec<(Group, String)> {
    let mut out = vec![];
    for (g, _) in survivors.into_iter().take(group_budget) {
        for k in 0..request_copies {
            let slot = out.len();
            out.push((g.copy(k), slot_key(slot)));
        }
    }
    out
}
