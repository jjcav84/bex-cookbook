//! `bex-curate`: build a production watch set for the liquidation lane from chain truth.
//!
//! Scans Aave V3 `Borrow` events for the debt asset, evaluates every candidate position live —
//! variable debt, collateral balance, account health — and writes a `watchset.toml` with the
//! largest real positions, most-liquidatable-first ordering preserved (largest debt first).
//!
//! The scan window and floors are operator judgment; everything downstream of enumeration is
//! chain-verified. The solver re-verifies every position inside the builder each block, so a
//! stale entry costs one compute slot and nothing else.

use anyhow::{Context, Result};
use clap::Parser;
use serde_json::{json, Value};
use std::collections::HashMap;

// Ethereum mainnet constants, chain-verified 2026-12-27 via pool.getReserveData:
const AAVE_POOL: &str = "0x87870bca3f3fd6335c3f4ce8392d69350b4fa4e2";
const AAVE_ORACLE: &str = "0x54586bE62E3c3580375aE3723C145253060Ca0C2";
const USDC: &str = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
const WETH: &str = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
const VARIABLE_DEBT_USDC: &str = "0x72e95b8931767c79ba4eee721354d6e99a61d004";
const A_WETH: &str = "0x4d5f47fa6a74757f35c14fd3a6ef8e3c9bc514e8";

// event Borrow(address indexed reserve, address user, address indexed onBehalfOf, uint256 amount,
//   uint8 interestRateMode, uint256 borrowRate, uint16 indexed referralCode)  — uint8 verified empirically
const BORROW_TOPIC: &str = "0xb3d084820fb1a9decffb176436bd02558d15fac9b0ddfed8c465bc7359d7dce0";
// event Supply(address indexed reserve, address user, address indexed onBehalfOf, uint256 amount, uint16 indexed referralCode)
const SUPPLY_TOPIC: &str = "0x2b627736bca15cd5381dcf80b0bf11fd197d01a037c52b927a881a10fb73ba61";
const SEL_GET_USER_ACCOUNT_DATA: &str = "0xbf92857c";
const SEL_GET_ASSET_PRICE: &str = "0xb3596f07";
const SEL_BALANCE_OF: &str = "0x70a08231";

#[derive(Parser, Debug)]
#[command(about = "curate the liquidation lane watch set from chain truth")]
struct Args {
    /// Ethereum mainnet JSON-RPC URL
    #[arg(long, env = "BEX_RPC_HTTP", default_value = "http://localhost:4000/rpc/ethereum")]
    rpc: String,
    /// output watchset path
    #[arg(long, default_value = "watchset/watchset.toml")]
    out: String,
    /// blocks to look back for Borrow events (7200/day)
    #[arg(long, default_value_t = 650_000)]
    lookback_blocks: u64,
    /// prefilter: ignore borrowers whose largest single borrow is below this, USD
    #[arg(long, default_value_t = 10_000)]
    min_borrow_usd: u64,
    /// keep positions with current debt above this, USD
    #[arg(long, default_value_t = 10_000)]
    min_debt_usd: u64,
    /// keep positions with health factor below this (1e18 = 1.0)
    #[arg(long, default_value_t = 2.5)]
    max_health_factor: f64,
    /// positions to write, largest debt first (the pending cap budgets the shards)
    #[arg(long, default_value_t = 14)]
    max_users: usize,
    /// reuse the cached candidate list next to the output file instead of rescanning
    #[arg(long, default_value_t = false)]
    use_cache: bool,
    /// incremental scan: scan only blocks since the cache was written, union into it.
    /// positions never leave the candidate set by aging — evaluation reads live state —
    /// so the delta scan is exactly the new blood. reorg overlap: 100 blocks, deduped.
    #[arg(long, default_value_t = false)]
    incremental: bool,
    /// ranking: "ev" (proximity x executable size) or "size" (largest debt first)
    #[arg(long, default_value = "ev")]
    rank: String,
    /// ev ranking: debt above this counts as this. executability is capped by flash
    /// capacity and conversion impact — nothing above ~$425k half-close has ever been
    /// demonstrated through this recipe, so $5M is already generous jackpot accounting.
    #[arg(long, default_value_t = 5_000_000)]
    ev_debt_cap_usd: u64,
    /// the liquidity cap written into the watchset, usd. measured with QuoterV2 on the
    /// canonical pool 2026-12-27: negligible impact to ~$500k, tick-crossing gas breaks
    /// the 2M execute cap beyond ~$1M, unquotable beyond $4M. bites at this size leave
    /// the position underwater, so whales fragment across consecutive blocks for free.
    #[arg(long, default_value_t = 500_000)]
    max_cover_usd: u64,
}

