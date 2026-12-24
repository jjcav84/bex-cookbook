//! Tests of the sim gate (`gate.rs`, `run` with `sim_gate = true`): the probe decides what is
//! sent, survivors key to fixed replacement slots, and a profitless head sends nothing.
use alloy::signers::local::PrivateKeySigner;
use alloy::sol_types::SolCall;
use bex_backrun::abi::{ICycleSolver, Plan};
use bex_backrun::config::BotConfig;
use bex_backrun::cycles::{Cycle, Leg};
use bex_backrun::head::Head;
use bex_backrun::request::replacement_uuid;
use bex_backrun::run::run;
use bex_backrun::store::MemStore;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use wiremock::{matchers::method, Mock, MockServer, Request, Respond, ResponseTemplate};

/// A config pointed at the builder endpoints and the node rpc given, with the gate on.
fn gated_cfg(endpoints: &[String], rpc: &str, pending_cap: usize, extra: &str) -> BotConfig {
    let eps = endpoints
        .iter()
        .map(|e| format!("\"{e}\""))
        .collect::<Vec<_>>()
        .join(",");
    toml::from_str(&format!(
        "endpoints = [{eps}]\nrpc_http = \"{rpc}\"\n\
         solver = \"0x1111111111111111111111111111111111111111\"\n\
         executor = \"0x2222222222222222222222222222222222222222\"\n\
         weth = \"0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2\"\n\
         pending_cap = {pending_cap}\nsend_delay_ms = 0\nsim_gate = true\n{extra}\n"
    ))
    .unwrap()
}

/// Cycles distinct in their calldata: cycle i carries marker byte i + 1 in its first leg.
fn cycles(n: usize) -> Vec<Cycle> {
    (0..n)
        .map(|i| {
            let mark = (i + 1) as u8;
            let leg = |a: u8, b: u8| Leg {
                version: 3,
                token_in: alloy::primitives::Address::repeat_byte(a),
                token_out: alloy::primitives::Address::repeat_byte(b),
                fee: 500,
                tick_spacing: 10,
            };
            Cycle {
                name: format!("c{i}"),
                legs: vec![leg(mark, 0xaa), leg(0xaa, mark)],
            }
        })
        .collect()
}

fn head(n: u64) -> Head {
    Head {
        number: n,
        base_fee: 1_000_000_000,
        gas_used: 15_000_000,
        gas_limit: 30_000_000,
        timestamp: 0,
    }
}

fn heads(hs: Vec<(u64, u64)>) -> impl futures::Stream<Item = Head> {
    async_stream::stream! {
        for (n, wait_ms) in hs {
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            yield head(n);
        }
    }
}

fn signer() -> PrivateKeySigner {
    PrivateKeySigner::random()
}

fn ok_bundle() -> Value {
    json!({"jsonrpc":"2.0","id":1,"result":{"bundleHash": format!("0x{}", "ab".repeat(32))}})
}

/// A builder endpoint that accepts everything.
async fn builder() -> MockServer {
    let s = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ok_bundle()))
        .mount(&s)
        .await;
    s
}

