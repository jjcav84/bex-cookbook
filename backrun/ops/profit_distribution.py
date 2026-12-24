#!/usr/bin/env python3
"""Aggregate gate-probe profit sizes from the backrun service log into an evidence report.

Usage:
    ops/profit_distribution.py [--log PATH] [--sqlite PATH] [--days N]
    ops/profit_distribution.py --self-test      # checks parsing and bucketing, no files

Reads the `gate probe` lines written by the sim gate (PR #1): every head carries
target/probed/survivors/reverted/errored and best_profit_wei when at least one group
survived. Survivor events are bucketed by profit size and rolled up per UTC day next
to send and landing counts from the sqlite, so a zero-inclusion day can be weighed:
a day whose probes found fat profit and still landed nothing is strong evidence that
share and placement, not profit existence, bind inclusion. A day of dust is weak
evidence either way.

Buckets (wei): dust < 1e14, thin < 1e15, meaningful < 1e16, fat >= 1e16.
Stdlib only.
"""
import argparse
import re
import sqlite3
import sys
from collections import defaultdict

ANSI = re.compile(r"\x1b\[[0-9;]*m")
DAY = re.compile(r"^(\d{4}-\d{2}-\d{2})T")
PROBE = re.compile(
    r"gate probe target=(\d+) probed=(\d+) "
    r"survivors=(\d+) reverted=(\d+) errored=(\d+) best_profit_wei=(\S+)"
)

DUST, THIN, MEANINGFUL = 10**14, 10**15, 10**16


def bucket(wei):
    if wei < DUST:
        return "dust"
    if wei < THIN:
        return "thin"
    if wei < MEANINGFUL:
        return "meaningful"
    return "fat"


def parse_probes(text):
    """Yield (day, target, survivors, best_wei_or_None) per probe line."""
    for raw in text.splitlines():
        line = ANSI.sub("", raw)
        m = PROBE.search(line)
        if not m:
            continue
        d = DAY.match(line)
        if not d:
            continue
        target, _probed, survivors, _rev, _err, best = m.groups()
        yield d.group(1), int(target), int(survivors), (int(best) if best != "-" else None)


def aggregate(probes):
    days = defaultdict(lambda: {"passes": 0, "events": 0, "max_wei": 0,
                                "dust": 0, "thin": 0, "meaningful": 0, "fat": 0,
                                "sent_groups": 0})
    for day, _target, survivors, best in probes:
        d = days[day]
        d["passes"] += 1
        if survivors:
            d["events"] += 1
            d["sent_groups"] += survivors
            if best is not None:
                d[bucket(best)] += 1
                d["max_wei"] = max(d["max_wei"], best)
    return days


def weight(d, landings):
    """Evidence weight of a zero-inclusion day."""
    if landings:
        return "INCLUSION"
    if d["fat"]:
        return "STRONG"
    if d["meaningful"]:
        return "MODERATE"
    if d["thin"] or d["dust"]:
        return "weak"
    return "no-evidence"


def send_landing_counts(path, since_block=26698701):
    try:
        con = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
        sent = con.execute("select count(*) from sent where block >= ?", (since_block,)).fetchone()[0]
        landed = con.execute("select count(*) from landing").fetchone()[0]
        con.close()
        return sent, landed
    except Exception:
        return None, None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--log", default="ops/work/service.log")
    ap.add_argument("--sqlite", default="ops/work/bex-backrun.sqlite")
    ap.add_argument("--days", type=int, default=0, help="only the last N days")
    ap.add_argument("--self-test", action="store_true")
    args = ap.parse_args()

    if args.self_test:
        fixture = (
            "\x1b[2m2026-12-24T07:19:53.7Z\x1b[0m \x1b[32m INFO\x1b[0m bex_backrun::run: "
            "gate probe target=100 probed=295 survivors=0 reverted=295 errored=0 best_profit_wei=-\n"
            "2026-12-24T07:20:05.9Z INFO bex_backrun::run: gate probe \x1b[3mtarget\x1b[0m\x1b[2m=\x1b[0m101 "
            "\x1b[3mprobed\x1b[0m\x1b[2m=\x1b[0m295 \x1b[3msurvivors\x1b[0m\x1b[2m=\x1b[0m5 \x1b[3mreverted\x1b[0m\x1b[2m=\x1b[0m290 "
            "\x1b[3merrored\x1b[0m\x1b[2m=\x1b[0m0 \x1b[3mbest_profit_wei\x1b[0m\x1b[2m=\x1b[0m59198007959825\n"
            "2026-12-24T08:00:00.0Z INFO bex_backrun::run: gate probe target=102 probed=295 "
            "survivors=1 reverted=294 errored=0 best_profit_wei=2500000000000000\n"
            "2026-12-25T00:00:12.0Z INFO bex_backrun::run: gate probe target=103 probed=295 "
            "survivors=1 reverted=294 errored=0 best_profit_wei=99999999999999999\n"
        )
        rows = list(parse_probes(fixture))
        assert len(rows) == 4, f"parsed {len(rows)}"
        assert rows[0][3] is None and rows[1][3] == 59198007959825, "dash vs value"
        days = aggregate(rows)
        d24, d25 = days["2026-12-24"], days["2026-12-25"]
        assert d24["passes"] == 3 and d24["events"] == 2 and d24["sent_groups"] == 6, d24
        assert d24["dust"] == 1 and d24["meaningful"] == 1 and d24["fat"] == 0, d24
        assert d24["max_wei"] == 2500000000000000, d24["max_wei"]
        assert weight(d24, 0) == "MODERATE", weight(d24, 0)
        assert weight(d24, 1) == "INCLUSION"
        assert d25["fat"] == 1 and weight(d25, 0) == "STRONG"
        assert bucket(1) == "dust" and bucket(DUST) == "thin"
        assert bucket(THIN) == "meaningful" and bucket(MEANINGFUL) == "fat"
        empty = weight({"fat": 0, "meaningful": 0, "thin": 0, "dust": 0}, 0)
        assert empty == "no-evidence", empty
        print("self-test ok")
        return 0

    try:
        text = open(args.log, errors="replace").read()
    except OSError as e:
        print(f"cannot read {args.log}: {e}", file=sys.stderr)
        return 1

    days = aggregate(parse_probes(text))
    if not days:
        print("no gate probe lines found — is the sim gate running?")
        return 1

    sent, landed = send_landing_counts(args.sqlite)
    keys = sorted(days)[-args.days:] if args.days else sorted(days)
    print("day         passes events groups  dust  thin meanng   fat   max_profit_eth  weight(zero-inclusion)")
    for day in keys:
        d = days[day]
        w = weight(d, landed or 0)
        print(f"{day}  {d['passes']:>6} {d['events']:>6} {d['sent_groups']:>6} "
              f"{d['dust']:>6} {d['thin']:>5} {d['meaningful']:>6} {d['fat']:>5} "
              f"{d['max_wei']/1e18:>14.6f}  {w}")
    total_events = sum(d["events"] for d in days.values())
    total_groups = sum(d["sent_groups"] for d in days.values())
    biggest = max((d["max_wei"] for d in days.values()), default=0)
    print(f"total: {sum(d['passes'] for d in days.values())} probe passes, {total_events} survivor events, "
          f"{total_groups} groups sent" +
          (f", {sent} sqlite sends, {landed} landings" if sent is not None else "") +
          f", biggest probe profit {biggest/1e18:.6f} ETH")
    return 0


if __name__ == "__main__":
    sys.exit(main())