/// cache format is {"scanned_to": N, "candidates": [...]}; the legacy bare array
/// (pre-incremental) parses too, with scanned_to absent.
fn cache_candidates(v: &Value) -> Option<Vec<String>> {
    if let Some(arr) = v.as_array() {
        return serde_json::from_value(Value::Array(arr.clone())).ok();
    }
    v["candidates"].as_array().and_then(|a| serde_json::from_value(Value::Array(a.clone())).ok())
}

/// legacy caches have no scanned_to: estimate the scan-end block from file mtime.
/// margin of 3000 blocks (~10h) overlaps generously; the union dedupes.
fn estimate_scan_end(path: &str, head: u64) -> Option<u64> {
    let md = std::fs::metadata(path).ok()?;
    let mtime = md.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let age_blocks = (now.saturating_sub(mtime)) / 12;
    Some(head.saturating_sub(age_blocks).saturating_sub(3000))
}

fn pad32_addr(addr: &str) -> String {
    format!("{:0>64}", addr.trim_start_matches("0x"))
}

fn encode_call(sel: &str, addr: &str) -> String {
    format!("{}{}", sel, pad32_addr(addr))
}

async fn rpc(client: &reqwest::Client, url: &str, method: &str, params: Value) -> Result<Value> {
    let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    let mut resp: Value = client.post(url).json(&body).send().await?.json().await?;
    if let Some(err) = resp.get("error") {
        anyhow::bail!("{}: {}", method, err);
    }
    Ok(resp["result"].take())
}

async fn rpc_batch(client: &reqwest::Client, url: &str, calls: Vec<(String, Value)>) -> Result<Vec<Value>> {
    if calls.is_empty() {
        return Ok(vec![]);
    }
    let body: Value = Value::Array(
        calls
            .iter()
            .enumerate()
            .map(|(i, (m, p))| json!({"jsonrpc":"2.0","id":i,"method":m,"params":p}))
            .collect(),
    );
    let resp: Value = client.post(url).json(&body).send().await?.json().await?;
    let arr = resp
        .as_array()
        .with_context(|| format!("batch reply not an array: {}", &resp.to_string()[..resp.to_string().len().min(200)]))?;
    let expected = calls.len();
    let mut out = vec![Value::Null; expected];
    let mut present = 0usize;
    for item in arr {
        let id = item["id"].as_u64().unwrap_or(0) as usize;
        if id < out.len() {
            if item.get("error").is_some() {
                anyhow::bail!("batch item {} errored: {}", id, &item["error"].to_string()[..item["error"].to_string().len().min(120)]);
            }
            if item.get("result").is_some() {
                out[id] = item["result"].clone();
                present += 1;
            }
        }
    }
    // a batch that drops individual items silently corrupts curation: the un-evaluated
    // positions vanish without a trace. treat any incompleteness as batch failure so the
    // retry sweep sees it.
    if arr.len() != expected || present != expected {
        anyhow::bail!("batch incomplete: {} items, {} results of {} expected", arr.len(), present, expected);
    }
    Ok(out)
}

fn hexu(v: &Value) -> u128 {
    v.as_str().and_then(|s| u128::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0)
}

