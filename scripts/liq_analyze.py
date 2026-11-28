#!/usr/bin/env python3
"""Offline analyzer for logs/liq recorded by solbot-liq-recorder.

Phase 1 questions (answer BEFORE writing any execution code):
  1. How many liquidations per day per protocol, and how bursty are they?
  2. How many liquidation attempts FAIL (= competition racing for the same position)?
  3. Who wins: is the market owned by 1-3 liquidators or is it fragmented?
  4. How big is the typical profit (fee payer net balance change)?

Usage:
  python3 liq_analyze.py summary <liq_dir>
  python3 liq_analyze.py enrich  <liq_dir> <rpc_url> [max_txs]   # fetches successful txs, writes enriched.csv
  python3 liq_analyze.py winners <liq_dir>                         # reads enriched.csv

Only the standard library is used (the VM has no pip packages).
"""
import csv
import glob
import json
import os
import sys
import time
import urllib.request
from collections import Counter, defaultdict

# Public Jito tip accounts: a tx paying one of these was sent through a Jito bundle.
JITO_TIP_ACCOUNTS = {
    "96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5",
    "HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe",
    "Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY",
    "ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49",
    "DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh",
    "ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt",
    "DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL",
    "3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT",
}


def read_events(liq_dir):
    """ok column: 1 = confirmed success, 0 = failed on-chain, 2 = simulated (bot probing, no real tx)."""
    rows = []
    for fn in sorted(glob.glob(os.path.join(liq_dir, "events-*.csv"))):
        with open(fn, newline="", encoding="utf-8", errors="ignore") as f:
            for r in csv.DictReader(f):
                try:
                    rows.append({
                        "ms": int(r["recv_ms"]),
                        "slot": int(r["slot"]),
                        "program": r["program"],
                        "sig": r["signature"],
                        "ok": r["ok"] == "1",
                        "sim": r["ok"] == "2",
                        "err": r["err"],
                        "ix": r["instruction"],
                    })
                except (KeyError, ValueError):
                    continue
    return rows


def read_stats(liq_dir):
    rows = []
    for fn in sorted(glob.glob(os.path.join(liq_dir, "stats-*.csv"))):
        with open(fn, newline="", encoding="utf-8", errors="ignore") as f:
            for r in csv.DictReader(f):
                try:
                    rows.append({
                        "min_ms": int(r["minute_ms"]),
                        "program": r["program"],
                        "total": int(r["total_txs"]),
                        "failed": int(r["failed_txs"]),
                        "liq": int(r["liq_txs"]),
                        "liq_failed": int(r["liq_failed"]),
                    })
                except (KeyError, ValueError):
                    continue
    return rows


def day(ms):
    return time.strftime("%Y-%m-%d", time.gmtime(ms / 1000))


def summary(liq_dir):
    all_ev = read_events(liq_dir)
    sims = [r for r in all_ev if r["sim"]]
    ev = [r for r in all_ev if not r["sim"]]
    st = read_stats(liq_dir)
    if not all_ev and not st:
        print("no data yet")
        return
    span_h = 0.0
    if st:
        span_h = (max(r["min_ms"] for r in st) - min(r["min_ms"] for r in st)) / 3.6e6
    print(f"recorded span: {span_h:.1f} h | real liquidation txs: {len(ev)} | simulated probes: {len(sims)}")
    if sims:
        sim_errs = Counter(r["err"] or "OK(would succeed)" for r in sims)
        print("  simulated liquidation probes (other bots checking accounts), by result:")
        for e, n in sim_errs.most_common(5):
            print(f"    {n:5d}  {e}")
        would_win = sum(1 for r in sims if not r["err"])
        print(f"  probes that would have succeeded: {would_win}")

    by_prog = defaultdict(lambda: Counter())
    for r in ev:
        by_prog[r["program"]]["ok" if r["ok"] else "failed"] += 1
    print("\n== liquidation attempts by protocol ==")
    for p, c in by_prog.items():
        tot = c["ok"] + c["failed"]
        print(f"  {p:10s} attempts={tot:5d} success={c['ok']:5d} failed={c['failed']:5d} "
              f"fail_rate={c['failed']/tot*100 if tot else 0:5.1f}%")

    print("\n== per UTC day (successful liquidations) ==")
    per_day = defaultdict(Counter)
    for r in ev:
        if r["ok"]:
            per_day[day(r["ms"])][r["program"]] += 1
    for d in sorted(per_day):
        print(f"  {d}: " + ", ".join(f"{p}={n}" for p, n in sorted(per_day[d].items())))

    print("\n== failure reasons (top 8) ==")
    errs = Counter(r["err"] for r in ev if not r["ok"])
    for e, n in errs.most_common(8):
        print(f"  {n:5d}  {e}")

    # Competition proxy: successful liquidations with at least one failed attempt in a +-2 slot window
    slots_ok = {(r["program"], r["slot"]) for r in ev if r["ok"]}
    contested = 0
    for p, s in slots_ok:
        if any(r["program"] == p and (not r["ok"]) and abs(r["slot"] - s) <= 2 for r in ev):
            contested += 1
    print(f"\ncontested wins (failed attempts within +-2 slots): {contested}/{len(slots_ok)} slots with a win")

    if st:
        tot = sum(r["total"] for r in st)
        fl = sum(r["failed"] for r in st)
        print(f"\nall program txs seen: {tot:,} (failed {fl/tot*100 if tot else 0:.1f}%)")


