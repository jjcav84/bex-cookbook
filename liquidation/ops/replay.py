#!/usr/bin/env python3
"""The cascade replay: the recipe's end-to-end demonstration against the live builder.

Two runs per invocation:

  ACT 1 - the market as it is. The request with no override: the compute evaluates the watch
          set on the quiet market and correctly refuses. Most of a liquidation bot's life is
          exactly this silence, and it is worth seeing once.

  ACT 2 - the cascade injected. A state override installs the crash oracle over the real Aave
          oracle inside the simulation, the compute assembles the batch, and the execute
          simulates the full atomic path: flash-swap borrow, liquidation, seizure, conversion,
          repayment, builder paid.

Nothing deploys, nothing lands on chain, the simulations cost nothing. The profit magnitude is
theatre - seizure prices at the crashed oracle while conversion runs at the uncrashed pool,
which inverts in a real cascade - but the mechanics are exact, and exact mechanics are what a
recipe demonstrates.

Usage:
  python3 ops/replay.py [watchset.json]

  watchset.json: a JSON list of user addresses holding open WETH-collateral / USDC-debt
  positions, largest-first. Default: ops/example-watchset.json.

Environment:
  BEX_SIGNER_FILE   JSON file with the signer key in "private_key" (required)
  BEX_RPC_HTTP      mainnet JSON-RPC (default http://127.0.0.1:4000/rpc/ethereum)
  BEX_ENDPOINT      builder endpoint (default https://rpc.eurekabuilder.xyz)

Needs: python3 with eth_abi, eth_account, eth_utils, requests - pip install eth-abi eth-account eth-utils requests
"""
import json, os, sys, hashlib
import requests
from eth_abi import encode
from eth_account import Account
from eth_account.messages import encode_defunct
from eth_utils import keccak

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)

RPC = os.environ.get("BEX_RPC_HTTP", "http://127.0.0.1:4000/rpc/ethereum")
ENDPOINT = os.environ.get("BEX_ENDPOINT", "https://rpc.eurekabuilder.xyz")
USDC = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
AAVE_ORACLE = "0x54586bE62E3c3580375aE3723C145253060Ca0C2"
USDC_WETH_POOL = "0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640"

def load_hex(name):
    return open(os.path.join(ROOT, "contracts", "out-runtime", name)).read().strip()

solver_hex = load_hex("solver.hex")
executor_hex = load_hex("executor.hex")
shim_hex = load_hex("crash-oracle.hex")

signer_file = os.environ.get("BEX_SIGNER_FILE")
if not signer_file:
    sys.exit("set BEX_SIGNER_FILE to a JSON file with the signer key in \"private_key\"")
acct = Account.from_key(json.load(open(signer_file))["private_key"])
signer = acct.address

watch_path = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "example-watchset.json")
watch = json.load(open(watch_path))
print(f"signer {signer} - watch set {len(watch)} positions from {os.path.basename(watch_path)}")

def hx(b):
    return b if b.startswith("0x") else "0x" + b

def rpc(method, params):
    r = requests.post(RPC, json={"jsonrpc": "2.0", "id": 1, "method": method, "params": params}, timeout=15)
    return r.json().get("result")

SOLVE_SIG = "solve((address[],address,address,bool,uint256,uint256,uint256,uint160,uint256,uint256,uint256,uint256,uint16,address,bytes32))"
EXEC_SIG = "execute((address,address,bool,uint256,uint160,(address,uint256)[],uint256,uint256,address,bytes32))"

def compute_calldata(users):
    tag = b"\x00" * 12 + bytes.fromhex(signer[2:])
    params = (users, USDC_WETH_POOL, USDC, False, 6, 500, 150, 0, 2_000_000_000_000_000, 0, 1_800_000, 500_000_000_000, 5000, signer, tag)
    enc = encode(["(address[],address,address,bool,uint256,uint256,uint256,uint160,uint256,uint256,uint256,uint256,uint16,address,bytes32)"], [params])
    return "0x" + (keccak(text=SOLVE_SIG)[:4] + enc).hex()

def build_request(users, with_crash, target):
    compute_addr = "0x" + keccak(text=f"liq-replay:{signer}:{target}")[-20:].hex()
    executor_addr = "0x" + keccak(text=f"liq-replay-exec:{signer}:{target}")[-20:].hex()
    overrides = {executor_addr.lower(): {"code": hx(executor_hex)}}
    if with_crash:
        overrides[AAVE_ORACLE.lower()] = {"code": hx(shim_hex)}
    return {
        "targetBlock": target,
        "replacementUuid": "12345678-9abc-def0-9abc-" + hashlib.md5(f"liq{target}".encode()).hexdigest()[:12],
        "replacementSeqNumber": target,
        "bex": {
            "compute": {"to": compute_addr, "calldata": compute_calldata(users), "code": hx(solver_hex)},
            "execute": {"to": executor_addr, "selector": "0x" + keccak(text=EXEC_SIG)[:4].hex(),
                        "prefixArgs": "0x", "appendComputeResult": True},
        },
        "stateOverrides": overrides,
    }

def send(req):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "bex_simulate", "params": [req]}, separators=(",", ":")).encode()
    digest = "0x" + keccak(body).hex()
    sig = acct.sign_message(encode_defunct(text=digest)).signature.hex()
    headers = {"content-type": "application/json", "X-Flashbots-Signature": f"{signer}:0x{sig}"}
    return requests.post(ENDPOINT, data=body, headers=headers, timeout=60).json()

ERRORS = {"0xe39aafee": "NoProfit()", "0xf896186e": "ProfitBelowPlan()", "0x011e88af": "RepayImpossible()",
          "0xecd588fb": "InclusionBarUnpayable()", "0x2171b80b": "BadPlan()"}

def show(label, res):
    print(f"\n=== {label} ===")
    r = res.get("result", {})
    if not r:
        print("endpoint error:", json.dumps(res.get("error", res))[:300])
        return
    print("accepted:", r.get("accepted"), "| issues:", r.get("issues"))
    cg = r.get("compute", {}).get("gasUsed")
    eg = r.get("execute", {}).get("gasUsed")
    if cg: print(f"  compute gas {cg:,} (off-chain, free)")
    if eg: print(f"  execute gas {eg:,} of 2,000,000 cap")
    cp = r.get("execute", {}).get("coinbaseProfitWei")
    if cp: print(f"  coinbase profit: {int(cp) / 1e18:.4f} ETH (magnitude inflated by the injected crash - see header)")
    for leg in ("compute", "execute"):
        rd = r.get(leg, {}).get("revertData")
        if rd and len(rd) > 4:
            print(f"  {leg} revert: {rd[:10]} = {ERRORS.get(rd[:10], 'unknown')}")

head = int(rpc("eth_blockNumber", []), 16)
print(f"head {head}")

# One position per request, as production runs them: the execute gas ceiling (2M) and the
# tick-crossing cost of the funding swap kill two-position batches at 1.97M gas. The README's
# craft chapter carries the measurement; this replay reproduces it if you inline both positions
# into a single request instead.
show("ACT 1 - the market as it is: the correct refusal", send(build_request(watch, False, head + 1)))
for i, user in enumerate(watch):
    show(f"ACT 2.{i + 1} - the cascade injected, position {user[:10]}...: the money path",
         send(build_request([user], True, head + 1)))
