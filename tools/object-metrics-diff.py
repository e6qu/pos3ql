#!/usr/bin/env python3
"""Write one schema-versioned object-store metric interval."""

import argparse
import json
import pathlib
import time

from benchmark import read_metrics, read_operations_metrics, subtract_metrics


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--before", type=pathlib.Path)
    parser.add_argument("--after", type=pathlib.Path)
    parser.add_argument("--operations-port", type=int,
                        help="read startup counters directly from a fresh local pos3ql process")
    parser.add_argument("--verify-fixture", type=pathlib.Path,
                        help="compare initial startup counts with the fixture snapshot")
    parser.add_argument("--label", required=True)
    parser.add_argument("--elapsed-seconds", type=float, required=True)
    parser.add_argument("--output", type=pathlib.Path, required=True)
    parser.add_argument("--require-read", action="store_true")
    args = parser.parse_args()
    if (args.before is None) != (args.after is None):
        parser.error("--before and --after must be provided together")
    if args.operations_port is not None and args.before is not None:
        parser.error("--operations-port and file snapshots are mutually exclusive")
    if args.verify_fixture is not None and args.operations_port is None:
        parser.error("--verify-fixture requires --operations-port")
    if args.require_read and args.before is None and args.operations_port is None:
        parser.error("--require-read requires object-store metrics")
    metrics = None
    if args.operations_port is not None:
        metrics = read_operations_metrics("127.0.0.1", args.operations_port)
    elif args.before is not None:
        before = json.loads(args.before.read_text(encoding="utf-8"))
        after = json.loads(args.after.read_text(encoding="utf-8"))
        metrics = subtract_metrics(after, before)
    if args.verify_fixture is not None:
        probe = metrics["by_operation"]["readiness_get"]
        totals = {
            **{key: metrics[key] + probe[key] for key in (
                "request_body_bytes", "response_body_bytes", "errors",
            )},
            "schema_version": metrics["schema_version"],
            "requests": {**metrics["requests"], "get": metrics["requests"]["get"] + probe["requests"]},
        }
        deadline = time.monotonic() + 2
        while True:
            fixture = read_metrics(args.verify_fixture)
            if totals == fixture:
                break
            if time.monotonic() >= deadline:
                raise SystemExit(f"startup object traffic mismatch: pos3ql={totals}; fixture={fixture}")
            time.sleep(0.05)
    if args.require_read and metrics["requests"]["get"] + metrics["requests"]["range_get"] == 0:
        raise SystemExit("recovery observed no shared-object-store reads")
    result = {
        "schema_version": 1,
        "artifact_type": "recovery",
        "label": args.label,
        "elapsed_seconds": args.elapsed_seconds,
        "object_store": metrics,
    }
    args.output.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