/// eth_getLogs with adaptive chunk halving: upstreams cap ranges unevenly, and dense windows
/// get misreported as range-too-large. Halve on any error, give up only below 200 blocks.
async fn scan_logs(
    client: &reqwest::Client,
    url: &str,
    filter_base: Value,
    from: u64,
    to: u64,
) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut b = from;
    let mut width: u64 = 10_000;
    let mut retries: u64 = 0;
    let mut holes: u64 = 0;
    let mut successes: u64 = 0;
    let mut chunks: u64 = 0;
    while b < to {
        let end = std::cmp::min(b + width, to);
        let mut f = filter_base.clone();
        f["fromBlock"] = json!(format!("0x{:x}", b));
        f["toBlock"] = json!(format!("0x{:x}", end));
        let body = json!({"jsonrpc":"2.0","id":1,"method":"eth_getLogs","params":[f]});
        let resp: Value = client.post(url).json(&body).send().await?.json().await?;
        if resp.get("error").is_some() {
            successes = 0;
            retries += 1;
            if retries <= 3 {
                tokio::time::sleep(std::time::Duration::from_millis(700 * retries as u64)).await;
                continue;
            }
            if width > 200 {
                width = std::cmp::max(200, width / 4);
                retries = 0;
                continue;
            }
            eprintln!("warn: giving up on chunk {}-{}", b, end);
            retries = 0;
            holes += 1;
            b = end;
            width = 10_000;
            continue;
        }
        retries = 0;
        successes += 1;
        if successes >= 3 && width < 10_000 {
            width = std::cmp::min(10_000, width * 2);
            successes = 0;
        }
        if let Some(logs) = resp["result"].as_array() {
            out.extend(logs.iter().cloned());
        }
        chunks += 1;
        if chunks % 25 == 0 {
            eprintln!("  scan progress: block {} of {} ({} events, width {})", b, to, out.len(), width);
        }
        b = end;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    if holes > 0 {
        eprintln!("warn: scan completed with {} hole chunks", holes);
    }
    Ok(out)
}