def rpc(url, method, params):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    req = urllib.request.Request(url, data=body, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=15) as r:
        return json.loads(r.read().decode())


def enrich(liq_dir, rpc_url, max_txs):
    ev = [r for r in read_events(liq_dir) if r["ok"] and not r["sim"]]
    out_path = os.path.join(liq_dir, "enriched.csv")
    done = set()
    if os.path.exists(out_path):
        with open(out_path, newline="") as f:
            done = {r["signature"] for r in csv.DictReader(f)}
    todo = [r for r in ev if r["sig"] not in done][:max_txs]
    print(f"fetching {len(todo)} txs (already enriched: {len(done)})")
    new_file = not os.path.exists(out_path)
    with open(out_path, "a", newline="") as f:
        w = csv.writer(f)
        if new_file:
            w.writerow(["signature", "program", "slot", "payer", "fee_lamports", "payer_lamports_delta",
                        "n_ix", "has_jito_tip", "ix"])
        for i, r in enumerate(todo, 1):
            try:
                res = rpc(rpc_url, "getTransaction",
                          [r["sig"], {"encoding": "json", "maxSupportedTransactionVersion": 0,
                                      "commitment": "confirmed"}])
                tx = res.get("result")
                if not tx:
                    continue
                keys = tx["transaction"]["message"]["accountKeys"]
                meta = tx["meta"]
                payer = keys[0]
                delta = meta["postBalances"][0] - meta["preBalances"][0]
                n_ix = len(tx["transaction"]["message"]["instructions"])
                tip = any(k in JITO_TIP_ACCOUNTS for k in keys)
                w.writerow([r["sig"], r["program"], r["slot"], payer, meta["fee"], delta, n_ix, int(tip), r["ix"]])
            except Exception as e:  # network hiccups: skip and continue
                print("  skip", r["sig"][:10], e)
            if i % 25 == 0:
                f.flush()
                print(f"  {i}/{len(todo)}")
            time.sleep(0.12)  # stay well inside free RPC limits


def winners(liq_dir):
    path = os.path.join(liq_dir, "enriched.csv")
    if not os.path.exists(path):
        print("run enrich first")
        return
    rows = list(csv.DictReader(open(path, newline="")))
    if not rows:
        print("enriched.csv is empty")
        return
    c = Counter(r["payer"] for r in rows)
    n = len(rows)
    print(f"enriched liquidations: {n} | distinct liquidators: {len(c)}")
    cum = 0
    print("\n== top liquidators (share of wins) ==")
    for payer, k in c.most_common(8):
        cum += k
        print(f"  {payer[:8]}..  wins={k:4d} share={k/n*100:5.1f}% cumulative={cum/n*100:5.1f}%")
    deltas = sorted(int(r["payer_lamports_delta"]) / 1e9 for r in rows)
    print("\n== liquidator SOL balance change per tx (SOL; token profit not included) ==")
    print(f"  median={deltas[len(deltas)//2]:+.4f} p10={deltas[len(deltas)//10]:+.4f} p90={deltas[(9*len(deltas))//10]:+.4f}")
    tipped = sum(int(r["has_jito_tip"]) for r in rows)
    print(f"\ntxs that include a Jito tip account: {tipped}/{n} ({tipped/n*100:.0f}%)")


if __name__ == "__main__":
    if len(sys.argv) < 3:
        print(__doc__)
        sys.exit(1)
    cmd, d = sys.argv[1], sys.argv[2]
    if cmd == "summary":
        summary(d)
    elif cmd == "enrich":
        enrich(d, sys.argv[3], int(sys.argv[4]) if len(sys.argv) > 4 else 300)
    elif cmd == "winners":
        winners(d)
    else:
        print(__doc__)
