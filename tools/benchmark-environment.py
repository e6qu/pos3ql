#!/usr/bin/env python3
"""Capture the identities needed to reproduce a performance run."""

import argparse
import datetime
import hashlib
import json
import math
import os
import pathlib
import platform
import subprocess
import sys


def command(*arguments):
    try:
        return subprocess.check_output(arguments, text=True, stderr=subprocess.DEVNULL).strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def physical_memory():
    try:
        return os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE")
    except (ValueError, OSError, AttributeError):
        return None


def available_cpu_count():
    if hasattr(os, "sched_getaffinity"):
        return len(os.sched_getaffinity(0))
    return os.cpu_count()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", type=pathlib.Path, required=True)
    parser.add_argument("--binary", type=pathlib.Path, required=True)
    parser.add_argument("--mode", required=True)
    parser.add_argument("--rows", type=int, required=True)
    parser.add_argument("--table-capacity", type=int, required=True)
    parser.add_argument("--row-overlay-slots", type=int, required=True)
    parser.add_argument("--row-work-bytes", type=int, required=True)
    parser.add_argument("--row-work-leases", type=int, required=True)
    parser.add_argument("--execution-control-bytes", type=int, required=True)
    parser.add_argument("--execution-control-leases", type=int, required=True)
    parser.add_argument("--definition-image-slots", type=int, required=True)
    parser.add_argument("--table-metadata-bytes", type=int, required=True)
    parser.add_argument("--table-metadata-leases", type=int, required=True)
    parser.add_argument("--checkpoint-manifest-bytes", type=int, required=True)
    parser.add_argument("--object-store-response-bytes", type=int, required=True)
    parser.add_argument("--statistics-bytes", type=int, required=True)
    parser.add_argument("--statistics-leases", type=int, required=True)
    parser.add_argument("--index-statistics-slots", type=int, required=True)
    parser.add_argument("--operations", type=int, required=True)
    parser.add_argument("--clients", type=int, required=True)
    parser.add_argument("--catalog-relations", type=int, required=True)
    parser.add_argument("--replicas", type=int, required=True)
    parser.add_argument("--replica-copy-reserve-bytes", type=int, required=True)
    parser.add_argument("--object-latency-ms", type=float, required=True)
    parser.add_argument("--object-latency-injected", type=int, choices=(0, 1), required=True)
    parser.add_argument("--object-store-implementation", required=True)
    parser.add_argument("--object-store-backing", required=True)
    parser.add_argument("--object-store-image", default="")
    parser.add_argument("--object-store-image-id", default="")
    parser.add_argument(
        "--object-store-independent-implementation", type=int, choices=(0, 1), required=True
    )
    parser.add_argument(
        "--object-store-independently-operated", type=int, choices=(0, 1), required=True
    )
    parser.add_argument("--object-store-request-metrics", type=int, choices=(0, 1), required=True)
    parser.add_argument("--object-store-endpoint", required=True)
    parser.add_argument("--object-store-bucket", required=True)
    parser.add_argument("--object-store-prefix", required=True)
    parser.add_argument("--object-store-region", required=True)
    parser.add_argument(
        "--object-store-addressing", choices=("path", "virtual_hosted"), required=True
    )
    parser.add_argument("--object-store-tls", type=int, choices=(0, 1), required=True)
    parser.add_argument("--object-store-tls-ca-file", default="")
    parser.add_argument("--hardware-description", required=True)
    parser.add_argument("--network-description", required=True)
    parser.add_argument("--cache-storage-description", required=True)
    parser.add_argument("--disk-cache-mib", type=int, required=True)
    parser.add_argument("--timeout-seconds", type=float, required=True)
    parser.add_argument("--checkpoint-profile", type=int, choices=(0, 1), default=0)
    parser.add_argument("--checkpoint-duration-seconds", type=float, default=0.0)
    args = parser.parse_args()
    if min(args.row_overlay_slots, args.row_work_bytes, args.row_work_leases, args.execution_control_bytes,
           args.execution_control_leases, args.definition_image_slots,
           args.table_metadata_bytes, args.table_metadata_leases, args.statistics_bytes,
           args.statistics_leases, args.index_statistics_slots) <= 0:
        parser.error("shared capacities must be positive")
    if any(value % 64 for value in
           (args.row_work_bytes, args.table_metadata_bytes, args.statistics_bytes)):
        parser.error("row-work-bytes, table-metadata-bytes and statistics-bytes must be multiples of 64")
    if not 0 < args.checkpoint_manifest_bytes <= args.object_store_response_bytes:
        parser.error("object-store response capacity must cover the positive checkpoint manifest capacity")
    if not math.isfinite(args.checkpoint_duration_seconds) or args.checkpoint_duration_seconds < 0:
        parser.error("checkpoint duration must be nonnegative and finite")
    if not math.isfinite(args.object_latency_ms) or args.object_latency_ms < 0:
        parser.error("object latency must be nonnegative and finite")
    if args.mode == "checkpoint" and args.checkpoint_duration_seconds == 0:
        parser.error("checkpoint mode requires a positive duration")
    if args.replica_copy_reserve_bytes < 0 or (
        (args.replica_copy_reserve_bytes > 0) != (args.replicas > 0)
    ):
        parser.error("replica copy reserve must be positive for replica runs and zero otherwise")
    if args.catalog_relations < 0:
        parser.error("catalog relations must be nonnegative")
    if args.object_store_independently_operated:
        if not args.object_store_independent_implementation:
            parser.error("an independently operated object store must be an independent implementation")
        if not args.object_store_tls:
            parser.error("an independently operated object store must use TLS")
        if not args.object_store_prefix:
            parser.error("an independently operated object store requires an isolated prefix")
    binary_bytes = args.binary.read_bytes()
    tls_ca_sha256 = None
    if args.object_store_tls_ca_file:
        tls_ca_bytes = pathlib.Path(args.object_store_tls_ca_file).read_bytes()
        tls_ca_sha256 = hashlib.sha256(tls_ca_bytes).hexdigest()
    status = command("git", "status", "--porcelain")
    result = {
        "schema_version": 2,
        "artifact_type": "environment",
        "generated_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "git_commit": command("git", "rev-parse", "HEAD"),
        "git_dirty": bool(status),
        "pos3ql_binary_sha256": hashlib.sha256(binary_bytes).hexdigest(),
        "platform": platform.platform(),
        "machine": platform.machine(),
        "processor": platform.processor() or None,
        "logical_cpu_count": available_cpu_count(),
        "physical_memory_bytes": physical_memory(),
        "hardware_description": args.hardware_description,
        "python_version": sys.version.splitlines()[0],
        "rustc_version": command("rustc", "--version"),
        "docker_version": command("docker", "version", "--format", "{{.Server.Version}}"),
        "suite": {
            "mode": args.mode,
            "rows": args.rows,
            "table_capacity": args.table_capacity,
            "row_overlay_slots": args.row_overlay_slots,
            "row_work_bytes": args.row_work_bytes,
            "row_work_leases": args.row_work_leases,
            "execution_control_bytes": args.execution_control_bytes,
            "execution_control_leases": args.execution_control_leases,
            "definition_image_slots": args.definition_image_slots,
            "table_metadata_bytes": args.table_metadata_bytes,
            "table_metadata_leases": args.table_metadata_leases,
            "checkpoint_manifest_bytes": args.checkpoint_manifest_bytes,
            "object_store_response_bytes": args.object_store_response_bytes,
            "statistics_bytes": args.statistics_bytes,
            "statistics_leases": args.statistics_leases,
            "index_statistics_slots": args.index_statistics_slots,
            "operations_per_client": args.operations,
            "clients": args.clients,
            "catalog_relations": args.catalog_relations,
            "logical_replicas": args.replicas,
            "replica_copy_reserve_bytes": args.replica_copy_reserve_bytes,
            "object_latency_ms": args.object_latency_ms,
            "object_latency_injected": bool(args.object_latency_injected),
            "disk_cache_mib": args.disk_cache_mib,
            "timeout_seconds": args.timeout_seconds,
            "checkpoint_profile_enabled": bool(args.checkpoint_profile),
            "checkpoint_duration_seconds": args.checkpoint_duration_seconds,
            "checkpoint_settled_before_interference": args.mode == "checkpoint",
            "cache_storage_description": args.cache_storage_description,
        },
        "pos3ql_object_store": {
            "implementation": args.object_store_implementation,
            "backing": args.object_store_backing,
            "container_image": args.object_store_image or None,
            "container_image_id": args.object_store_image_id or None,
            "independent_implementation": bool(args.object_store_independent_implementation),
            "independently_operated": bool(args.object_store_independently_operated),
            "request_metrics_available": bool(args.object_store_request_metrics),
            "endpoint": args.object_store_endpoint,
            "bucket": args.object_store_bucket,
            "prefix": args.object_store_prefix or None,
            "region": args.object_store_region,
            "addressing": args.object_store_addressing,
            "tls": bool(args.object_store_tls),
            "tls_ca_sha256": tls_ca_sha256,
            "network_description": args.network_description,
        },
    }
    args.output.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