fn word(v: &str, i: usize) -> u128 {
    let hex = v.trim_start_matches("0x");
    let start = i * 64;
    if hex.len() < start + 64 {
        return 0;
    }
    u128::from_str_radix(&hex[start..start + 64], 16).unwrap_or(0)
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build()?;
    let url = args.rpc.clone();

    let head = hexu(&rpc(&client, &url, "eth_blockNumber", json!([])).await?) as u64;
    let start = head.saturating_sub(args.lookback_blocks);
    eprintln!("scanning Borrow(USDC) events: blocks {}..{} ({} days)", start, head, args.lookback_blocks / 7200);

    // 1. scan borrow events. the indexed reserve topic is the 32-byte padded asset.
    let usdc_topic = format!("0x{}", pad32_addr(USDC));
    let filter = json!({
        "address": AAVE_POOL,
        "topics": [BORROW_TOPIC, usdc_topic],
    });
    let cache_path = format!("{}.candidates.json", args.out);
    let candidates: Vec<String> = if args.use_cache && !args.incremental {
        let s = std::fs::read_to_string(&cache_path).with_context(|| format!("read {}", cache_path))?;
        let v: Value = serde_json::from_str(&s).context("parse candidates cache")?;
        let c = cache_candidates(&v).context("cache format")?;
        eprintln!("loaded {} candidates from cache {}", c.len(), cache_path);
        c
    } else {
        // incremental: the candidate set is append-only by nature (evaluation reads live
        // state, so stale entries cost eval time and nothing else), which means a delta
        // scan plus union is exactly correct. legacy bare-array caches migrate with the
        // scan-end block estimated from file mtime, generous margin.
        let mut scanned_from = start;
        let mut prior: Vec<String> = Vec::new();
        if args.incremental {
            if let Ok(s) = std::fs::read_to_string(&cache_path) {
                if let Ok(v) = serde_json::from_str::<Value>(&s) {
                    if let Some(c) = cache_candidates(&v) {
                        let scanned_to = v["scanned_to"].as_u64().or_else(|| estimate_scan_end(&cache_path, head));
                        if let Some(st) = scanned_to {
                            scanned_from = st.saturating_sub(100).max(start);
                            prior = c;
                            eprintln!("incremental: {} cached candidates, scanning delta {}..{}", prior.len(), scanned_from, head);
                        }
                    }
                }
            }
            if prior.is_empty() {
                eprintln!("incremental requested but no usable cache - full scan");
            }
        }
        let logs = scan_logs(&client, &url, filter.clone(), scanned_from, head).await?;
        eprintln!("borrow events: {}", logs.len());

        // 2. dedupe position owners (onBehalfOf, topic2), track the largest single borrow
        let mut max_borrow: HashMap<String, u128> = HashMap::new();
        for l in &logs {
            let topics = l["topics"].as_array().cloned().unwrap_or_default();
            if topics.len() < 3 {
                continue;
            }
            let owner = format!("0x{}", &topics[2].as_str().unwrap_or("")[26..]);
            let data = l["data"].as_str().unwrap_or("0x");
            let amount = word(data, 1); // (user, amount, rateMode, borrowRate): amount is word 1
            let e = max_borrow.entry(owner).or_insert(0);
            if amount > *e {
                *e = amount;
            }
        }
        let min_borrow = (args.min_borrow_usd as u128) * 1_000_000; // USDC 6dp
        let c: Vec<String> = max_borrow
            .iter()
            .filter(|(_, &amt)| amt >= min_borrow)
            .map(|(o, _)| o.clone())
            .collect();
        eprintln!("distinct borrowers: {}, above ${} prefilter: {}", max_borrow.len(), args.min_borrow_usd, c.len());

        // 2b. discovery union: Supply(WETH) catches positions whose borrows predate the window —
        // dormant-but-collateralized positions are invisible to a borrow-only scan. supplies are
        // included whenever the single-event amount is whale-scale; evaluation gates by live debt.
        let weth_topic = format!("0x{}", pad32_addr(WETH));
        let sfilter = json!({
            "address": AAVE_POOL,
            "topics": [SUPPLY_TOPIC, weth_topic],
        });
        let slogs = scan_logs(&client, &url, sfilter, scanned_from, head).await?;
        let min_supply_wei: u128 = 2_000_000_000_000_000_000; // 2 WETH
        let mut supply_owners = std::collections::HashSet::new();
        for l in &slogs {
            let topics = l["topics"].as_array().cloned().unwrap_or_default();
            if topics.len() < 3 {
                continue;
            }
            let amount = word(l["data"].as_str().unwrap_or("0x"), 1);
            if amount >= min_supply_wei {
                supply_owners.insert(format!("0x{}", &topics[2].as_str().unwrap_or("")[26..]));
            }
        }
        let mut union: std::collections::HashSet<String> = prior.into_iter().collect();
        let pre_union = union.len();
        for o in c.iter().chain(supply_owners.iter()) {
            union.insert(o.clone());
        }
        eprintln!("supply events: {}, candidate union {} -> {}", slogs.len(), pre_union, union.len());
        let mut union: Vec<String> = union.into_iter().collect();
        union.sort();
        std::fs::write(&cache_path, serde_json::to_string(&json!({"scanned_to": head, "candidates": union}))?)
            .with_context(|| format!("write {}", cache_path))?;
        union
    };

    // 3. evaluate candidates live: account data, debt balance, collateral balance.
    // batches of 16 owners (48 calls, under the proxy cap of 50), 4 in flight at a time.
    use futures::stream::StreamExt;
    let chunks: Vec<Vec<String>> = candidates.chunks(16).map(|c| c.to_vec()).collect();
    let n_chunks = chunks.len();
    let eval_client = client.clone();
    let eval_url = url.clone();
    // correctness over speed: chunks that fail go into a retry sweep, sequential with
    // backoff, up to 4 sweeps. parallel batch failures were silently dropping ~10% of
    // candidates under upstream throttling — including top-of-book whales.
    async fn eval_chunk(client: &reqwest::Client, url: &str, chunk: &[String]) -> Result<Vec<(String, u128, u128, u128)>> {
        let mut calls = Vec::new();
        for owner in chunk {
            calls.push(("eth_call".to_string(), json!([{"to": AAVE_POOL, "data": encode_call(SEL_GET_USER_ACCOUNT_DATA, owner)}, "latest"])));
            calls.push(("eth_call".to_string(), json!([{"to": VARIABLE_DEBT_USDC, "data": encode_call(SEL_BALANCE_OF, owner)}, "latest"])));
            calls.push(("eth_call".to_string(), json!([{"to": A_WETH, "data": encode_call(SEL_BALANCE_OF, owner)}, "latest"])));
        }
        let res = rpc_batch(client, url, calls).await?;
        let mut out = Vec::new();
        for (i, owner) in chunk.iter().enumerate() {
            let acct = res.get(i * 3).cloned().unwrap_or(Value::Null);
            let debt = res.get(i * 3 + 1).cloned().unwrap_or(Value::Null);
            let coll = res.get(i * 3 + 2).cloned().unwrap_or(Value::Null);
            let acct_s = acct.as_str().unwrap_or("0x");
            if acct_s.len() < 2 + 64 * 6 {
                continue;
            }
            let hf = word(acct_s, 5);
            let debt_units = debt.as_str().map(word0).unwrap_or(0);
            let coll_units = coll.as_str().map(word0).unwrap_or(0);
            out.push((owner.clone(), debt_units, coll_units, hf));
        }
        Ok(out)
    }

    let mut pending: Vec<(usize, Vec<String>)> = chunks.into_iter().enumerate().collect();
    let mut rows: Vec<(String, u128, u128, u128)> = Vec::new();
    for sweep in 0..4u32 {
        if pending.is_empty() {
            break;
        }
        let concurrency = if sweep == 0 { 3 } else { 1 };
        let todo = std::mem::take(&mut pending);
        let results: Vec<(usize, Result<Vec<(String, u128, u128, u128)>, (Vec<String>, anyhow::Error)>)> =
            futures::stream::iter(todo.into_iter())
                .map(|(ci, chunk)| {
                    let client = eval_client.clone();
                    let url = eval_url.clone();
                    async move {
                        if sweep > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(900 * sweep as u64)).await;
                        }
                        match eval_chunk(&client, &url, &chunk).await {
                            Ok(out) => (ci, Ok(out)),
                            Err(e) => (ci, Err((chunk, e))),
                        }
                    }
                })
                .buffer_unordered(concurrency)
                .collect()
                .await;
        let mut failed = 0usize;
        for (ci, r) in results {
            match r {
                Ok(out) => rows.extend(out),
                Err((chunk, e)) => {
                    failed += 1;
                    if sweep == 3 {
                        eprintln!("warn: eval batch {} dropped after 4 sweeps: {}", ci, e);
                    }
                    pending.push((ci, chunk));
                }
            }
        }
        eprintln!("  eval sweep {}: {} batches failed, {} positions so far", sweep, failed, rows.len());
        if sweep == 3 && !pending.is_empty() {
            // last sweep keeps the remainder visible in the count below
        }
        if failed > 0 && sweep < 3 {
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        }
    }
    if !pending.is_empty() {
        eprintln!("warn: {} batches never evaluated - output is a lower bound", pending.len());
    }
    rows.sort();
    rows.dedup();
    eprintln!("evaluated {} positions", rows.len());

    // persist every evaluated row beside the cache: size/HF distribution analysis,
    // EV-weighted reranking experiments, and drift measurement should never need re-evaluation
    let rows_path = format!("{}.rows.jsonl", args.out);
    let mut rows_dump = String::new();
    for (owner, debt, coll, hf) in &rows {
        rows_dump.push_str(&format!(
            "{}
",
            json!({"owner": owner, "debt_units": debt.to_string(), "coll_units": coll.to_string(), "hf": hf.to_string()})
        ));
    }
    std::fs::write(&rows_path, rows_dump).with_context(|| format!("write {}", rows_path))?;

    // 3b. prune dead candidates out of the cache: zero debt and zero collateral is no
    // position at all, and re-entry is guaranteed by the event scan if they ever act again.
    // rows cover only successful evaluations — candidates absent from rows stay.
    if !args.use_cache {
        if let Ok(s) = std::fs::read_to_string(&cache_path) {
            if let Ok(v) = serde_json::from_str::<Value>(&s) {
                if let Some(cached) = cache_candidates(&v) {
                    let empty: std::collections::HashSet<&String> = rows
                        .iter()
                        .filter(|(_, d, c, _)| *d == 0 && *c == 0)
                        .map(|(o, _, _, _)| o)
                        .collect();
                    let kept: Vec<String> = cached.into_iter().filter(|o| !empty.contains(o)).collect();
                    let pruned = rows.iter().filter(|(_, d, c, _)| *d == 0 && *c == 0).count();
                    let scanned_to = v["scanned_to"].as_u64().unwrap_or(head);
                    if let Ok(js) = serde_json::to_string(&json!({"scanned_to": scanned_to, "candidates": kept})) {
                        if std::fs::write(&cache_path, js).is_ok() {
                            eprintln!("cache pruned: {} empty positions removed", pruned);
                        }
                    }
                }
            }
        }
    }

    // 4. prices for the collateral-coverage check. a failure here must abort: writing a set
    // priced at zero silently filters out every position, which is how empty watchsets happen.
    let mut weth_price = 0u128;
    for attempt in 1..=4 {
        match rpc(&client, &url, "eth_call", json!([{"to": AAVE_ORACLE, "data": encode_call(SEL_GET_ASSET_PRICE, WETH)}, "latest"])).await {
            Ok(v) => {
                weth_price = v.as_str().map(word0).unwrap_or(0);
                if weth_price > 0 {
                    break;
                }
            }
            Err(e) => eprintln!("warn: price fetch attempt {}: {}", attempt, e),
        }
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    }
    if weth_price == 0 {
        anyhow::bail!("weth oracle price fetch failed after retries - refusing to write a set priced blind");
    }
    eprintln!("weth oracle price (8dp): {}", weth_price);

    // 5. filter and rank
    let min_debt = (args.min_debt_usd as u128) * 1_000_000;
    let max_hf_scaled = (args.max_health_factor * 1e18) as u128;
    let mut ranked: Vec<(String, u128, u128, u128, u128)> = rows
        .into_iter()
        .filter(|(_, debt, coll, hf)| {
            if *debt < min_debt || *hf >= max_hf_scaled || *hf == 0 {
                return false;
            }
            // collateral coverage, crash-aware: seizure happens at the crashed price, not the
            // current one. half-close repay debt/2, seize x1.05 at crash price: the position needs
            // aWETH >= (debt/2)*1.05/crash_price in eth terms. expressed in uncrashed usd:
            //   coll_usd * 100 >= debt_usd * 52.5 * (uncrashed/crash)
            // the design crash is 40% off (the replay shim default), ratio ~1.67 floor at any
            // print; using the live price keeps the filter honest as the market moves.
            let coll_usd8 = coll.saturating_mul(weth_price) / 1_000_000_000_000_000_000u128; // 8dp usd
            let debt_usd8 = debt.saturating_mul(100); // 6dp->8dp ~usd
            // half-close seizure at a 40%-off crash: coll >= debt * 0.5 * 1.05 / 0.6 = debt * 0.875.
            // positions failing this cannot execute even a half close in the design cascade;
            // positions passing it may still revert on deep full-close - free, and rarer.
            coll_usd8 * 1000 >= debt_usd8 * 875
        })
        .map(|(o, d, c, h)| {
            let coll_usd8 = c.saturating_mul(weth_price) / 1_000_000_000_000_000_000u128;
            (o, d, c, h, coll_usd8)
        })
        .collect();
    // ranking. size: largest debt first — the original frame, which confuses the size of
    // the check with the probability of cashing it. ev: min(debt, cap) * (1 - 1/hf)^-2 —
    // executability-capped size weighted by crash-frequency proximity. positions at or
    // below hf 1.0 are liquidatable right now: infinite score, they sort first.
    if args.rank == "size" {
        ranked.sort_by_key(|(_, d, _, _, _)| std::cmp::Reverse(*d));
    } else {
        let cap = (args.ev_debt_cap_usd as u128) * 1_000_000;
        let score = |debt: u128, hf: u128| -> f64 {
            let d_units = debt.min(cap) as f64;
            let h = hf as f64 / 1e18;
            let prox = 1.0 - 1.0 / h;
            if prox <= 0.0 {
                return f64::INFINITY;
            }
            d_units / (prox * prox)
        };
        ranked.sort_by(|a, b| {
            score(b.1, b.3).partial_cmp(&score(a.1, a.3)).unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    let passing = ranked.len();
    ranked.truncate(args.max_users);
    eprintln!("positions passing filters: {}, written: {} (rank {})", passing, ranked.len().min(args.max_users), args.rank);

    // 6. write the watch set
    let mut out = String::new();
    out.push_str(&format!("# curated by bex-curate — chain-verified positions, rank {}.\n", args.rank));
    out.push_str(&format!("# scan: blocks {}..{} ({}d lookback) at head {}\n", start, head, args.lookback_blocks / 7200, head));
    out.push_str("# columns in comments: debt USDC, aWETH balance ETH, health factor\n\n");
    out.push_str("pool = \"0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640\"\n");
    out.push_str("debt_asset = \"0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48\"   # USDC\n");
    out.push_str("zero_for_one = false   # token0 = USDC: the debt asset is the output leg, token1 -> token0\n");
    out.push_str("debt_decimals = 6\n");
    out.push_str("bonus_bps = 500          # WETH liquidation bonus on Aave V3 mainnet\n");
    out.push_str("conversion_bps = 150     # slippage allowance over oracle-value conversion incl. the pool fee\n");
    out.push_str("execute_gas = \"1800000\"  # modelled batch cost at the configured batch size\n");
    out.push_str(&format!(
        "max_cover = \"{}\"  # liquidity cap, debt units (${} x 1e6): measured QuoterV2 impact curve, see solver source\n\n",
        (args.max_cover_usd as u128) * 1_000_000,
        args.max_cover_usd
    ));
    out.push_str("users = [\n");
    for (owner, debt, coll, hf, _) in &ranked {
        let checksum = checksum_addr(owner);
        out.push_str(&format!(
            "  \"{}\", # debt ${:.0} aWETH {:.3} HF {:.3}\n",
            checksum,
            *debt as f64 / 1e6,
            *coll as f64 / 1e18,
            *hf as f64 / 1e18
        ));
    }
    out.push_str("]\n");
    if ranked.is_empty() {
        anyhow::bail!("no positions passed the filters - refusing to write an empty watch set");
    }
    std::fs::write(&args.out, &out).with_context(|| format!("write {}", args.out))?;
    eprintln!("wrote {} positions to {}", ranked.len(), args.out);
    print!("{}", out);
    Ok(())
}

fn word0(s: &str) -> u128 {
    word(s, 0)
}


/// eip-55 checksum, keccak via alloy
fn checksum_addr(addr: &str) -> String {
    use alloy::primitives::Address;
    addr.parse::<Address>().map(|a| a.to_checksum(None)).unwrap_or_else(|_| addr.to_string())
}