async fn bodies(s: &MockServer) -> Vec<Value> {
    s.received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

/// The marker byte of the first cycle in a `solveMany` calldata: `tokenIn` of the first leg,
/// which the test cycles set to the cycle index + 1.
fn first_mark(data: &[u8]) -> Option<u8> {
    let call = ICycleSolver::solveManyCall::abi_decode(data).ok()?;
    let leg = call.cycles.first()?.first()?;
    Some(leg.tokenIn.as_slice()[19])
}

fn plan() -> Plan {
    Plan {
        amountIn: alloy::primitives::U256::from(1_000_000u64),
        amountOut: alloy::primitives::U256::from(2_000_000u64),
        minProfit: alloy::primitives::U256::ZERO,
        builderShareBps: 5_000,
        recipient: alloy::primitives::Address::ZERO,
        tag: alloy::primitives::B256::ZERO,
        legs: vec![],
    }
}

fn profit_body(id: Value) -> Value {
    let ret = alloy::hex::encode_prefixed(ICycleSolver::solveManyCall::abi_encode_returns(&plan()));
    json!({"jsonrpc":"2.0","id":id,"result":ret})
}

fn revert_body(id: Value) -> Value {
    json!({
        "jsonrpc":"2.0","id":id,
        "error":{"code":3,"message":"execution reverted","data":"0xe39aafee"}
    })
}

/// A node oracle with a fixed profitable set: `eth_call` answers a plan for groups whose first
/// cycle carries a byte in `profitable`, a `NoProfit` revert for everything else.
struct Oracle {
    profitable: Vec<u8>,
    calls: Arc<AtomicUsize>,
}

impl Respond for Oracle {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let id = v["id"].clone();
        if v["method"] != "eth_call" {
            return ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc":"2.0","id":id,"result":"0x1"}));
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        let data = v["params"][0]["data"].as_str().unwrap_or("0x");
        let bytes = alloy::hex::decode(data.trim_start_matches("0x")).unwrap_or_default();
        let hit = first_mark(&bytes).is_some_and(|m| self.profitable.contains(&m));
        let body = if hit {
            profit_body(id)
        } else {
            revert_body(id)
        };
        ResponseTemplate::new(200).set_body_json(body)
    }
}

/// A rotating oracle: probe round 0 (the first `groups` calls) profits `first`, every later
/// round profits `second`. This is the selection rotation the slot keying exists for.
struct RotatingOracle {
    groups: usize,
    first: Vec<u8>,
    second: Vec<u8>,
    calls: Arc<AtomicUsize>,
}

impl Respond for RotatingOracle {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let id = v["id"].clone();
        if v["method"] != "eth_call" {
            return ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc":"2.0","id":id,"result":"0x1"}));
        }
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let data = v["params"][0]["data"].as_str().unwrap_or("0x");
        let bytes = alloy::hex::decode(data.trim_start_matches("0x")).unwrap_or_default();
        let round = n / self.groups.max(1);
        let wanted = if round == 0 {
            &self.first
        } else {
            &self.second
        };
        let hit = first_mark(&bytes).is_some_and(|m| wanted.contains(&m));
        let body = if hit {
            profit_body(id)
        } else {
            revert_body(id)
        };
        ResponseTemplate::new(200).set_body_json(body)
    }
}

async fn node_with(r: impl Respond + 'static) -> MockServer {
    let s = MockServer::start().await;
    Mock::given(method("POST")).respond_with(r).mount(&s).await;
    s
}

/// A profitless head sends nothing: no builder request, no record.
#[tokio::test]
async fn test_gate_silence_when_nothing_is_profitable() {
    let b = builder().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let n = node_with(Oracle {
        profitable: vec![],
        calls: calls.clone(),
    })
    .await;
    let cfg = gated_cfg(&[b.uri()], &n.uri(), 256, "");
    let store = Arc::new(MemStore::default());
    run(
        &cfg,
        &cycles(3),
        signer(),
        heads(vec![(10, 0)]),
        store.clone(),
    )
    .await
    .unwrap();
    assert_eq!(bodies(&b).await.len(), 0);
    assert_eq!(store.records().len(), 0);
    assert!(calls.load(Ordering::SeqCst) >= 1, "the gate did probe");
}

/// Only the profitable groups go out, one request each, for the right target.
#[tokio::test]
async fn test_gate_sends_only_profitable_groups() {
    let b = builder().await;
    let calls = Arc::new(AtomicUsize::new(0));
    // cycles are marked 1..=3; only cycle c0 (mark 1) and c2 (mark 3) profit.
    let n = node_with(Oracle {
        profitable: vec![1, 3],
        calls,
    })
    .await;
    let cfg = gated_cfg(&[b.uri()], &n.uri(), 256, "");
    let store = Arc::new(MemStore::default());
    run(
        &cfg,
        &cycles(3),
        signer(),
        heads(vec![(10, 0)]),
        store.clone(),
    )
    .await
    .unwrap();
    let bs = bodies(&b).await;
    assert_eq!(bs.len(), 2);
    assert!(bs.iter().all(|v| v["params"][0]["targetBlock"] == 11));
    let recs = store.records();
    assert_eq!(recs.len(), 2);
    let mut names: Vec<_> = recs.iter().map(|r| r.cycle.clone()).collect();
    names.sort();
    assert_eq!(names, ["c0", "c2"]);
}

