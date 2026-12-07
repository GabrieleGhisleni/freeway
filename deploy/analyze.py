"""Summarize `GET /admin/info` (JSON on stdin): which providers and models fail, and why.

Counters in /admin/info cover the last 24 hours. Every row also shows how long ago
the last failure and the last success were.
Run it with `make models`.
"""
import json
import sys
import time
from collections import Counter, defaultdict


def ago(ts, now):
    if not ts:
        return "never"
    h = (now - ts) / 3600
    return f"{h * 60:.0f}m ago" if h < 1 else f"{h:.0f}h ago" if h < 48 else f"{h / 24:.0f}d ago"


def verdict(m):
    last_kind = m.get("last_failure_kind")
    if not last_kind:
        # Older servers only report aggregate kinds.
        kinds = [kind for kind, count in m["failures_by_kind"].items() if count]
        if len(kinds) != 1:
            return "mixed failures" if kinds else "failure type unavailable"
        last_kind = kinds[0]
    return {
        "bad_request": "request rejected",
        "rate_limit": "rate-limited (429)",
        "server": "upstream error (5xx, timeout or invalid reply)",
        "auth": "provider key rejected",
        "unavailable": "endpoint unavailable",
    }.get(last_kind, "failure type unavailable")


def main():
    d = json.load(sys.stdin)
    now = d.get("now", time.time())

    window = d.get("window_seconds")
    print(f"PROVIDERS (last {window / 3600:g}h)" if window else "PROVIDERS (legacy cumulative)")
    for p, v in sorted(d["providers"].items(), key=lambda kv: (kv[1]["success_rate"] is None, kv[1]["success_rate"])):
        rate = v["success_rate"]
        success = f"{rate:.0%}" if rate is not None else "n/a"
        print(f"  {p:11} ok={v['ok']:4} failed={v['failed']:4} success={success}")

    kinds = defaultdict(Counter)
    for m in d["models"]:
        for k, n in m["failures_by_kind"].items():
            kinds[m["endpoint"].split("/")[0]][k] += n
    print("\nFAILURES BY KIND")
    for p, c in kinds.items():
        print(f"  {p:11} {dict(c)}")

    print("\nMODELS WITH FAILURES (worst first)")
    bad = [m for m in d["models"] if m["failed"]]
    for m in sorted(bad, key=lambda m: (m["success_rate"], -m["failed"])):
        print(f"  {m['endpoint'][:50]:50} tier={str(m['tier']):8} ok={m['ok']:3} failed={m['failed']:3} "
              f"last_fail={ago(m['last_failed_at'], now):9} last_ok={ago(m['last_ok_at'], now)}")
        print(f"      {verdict(m)}")
        if m["last_error"]:
            print(f"      last error: {m['last_error'][:140]}")

    if d["paused"]:
        print("\nPAUSED NOW")
        for p in d["paused"]:
            print(f"  {p}")


if __name__ == "__main__":
    main()
