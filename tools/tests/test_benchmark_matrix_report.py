import json
import pathlib
import subprocess
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools" / "benchmark-matrix-report.py"


def measured(throughput, p99, requests=None):
    return {
        "completed_operations": 10,
        "throughput_ops_per_second": throughput,
        "latency_ms": {"p99": p99, "maximum": p99 * 2},
        "object_store": requests,
        "fixed_memory_plan_bytes": 1048576,
        "errors": [],
    }


class BenchmarkMatrixReportTest(unittest.TestCase):
    def write_run(self, root, backend, binary="binary-sha", mode="checkpoint", deployment=False):
        directory = root / backend
        directory.mkdir()
        request_metrics = deployment or backend == "fixture"
        environment = {
            "schema_version": 2,
            "artifact_type": "environment",
            "git_commit": "commit",
            "pos3ql_binary_sha256": binary,
            "logical_cpu_count": 2,
            "suite": {
                "mode": mode,
                "rows": 100,
                "table_capacity": 200,
                "row_overlay_slots": 200,
                "row_work_bytes": 8388608,
                "row_work_leases": 128,
                "execution_control_bytes": 262144,
                "execution_control_leases": 256,
                "definition_image_slots": 256,
                "table_metadata_bytes": 67108864,
                "table_metadata_leases": 8192,
                "statistics_bytes": 1048576,
                "statistics_leases": 1024,
                "index_statistics_slots": 4096,
                "operations_per_client": 10,
                "clients": 2,
                "catalog_relations": 128 if mode == "full" else 0,
                "logical_replicas": 0,
                "disk_cache_mib": 16,
                "timeout_seconds": 30,
                "checkpoint_duration_seconds": 1,
                "object_latency_ms": 2 if backend == "fixture" else 0,
                "object_latency_injected": backend == "fixture",
            },
            "pos3ql_object_store": {
                "implementation": backend,
                "backing": "test storage",
                "request_metrics_available": request_metrics,
            },
        }
        if deployment:
            environment["suite"].update({
                "checkpoint_manifest_bytes": 4194304,
                "object_store_response_bytes": 4194304,
            })
        (directory / "environment.json").write_text(json.dumps(environment))
        metrics = None
        if request_metrics:
            metrics = {
                "requests": {"delete": 1, "get": 2, "list": 3, "put": 4, "range_get": 0}
            }
        if mode == "checkpoint":
            labels = {
                "point-concurrency-1": measured(100, 2, metrics),
                "mixed-baseline": measured(80, 3, metrics),
                "mixed-checkpoint-interference": measured(60, 4, metrics),
                "postgresql18-point-concurrency-1": measured(200, 1),
                "postgresql18-mixed-baseline": measured(180, 1.5),
                "postgresql18-mixed-checkpoint-interference": measured(160, 2),
                "postgresql18-matched-point-concurrency-1": measured(190, 1.1),
                "postgresql18-matched-mixed-baseline": measured(170, 1.7),
                "postgresql18-matched-mixed-checkpoint-interference": measured(150, 2.2),
            }
        else:
            labels = {}
            for index, (_, pos3ql, postgres, matched) in enumerate(
                (
                    (
                        "point",
                        "warm-memory-point",
                        "postgresql18-point",
                        "postgresql18-matched-point",
                    ),
                    (
                        "catalog",
                        "warm-memory-catalog-lookup",
                        "postgresql18-catalog-lookup",
                        "postgresql18-matched-catalog-lookup",
                    ),
                    (
                        "insert",
                        "concurrent-insert",
                        "postgresql18-insert",
                        "postgresql18-matched-insert",
                    ),
                    ("scan", "analytical-scan", "postgresql18-scan", "postgresql18-matched-scan"),
                    ("mixed", "mixed-baseline", "postgresql18-mixed", "postgresql18-matched-mixed"),
                )
            ):
                labels[pos3ql] = measured(100 - index, 2 + index, metrics)
                labels[postgres] = measured(200 - index, 1 + index)
                labels[matched] = measured(190 - index, 1.1 + index)
        if deployment:
            metrics["by_operation"] = {}
            labels.update({
                "cold-object-point": measured(50, 4, metrics),
                "cold-object-scan": measured(25, 8, metrics),
                "concurrent-update": measured(75, 6, metrics),
                "postgresql18-update": measured(100, 4),
                "postgresql18-matched-update": measured(90, 5),
            })
            for result in labels.values():
                result["latency_ms"]["p50"] = result["latency_ms"]["p99"] / 2
                if result["object_store"] is not None:
                    result["object_body_bytes_per_operation"] = 321
        for label, result in labels.items():
            artifact = {
                "schema_version": 1,
                "label": label,
                "workload": {"name": "test"},
                "results": result,
            }
            (directory / f"{label}.json").write_text(json.dumps(artifact))
        for filename, profile, limits in (
            (
                "postgresql-server.json",
                "host-available",
                {"cpu_quota": 0, "memory_bytes": 0, "memory_swap_bytes": 0},
            ),
            (
                "postgresql-matched-server.json",
                "resource-matched",
                {"cpu_quota": 2, "memory_bytes": 1048576, "memory_swap_bytes": 1048576},
            ),
        ):
            (directory / filename).write_text(
                json.dumps(
                    {
                        "container_image_id": "sha256:postgresql",
                        "resource_profile": profile,
                        "resource_limits": limits,
                    }
                )
            )

    def test_reports_paired_backends_and_unavailable_provider_metrics(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            for backend in ("fixture", "minio", "seaweedfs"):
                self.write_run(root, backend)
            completed = subprocess.run(
                ["python3", str(SCRIPT), str(root)],
                check=True,
                text=True,
                capture_output=True,
            )
            self.assertIn("| fixture | pos3ql | mixed baseline", completed.stdout)
            self.assertIn(
                "| minio | PostgreSQL 18 host available | mixed with checkpoints",
                completed.stdout,
            )
            self.assertIn(
                "| minio | PostgreSQL 18 resource matched | mixed with checkpoints",
                completed.stdout,
            )
            self.assertIn("| seaweedfs | pos3ql | point", completed.stdout)
            self.assertIn("| fixture | fixture | test storage | 2.00 ms | yes |", completed.stdout)
            self.assertIn("| minio | minio | test storage | none | no |", completed.stdout)
            self.assertIn("| 1.000 | — | 0 |", completed.stdout)
            self.assertIn(
                "| fixture | 2 | 1.00 | 2.00 | 1.00 | 1.00 |",
                completed.stdout,
            )

    def test_rejects_a_different_binary(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            self.write_run(root, "fixture")
            self.write_run(root, "minio", binary="other")
            self.write_run(root, "seaweedfs")
            completed = subprocess.run(
                ["python3", str(SCRIPT), str(root)],
                check=False,
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(completed.returncode, 0)
            self.assertIn("minio used a different pos3ql binary", completed.stderr)

    def test_rejects_a_different_catalog_size(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            for backend in ("fixture", "minio", "seaweedfs"):
                self.write_run(root, backend)
            environment_path = root / "minio" / "environment.json"
            environment = json.loads(environment_path.read_text())
            environment["suite"]["catalog_relations"] = 1
            environment_path.write_text(json.dumps(environment))
            completed = subprocess.run(
                ["python3", str(SCRIPT), str(root)],
                check=False,
                text=True,
                capture_output=True,
            )

        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("minio used a different suite catalog_relations", completed.stderr)

    def test_full_matrix_includes_catalog_lookup_for_both_postgresql_controls(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            for backend in ("fixture", "minio", "seaweedfs"):
                self.write_run(root, backend, mode="full")
            completed = subprocess.run(
                ["python3", str(SCRIPT), str(root)],
                check=True,
                text=True,
                capture_output=True,
            )

        self.assertIn("| fixture | pos3ql | catalog lookup", completed.stdout)
        self.assertIn(
            "| minio | PostgreSQL 18 host available | catalog lookup",
            completed.stdout,
        )
        self.assertIn(
            "| seaweedfs | PostgreSQL 18 resource matched | catalog lookup",
            completed.stdout,
        )

    def test_deployment_matrix_pairs_commit_and_cold_start_with_warm_controls(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            for backend in ("fixture", "minio", "seaweedfs"):
                self.write_run(root, backend, mode="full", deployment=True)
            completed = subprocess.run(
                ["python3", str(SCRIPT), str(root)], check=True, text=True, capture_output=True
            )

        self.assertIn("| p50 ms | p99 ms |", completed.stdout)
        self.assertIn("| minio | pos3ql | cold-start scan", completed.stdout)
        self.assertIn("| seaweedfs | PostgreSQL 18 resource matched | update and commit", completed.stdout)
        self.assertIn("| 1.000 | 321.0 |", completed.stdout)

    def test_rejects_different_shared_capacities(self):
        for field in ("row_work_bytes", "table_metadata_bytes", "table_metadata_leases",
                      "statistics_bytes", "statistics_leases", "index_statistics_slots"):
            with self.subTest(field=field), tempfile.TemporaryDirectory() as temporary:
                directory = pathlib.Path(temporary)
                for backend in ["fixture", "minio", "seaweedfs"]:
                    self.write_run(directory, backend)
                environment = directory / "seaweedfs" / "environment.json"
                value = json.loads(environment.read_text())
                value["suite"][field] *= 2
                environment.write_text(json.dumps(value))
                completed = subprocess.run(["python3", str(SCRIPT), str(directory)], text=True, capture_output=True)
                self.assertNotEqual(completed.returncode, 0)
                self.assertIn(f"different suite {field}", completed.stderr)

    def test_rejects_shared_metadata_capacity_missing_from_every_backend(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = pathlib.Path(temporary)
            for backend in ("fixture", "minio", "seaweedfs"):
                self.write_run(directory, backend)
                environment = directory / backend / "environment.json"
                value = json.loads(environment.read_text())
                del value["suite"]["table_metadata_bytes"]
                environment.write_text(json.dumps(value))
            completed = subprocess.run(["python3", str(SCRIPT), str(directory)], text=True, capture_output=True)
            self.assertNotEqual(completed.returncode, 0)
            self.assertIn("missing suite table_metadata_bytes", completed.stderr)

    def test_rejects_old_environment_version_explicitly(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = pathlib.Path(temporary)
            for backend in ("fixture", "minio", "seaweedfs"):
                self.write_run(directory, backend)
                environment = directory / backend / "environment.json"
                value = json.loads(environment.read_text())
                value["schema_version"] = 1
                environment.write_text(json.dumps(value))
            completed = subprocess.run(["python3", str(SCRIPT), str(directory)], text=True, capture_output=True)
            self.assertNotEqual(completed.returncode, 0)
            self.assertIn("unsupported environment version; expected 2", completed.stderr)

    def test_rejects_unrecorded_statistics_capacities_even_when_all_profiles_match(self):
        for field in ("statistics_bytes", "statistics_leases", "index_statistics_slots"):
            with self.subTest(field=field), tempfile.TemporaryDirectory() as temporary:
                directory = pathlib.Path(temporary)
                for backend in ("fixture", "minio", "seaweedfs"):
                    self.write_run(directory, backend)
                    path = directory / backend / "environment.json"
                    environment = json.loads(path.read_text())
                    del environment["suite"][field]
                    path.write_text(json.dumps(environment))
                completed = subprocess.run(["python3", str(SCRIPT), str(directory)], text=True, capture_output=True)
                self.assertNotEqual(completed.returncode, 0)
                self.assertIn(f"missing suite {field}", completed.stderr)

    def test_rejects_invalid_statistics_capacity_without_coercing_profiles(self):
        for field, value in (
            ("statistics_bytes", 65),
            ("statistics_leases", 0),
            ("index_statistics_slots", -1),
            ("statistics_bytes", "1048576"),
            ("statistics_leases", 1024.0),
            ("index_statistics_slots", True),
            ("statistics_bytes", None),
        ):
            with self.subTest(field=field, value=value), tempfile.TemporaryDirectory() as temporary:
                directory = pathlib.Path(temporary)
                for backend in ("fixture", "minio", "seaweedfs"):
                    self.write_run(directory, backend)
                    path = directory / backend / "environment.json"
                    environment = json.loads(path.read_text())
                    environment["suite"][field] = value
                    path.write_text(json.dumps(environment))
                completed = subprocess.run(["python3", str(SCRIPT), str(directory)], text=True, capture_output=True)
                self.assertNotEqual(completed.returncode, 0)
                self.assertIn(f"suite {field} must be", completed.stderr)


if __name__ == "__main__":
    unittest.main()