/// The pending cap bounds distinct replacement streams even when more groups profit.
#[tokio::test]
async fn test_gate_never_exceeds_the_pending_cap() {
    let b = builder().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let n = node_with(Oracle {
        profitable: vec![1, 2, 3, 4],
        calls,
    })
    .await;
    let cfg = gated_cfg(&[b.uri()], &n.uri(), 2, "");
    let store = Arc::new(MemStore::default());
    run(
        &cfg,
        &cycles(4),
        signer(),
        heads(vec![(10, 0)]),
        store.clone(),
    )
    .await
    .unwrap();
    let bs = bodies(&b).await;
    assert_eq!(bs.len(), 2, "cap 2 with 4 profitable: exactly 2 go out");
    let mut uuids: Vec<_> = bs
        .iter()
        .map(|v| {
            v["params"][0]["replacementUuid"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    uuids.sort();
    uuids.dedup();
    assert_eq!(uuids.len(), 2);
}

/// The regression test for the replacement-stream proliferation the slot keying fixes: two
/// heads, disjoint profitable sets. The slot-0 uuid is one stream across both blocks while the
/// group inside it rotates; name-keyed uuids would have opened one stream per group, and a
/// rotating selection would proliferate streams past the builder's cap until sends dropped
/// silently.
#[tokio::test]
async fn test_slot_uuid_is_stable_while_the_group_rotates() {
    let b = builder().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let n = node_with(RotatingOracle {
        groups: 2,
        first: vec![1],
        second: vec![2],
        calls,
    })
    .await;
    let cfg = gated_cfg(&[b.uri()], &n.uri(), 256, "");
    let store = Arc::new(MemStore::default());
    let key = signer();
    run(
        &cfg,
        &cycles(2),
        key.clone(),
        heads(vec![(10, 0), (11, 600)]),
        store.clone(),
    )
    .await
    .unwrap();
    let bs = bodies(&b).await;
    assert_eq!(bs.len(), 2, "one profitable group on each of two heads");
    let uuids: Vec<&str> = bs
        .iter()
        .map(|v| v["params"][0]["replacementUuid"].as_str().unwrap())
        .collect();
    assert_eq!(uuids[0], uuids[1], "same slot stream on both heads");
    let slot0 = replacement_uuid(key.address(), "gate-slot-0");
    assert_eq!(
        uuids[0],
        slot0.to_string(),
        "the stream is keyed to the slot"
    );
    for name in ["c0", "c1"] {
        let named = replacement_uuid(key.address(), name);
        assert_ne!(uuids[0], named.to_string(), "not keyed to a group name");
    }
    let datas: Vec<&str> = bs
        .iter()
        .map(|v| {
            v["params"][0]["bex"]["compute"]["calldata"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert_ne!(datas[0], datas[1], "the group inside the slot did rotate");
    let seqs: Vec<u64> = bs
        .iter()
        .map(|v| v["params"][0]["replacementSeqNumber"].as_u64().unwrap())
        .collect();
    assert_eq!(
        seqs,
        [11, 12],
        "seq is the target block, monotonic per stream"
    );
}

/// A dead node fails closed: probe errors count as unprofitable, nothing is sent, no panic.
#[tokio::test]
async fn test_gate_fails_closed_when_the_node_is_dead() {
    let b = builder().await;
    // nothing listens on localhost:2
    let cfg = gated_cfg(&[b.uri()], "http://localhost:2", 256, "");
    let store = Arc::new(MemStore::default());
    run(
        &cfg,
        &cycles(2),
        signer(),
        heads(vec![(10, 0)]),
        store.clone(),
    )
    .await
    .unwrap();
    assert_eq!(bodies(&b).await.len(), 0);
    assert_eq!(store.records().len(), 0);
}

/// Unit-level: slotted truncates to the group budget and expands copies into distinct slots.
#[test]
fn test_slotted_budget_and_copies() {
    use bex_backrun::gate::{slot_key, slotted};
    use bex_backrun::groups::Group;
    let mk = |name: &str| Group {
        name: name.into(),
        cycles: cycles(1),
    };
    let survivors = vec![
        (mk("a"), alloy::primitives::U256::from(3u64)),
        (mk("b"), alloy::primitives::U256::from(2u64)),
        (mk("c"), alloy::primitives::U256::from(1u64)),
    ];
    let one = slotted(survivors.clone(), 3, 1);
    assert_eq!(one.len(), 3);
    assert_eq!(one[0].1, slot_key(0));
    assert_eq!(one[2].1, slot_key(2));
    // copies: each group occupies one slot per copy, budget counted in groups
    let two = slotted(survivors.clone(), 2, 2);
    assert_eq!(two.len(), 4);
    assert_eq!(two[0].0.name, "a");
    assert_eq!(two[1].0.name, "a#1");
    assert_eq!(two[2].0.name, "b");
    assert_eq!(two[3].0.name, "b#1");
    let keys: Vec<&str> = two.iter().map(|(_, k)| k.as_str()).collect();
    assert_eq!(
        keys,
        ["gate-slot-0", "gate-slot-1", "gate-slot-2", "gate-slot-3"]
    );
    // truncation: budget 1 keeps only the best group
    let top = slotted(survivors, 1, 1);
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].0.name, "a");
}
