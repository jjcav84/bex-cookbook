#!/usr/bin/env python3
"""The probe: evaluate the watch set against your own node, no builder, no signer, no cost.

Statically calls the solver's runtime bytecode with the same calldata the builder would use,
on the head block of your local node. The cheapest possible smoke test: it answers "is the
wiring right and what does the compute say about the market as it is" before any admission or
deployment question arises. On a quiet market the answer is a revert with NoProfit(), and that
is the correct answer.

Usage: python3 ops/probe.py [watchset.json]
  BEX_RPC_HTTP  mainnet JSON-RPC (default http://127.0.0.1:8545)
"""
import json, os, sys
import requests
from eth_abi import encode
from eth_utils import keccak

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
RPC = os.environ.get("BEX_RPC_HTTP", "http://127.0.0.1:8545")
USDC = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
POOL = "0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640"

solver_hex = open(os.path.join(ROOT, "contracts", "out-runtime", "solver.hex")).read().strip()
solver_bytes = bytes.fromhex(solver_hex[2:] if solver_hex.startswith("0x") else solver_hex)

watch_path = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "example-watchset.json")
users = json.load(open(watch_path))

SOLVE_SIG = "solve((address[],address,address,bool,uint256,uint256,uint256,uint160,uint256,uint256,uint256,uint256,uint16,address,bytes32))"
probe_addr = "0x0000000000000000000000000000000000000001"
tag = b"\x00" * 32
params = (users, POOL, USDC, False, 6, 500, 150, 0, 2_000_000_000_000_000, 0, 1_800_000, 500_000_000_000, 5000, probe_addr, tag)
enc = encode(["(address[],address,address,bool,uint256,uint256,uint256,uint160,uint256,uint256,uint256,uint256,uint16,address,bytes32)"], [params])
calldata = "0x" + (keccak(text=SOLVE_SIG)[:4] + enc).hex()

# install the solver at a throwaway address via eth_call state override
override_addr = "0x" + keccak(text="liq-probe")[-20:].hex()
body = {
    "jsonrpc": "2.0", "id": 1, "method": "eth_call",
    "params": [
        {"to": override_addr, "data": calldata},
        "latest",
        {override_addr: {"code": "0x" + solver_bytes.hex()}},
    ],
}
r = requests.post(RPC, json=body, timeout=30).json()
ERRORS = {"0xe39aafee": "NoProfit()", "0xf896186e": "ProfitBelowPlan()", "0x011e88af": "RepayImpossible()",
          "0xecd588fb": "InclusionBarUnpayable()", "0x2171b80b": "BadPlan()"}
if "result" in r and r["result"] != "0x":
    print(f"SOLVE RETURNED A PLAN ({len(r['result'])//2 - 1} bytes): positions are liquidatable right now")
    print("the next step is simulate, not probe: ops/run.sh simulate")
elif "error" in r:
    data = r["error"].get("data", "") or ""
    sel = data[:10] if isinstance(data, str) else ""
    print(f"solver reverted: {sel} = {ERRORS.get(sel, r['error'].get('message', 'unknown'))}")
    if sel == "0xe39aafee":
        print("correct: the market is quiet, and doing nothing is what a quiet market is for.")
        print("for the money path, run the cascade replay: python3 ops/replay.py")
else:
    print("unexpected response:", json.dumps(r)[:300])
