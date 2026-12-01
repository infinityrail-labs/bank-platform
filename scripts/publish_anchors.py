#!/usr/bin/env python3
"""Keep an OFF-SITE copy of the bank's ledger anchors, and shout if history was rewritten.

Why: the ledger is a hash chain, and the bank records its head hash every hour (an "anchor").
If someone with database access rewrote history AND recomputed every hash, the chain would still look
consistent from the inside. But a copy of the anchors kept somewhere they cannot reach would no
longer match. This script is that copy. Run it daily from a machine that is NOT run by the bank's
operators (a different cloud account, a notary service, a regulator's server).

    publish_anchors.py --url https://bank.example.com/chain/anchors --file anchors.jsonl \\
                       [--offsite-cmd 'aws s3 cp {file} s3://my-audit-bucket/anchors.jsonl']

Exit codes: 0 ok, 2 ALARM (the live anchors disagree with the saved copy), 1 could not fetch.
Standard library only.
"""
import argparse
import json
import os
import subprocess
import sys
import urllib.request


def fetch(url, limit):
    with urllib.request.urlopen(f"{url}?limit={limit}", timeout=30) as response:
        return json.load(response)


def load(path):
    if not os.path.exists(path):
        return []
    with open(path, encoding="utf-8") as handle:
        return [json.loads(line) for line in handle if line.strip()]


def check(saved, live):
    """Return a list of problems (empty = consistent)."""
    problems = []
    live_by_id = {a["id"]: a for a in live}
    oldest_live = min(live_by_id) if live_by_id else None
    for old in saved:
        now = live_by_id.get(old["id"])
        if now is None:
            # Only a problem if the live list SHOULD still contain it.
            if oldest_live is not None and old["id"] >= oldest_live:
                problems.append(f"anchor {old['id']} was deleted from the bank")
        elif (now["head_index"], now["head_hash"]) != (old["head_index"], old["head_hash"]):
            problems.append(
                f"anchor {old['id']} CHANGED: saved block {old['head_index']} {old['head_hash'][:16]}..., "
                f"bank now says block {now['head_index']} {now['head_hash'][:16]}..."
            )
    # The ledger only grows: a later anchor can never point at an earlier block.
    ordered = sorted(saved + [a for a in live if a["id"] not in {s["id"] for s in saved}], key=lambda a: a["id"])
    for before, after in zip(ordered, ordered[1:]):
        if after["head_index"] < before["head_index"]:
            problems.append(f"the ledger went BACKWARDS between anchor {before['id']} and {after['id']}")
    return problems


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--url", required=True, help="the bank's /chain/anchors address (public)")
    parser.add_argument("--file", required=True, help="where to keep the copy (append-only JSON lines)")
    parser.add_argument("--limit", type=int, default=1000)
    parser.add_argument("--offsite-cmd", help="command to copy the file off this machine; {file} is replaced by its path")
    args = parser.parse_args()

    try:
        live = fetch(args.url, args.limit)
    except Exception as error:  # network, HTTP, bad JSON
        print(f"could not fetch anchors: {error}", file=sys.stderr)
        return 1

    saved = load(args.file)
    problems = check(saved, live)
    if problems:
        print("!" * 70, file=sys.stderr)
        print("ALARM: the bank's ledger anchors do not match the saved copy.", file=sys.stderr)
        for problem in problems:
            print(" - " + problem, file=sys.stderr)
        print("History may have been rewritten. Do not trust the bank's ledger until this is explained.", file=sys.stderr)
        print("!" * 70, file=sys.stderr)
        return 2  # the file is left untouched: it is the evidence

    known = {a["id"] for a in saved}
    new = sorted((a for a in live if a["id"] not in known), key=lambda a: a["id"])
    if new:
        with open(args.file, "a", encoding="utf-8") as handle:
            for anchor in new:
                handle.write(json.dumps(anchor, sort_keys=True) + "\n")
            handle.flush()
            os.fsync(handle.fileno())
    print(f"ok: {len(saved)} anchors already saved, {len(new)} new, copy is consistent with the bank")

    if args.offsite_cmd:
        command = args.offsite_cmd.replace("{file}", args.file)
        if subprocess.run(command, shell=True).returncode != 0:
            print("the off-site copy command FAILED", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
