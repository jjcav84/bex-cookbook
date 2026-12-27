//! `bex-landtrack`: incremental landing tracker for the liquidation lane.
//!
//! Scans `BatchLiquidated` events on the lane executor, filtered by the lane tag, from a
//! cursor file forward. Appends new landings to a jsonl ledger and prints them. Designed for
//! a systemd timer: run it every few minutes; it picks up where it left off.
//!
//! The event carries the full economics — positionsTried, positionsCleared, profit,
//! paidToCoinbase — so the ledger is the lane profit-and-loss record with zero tracing.

use anyhow::{Context, Result};
use clap::Parser;
use serde_json::{json, Value};
use std::path::PathBuf;

const BATCH_LIQUIDATED_TOPIC: &str = "0xd3ea5e7b8bf7f41a2fcfc94bf2553bed8e0f18546fa600e15e91a4dab6cdd40a";

#[derive(Parser, Debug)]
#[command(about = "incremental landing tracker for the liquidation lane")]
struct Args {
    #[arg(long, env = "BEX_RPC_HTTP", default_value = "http://localhost:4000/rpc/ethereum")]
    rpc: String,
    /// the deployed LiquidationExecutor
    #[arg(long, default_value = "0x2Dc5D1930316E12010d6d884142c7A6774Cd872e")]
    executor: String,
    /// the lane tag (signer address as bytes32)
    #[arg(long, default_value = "0x000000000000000000000000c2b135fb6d1ca384951dc90b3457a823827d881f")]
    tag: String,
    /// cursor file: last fully scanned block
    #[arg(long, default_value = "landtrack.cursor")]
    cursor: PathBuf,
    /// ledger jsonl output path
    #[arg(long, default_value = "landtrack.jsonl")]
    ledger: PathBuf,
    /// first scan start block when no cursor exists (the executor deploy block)
    #[arg(long, default_value_t = 26_721_151)]
    genesis_block: u64,
    /// scan at most this many blocks per run, oldest first
    #[arg(long, default_value_t = 50_000)]
    max_span: u64,
}

fn hexu(v: &Value) -> u64 {
    v.as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0)
}

fn word(s: &str, i: usize) -> u128 {
    let hex = s.trim_start_matches("0x");
    let start = i * 64;
    if hex.len() < start + 64 {
        return 0;
    }
    u128::from_str_radix(&hex[start..start + 64], 16).unwrap_or(0)
}

async fn rpc(client: &reqwest::Client, url: &str, method: &str, params: Value) -> Result<Value> {
    let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    let resp: Value = client.post(url).json(&body).send().await?.json().await?;
    if let Some(err) = resp.get("error") {
        anyhow::bail!("{}: {}", method, err);
    }
    Ok(resp["result"].clone())
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build()?;

    let head = hexu(&rpc(&client, &args.rpc, "eth_blockNumber", json!([])).await?);
    let from = match std::fs::read_to_string(&args.cursor) {
        Ok(s) => s.trim().parse::<u64>().unwrap_or(args.genesis_block) + 1,
        Err(_) => args.genesis_block,
    };
    if from > head {
        eprintln!("cursor {} beyond head {}; nothing to do", from, head);
        return Ok(());
    }
    let to = std::cmp::min(from + args.max_span, head);

    // tag-filtered scan: sparse by construction, big chunks are fine
    let filter = json!({
        "address": args.executor,
        "topics": [BATCH_LIQUIDATED_TOPIC, args.tag],
        "fromBlock": format!("0x{:x}", from),
        "toBlock": format!("0x{:x}", to),
    });
    // chunked scanning: upstreams hard-cap range width regardless of filter sparseness
    let mut logs: Vec<Value> = Vec::new();
    let mut b = from;
    while b < to {
        let end = std::cmp::min(b + 10_000, to);
        let mut f = filter.clone();
        f["fromBlock"] = json!(format!("0x{:x}", b));
        f["toBlock"] = json!(format!("0x{:x}", end));
        match rpc(&client, &args.rpc, "eth_getLogs", json!([f])).await {
            Ok(v) => {
                if let Some(arr) = v.as_array() {
                    logs.extend(arr.iter().cloned());
                }
                b = end;
            }
            Err(e) => {
                eprintln!("warn: chunk {}-{} failed: {}", b, end, e);
                b = end;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }

    let mut ledger_lines = String::new();
    for l in &logs {
        let data = l["data"].as_str().unwrap_or("0x");
        let entry = json!({
            "block": hexu(&l["blockNumber"]),
            "tx": l["transactionHash"],
            "logIndex": hexu(&l["logIndex"]),
            "positionsTried": word(data, 0),
            "positionsCleared": word(data, 1),
            "profitWei": word(data, 2).to_string(),
            "paidToCoinbaseWei": word(data, 3).to_string(),
        });
        let line = serde_json::to_string(&entry)?;
        println!(
            "block {} tx {} cleared {}/{} profit {} wei tip {} wei",
            entry["block"], entry["tx"], entry["positionsCleared"], entry["positionsTried"],
            entry["profitWei"], entry["paidToCoinbaseWei"]
        );
        ledger_lines.push_str(&line);
        ledger_lines.push('\n')
    }
    if !ledger_lines.is_empty() {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&args.ledger)
            .with_context(|| format!("open {}", args.ledger.display()))?;
        f.write_all(ledger_lines.as_bytes())?;
    }

    std::fs::write(&args.cursor, format!("{}", to)).with_context(|| format!("write {}", args.cursor.display()))?;
    eprintln!("scanned {}..{}: {} landings (cursor advanced)", from, to, logs.len());
    Ok(())
}
