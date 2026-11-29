import json
import pathlib
import subprocess
import sys
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
TOOL = ROOT / "tools" / "benchmark-environment.py"


class BenchmarkEnvironmentTests(unittest.TestCase):
    def arguments(self, directory, independently_operated="1", tls="1", prefix="run-1"):
        binary = directory / "pos3ql"
        binary.write_bytes(b"benchmark binary")
        tls_ca = directory / "ca.pem"
        tls_ca.write_bytes(b"test trust root")
        return [
            sys.executable,
            str(TOOL),
            "--output",
            str(directory / "environment.json"),
            "--binary",
            str(binary),
            "--mode",
            "full",
            "--rows",
            "100",
            "--table-capacity",
            "512",
            "--row-overlay-slots", "512",
            "--row-work-bytes", "8388608",
            "--row-work-leases", "128",
            "--execution-control-bytes", "262144",
            "--execution-control-leases", "256",
            "--definition-image-slots", "256",
            "--table-metadata-bytes", "67108864",
            "--table-metadata-leases", "8192",
            "--checkpoint-manifest-bytes", "4194304",
            "--object-store-response-bytes", "4194304",
            "--statistics-bytes", "1048576",
            "--statistics-leases", "1024",
            "--index-statistics-slots", "4096",
            "--operations",
            "20",
            "--clients",
            "4",
            "--catalog-relations",
            "128",
            "--replicas",
            "2",
            "--replica-copy-reserve-bytes",
            "5242880",
            "--object-latency-ms",
            "0",
            "--object-latency-injected",
            "0",
            "--object-store-implementation",
            "qualified service version 1",
            "--object-store-backing",
            "provider-managed durable storage",
            "--object-store-independent-implementation",
            "1",
            "--object-store-independently-operated",
            independently_operated,
            "--object-store-request-metrics",
            "0",
            "--object-store-endpoint",
            "objects.example:443",
            "--object-store-bucket",
            "performance",
            "--object-store-prefix",
            prefix,
            "--object-store-region",
            "region-1",
            "--object-store-addressing",
            "virtual_hosted",
            "--object-store-tls",
            tls,
            "--object-store-tls-ca-file",
            str(tls_ca),
            "--hardware-description",
            "fixed host type",
            "--network-description",
            "same-region private network",
            "--cache-storage-description",
            "local NVMe",
            "--disk-cache-mib",
            "1024",
            "--timeout-seconds",
            "120",
        ]

    def test_records_external_service_and_host_provenance(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = pathlib.Path(temporary)
            subprocess.run(self.arguments(directory), cwd=ROOT, check=True)
            result = json.loads((directory / "environment.json").read_text())
            self.assertEqual(result["schema_version"], 2)
            self.assertEqual(result["suite"]["table_metadata_bytes"], 67108864)
            self.assertEqual(result["suite"]["table_metadata_leases"], 8192)
            self.assertEqual(
                {field: result["suite"][field] for field in
                 ("statistics_bytes", "statistics_leases", "index_statistics_slots")},
                {"statistics_bytes": 1048576, "statistics_leases": 1024,
                 "index_statistics_slots": 4096},
            )
            self.assertEqual({name: result["suite"][name] for name in ["row_overlay_slots", "row_work_bytes", "row_work_leases", "definition_image_slots"]}, {"row_overlay_slots": 512, "row_work_bytes": 8388608, "row_work_leases": 128, "definition_image_slots": 256})

        self.assertEqual(result["hardware_description"], "fixed host type")
        self.assertEqual(result["suite"]["catalog_relations"], 128)
        self.assertEqual(result["suite"]["checkpoint_manifest_bytes"], 4194304)
        self.assertEqual(result["suite"]["object_store_response_bytes"], 4194304)
        self.assertEqual(result["suite"]["replica_copy_reserve_bytes"], 5242880)
        self.assertEqual(result["suite"]["execution_control_bytes"], 262144)
        self.assertEqual(result["suite"]["execution_control_leases"], 256)
        self.assertEqual(result["suite"]["cache_storage_description"], "local NVMe")
        store = result["pos3ql_object_store"]
        self.assertTrue(store["independently_operated"])
        self.assertTrue(store["tls"])
        self.assertEqual(store["endpoint"], "objects.example:443")
        self.assertEqual(store["prefix"], "run-1")
        self.assertEqual(
            store["tls_ca_sha256"],
            "58d2cc8bcded4f950c7ff22643544f2e8a92cf6c454858caf0e52b316054303f",
        )
        self.assertEqual(store["network_description"], "same-region private network")

    def test_statistics_capacities_are_required_explicit_inputs(self):
        for option in ("--statistics-bytes", "--statistics-leases", "--index-statistics-slots"):
            with self.subTest(option=option), tempfile.TemporaryDirectory() as temporary:
                arguments = self.arguments(pathlib.Path(temporary))
                index = arguments.index(option)
                del arguments[index:index + 2]
                completed = subprocess.run(arguments, text=True, capture_output=True)
                self.assertNotEqual(completed.returncode, 0)
                self.assertIn(f"required: {option}", completed.stderr)

    def test_rejects_invalid_statistics_capacities(self):
        for option, value, message in (
            ("--statistics-bytes", "0", "shared capacities must be positive"),
            ("--statistics-leases", "0", "shared capacities must be positive"),
            ("--index-statistics-slots", "-1", "shared capacities must be positive"),
            ("--statistics-bytes", "65", "statistics-bytes must be multiples of 64"),
        ):
            with self.subTest(option=option, value=value), tempfile.TemporaryDirectory() as temporary:
                arguments = self.arguments(pathlib.Path(temporary))
                arguments[arguments.index(option) + 1] = value
                completed = subprocess.run(arguments, text=True, capture_output=True)
                self.assertNotEqual(completed.returncode, 0)
                self.assertIn(message, completed.stderr)

    def test_rejects_response_capacity_that_cannot_read_its_checkpoint(self):
        with tempfile.TemporaryDirectory() as temporary:
            arguments = self.arguments(pathlib.Path(temporary))
            arguments[arguments.index("--object-store-response-bytes") + 1] = "524288"
            completed = subprocess.run(arguments, text=True, capture_output=True)

        self.assertEqual(completed.returncode, 2)
        self.assertIn("response capacity must cover", completed.stderr)

    def test_rejects_plaintext_independently_operated_service(self):
        with tempfile.TemporaryDirectory() as temporary:
            completed = subprocess.run(
                self.arguments(pathlib.Path(temporary), tls="0"),
                cwd=ROOT,
                text=True,
                capture_output=True,
            )

        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("must use TLS", completed.stderr)

    def test_rejects_shared_prefix_for_independently_operated_service(self):
        with tempfile.TemporaryDirectory() as temporary:
            completed = subprocess.run(
                self.arguments(pathlib.Path(temporary), prefix=""),
                cwd=ROOT,
                text=True,
                capture_output=True,
            )

        self.assertNotEqual(completed.returncode, 0)
        self.assertIn("requires an isolated prefix", completed.stderr)


if __name__ == "__main__":
    unittest.main()
