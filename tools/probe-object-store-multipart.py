#!/usr/bin/env python3
"""Qualify multipart publication and compare two bounded transfer paths."""

import argparse
import concurrent.futures
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
from typing import NamedTuple
import urllib.parse
import uuid
import xml.etree.ElementTree as ET


PART_BYTES = 5 * 1024 * 1024
STATUS_HEADER = "x-amz-multipart-upload-status"
ENV = "POS3QL_OBJECT_STORE_"
INVALID_PART_ERRORS = ("InvalidPart", "InvalidPartOrder")


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def config_line(name, value):
    require("\r" not in value and "\n" not in value, f"invalid curl {name}")
    return name + " = " + json.dumps(value, ensure_ascii=False) + "\n"


def element_name(element):
    return element.tag.rsplit("}", 1)[-1]


class Response(NamedTuple):
    status: int
    headers: dict
    body: bytes


class PublicationCandidate(NamedTuple):
    key: str
    etag: str
    payload: bytes
    record: Path


class Probe:
    def __init__(self, directory):
        self.directory = Path(directory)
        endpoint = os.environ[ENV + "ENDPOINT"]
        bucket = os.environ[ENV + "BUCKET"]
        require(bucket and bucket not in (".", ".."), "invalid bucket path segment")
        region = os.environ[ENV + "REGION"]
        scheme = {"on": "https", "off": "http"}[os.environ[ENV + "TLS"]]
        parsed = urllib.parse.urlsplit(f"{scheme}://{endpoint}")
        require(
            parsed.hostname
            and not (parsed.username or parsed.path or parsed.query or parsed.fragment),
            "endpoint must be a hostname with an optional port",
        )
        self.base = {
            "path": f"{scheme}://{endpoint}/{urllib.parse.quote(bucket, safe='')}",
            "virtual_hosted": f"{scheme}://{bucket}.{endpoint}",
        }[os.environ.get(ENV + "ADDRESSING", "path")]
        access_key = os.environ[ENV + "ACCESS_KEY"]
        secret_key = os.environ[ENV + "SECRET_KEY"]
        self.curl_config = config_line("aws-sigv4", f"aws:amz:{region}:s3")
        # Keep test or temporary credentials out of argv and request logs.
        self.curl_config += config_line("user", f"{access_key}:{secret_key}")
        if token := os.environ.get(ENV + "SESSION_TOKEN"):
            self.curl_config += config_line("header", f"x-amz-security-token: {token}")
        if ca := os.environ.get(ENV + "TLS_CA_FILE"):
            self.curl_config += config_line("cacert", ca)
        self.prefix = "pos3ql-multipart-" + uuid.uuid4().hex
        self.keys = set()
        self.uploads = set()
        self.started_keys = set()
        self.initiations = 0

    def request(
        self,
        method,
        key,
        *,
        query=None,
        headers=(),
        data=None,
        expected=(200,),
        discard_receipt=False,
    ):
        url = self.base
        if key is not None:
            url += "/" + urllib.parse.quote(self.prefix + "/" + key, safe="/")
        if query:
            url += "?" + urllib.parse.urlencode(query, quote_via=urllib.parse.quote)
        with tempfile.TemporaryDirectory(dir=self.directory) as output:
            header_file = Path(output) / "headers"
            body_file = Path(output) / "body"
            command = [
                "curl",
                "--disable",
                "--config",
                "-",
                "--silent",
                "--show-error",
                "--globoff",
                "--proto",
                "=http,https",
                "--max-time",
                "30",
                "--max-filesize",
                str(2 * PART_BYTES),
                "--request",
                method,
                "--dump-header",
                str(header_file),
                "--output",
                str(body_file),
                "--write-out",
                "%{http_code}",
            ]
            for header in headers:
                command.extend(("--header", header))
            if data is not None:
                command.extend(("--data-binary", "@" + str(data)))
            result = subprocess.run(
                [*command, url],
                input=self.curl_config,
                text=True,
                stdout=subprocess.PIPE,
                check=True,
            )
            if discard_receipt:
                # The request ran to completion, but the caller has no HTTP receipt.
                return None
            status = int(result.stdout)
            body = body_file.read_bytes()
            require(
                status in expected,
                f"{method} {key} returned HTTP {status}, expected {expected}: {body[:300]!r}",
            )
            response_headers = {}
            for line in header_file.read_text(encoding="iso-8859-1").splitlines():
                if line.startswith("HTTP/"):
                    response_headers.clear()
                elif ":" in line:
                    name, value = line.split(":", 1)
                    response_headers[name.lower()] = value.strip()
            return Response(status, response_headers, body)

    def begin(self, key, *, discard_receipt=False):
        self.keys.add(key)
        self.started_keys.add(key)
        self.initiations += 1
        receipt = self.request(
            "POST", key, query={"uploads": ""}, discard_receipt=discard_receipt
        )
        if receipt is None:
            return None
        response = ET.fromstring(receipt.body)
        upload_id = response.findtext("{*}UploadId")
        require(
            element_name(response) == "InitiateMultipartUploadResult" and upload_id,
            f"invalid multipart initiation for {key}",
        )
        self.uploads.add((key, upload_id))
        return upload_id

    def put(self, key, data, upload_id=None, number=None):
        if upload_id is None:
            self.keys.add(key)
            receipt = self.request("PUT", key, headers=("If-None-Match: *",), data=data)
        else:
            receipt = self.request(
                "PUT",
                key,
                query={"partNumber": number, "uploadId": upload_id},
                data=data,
            )
        etag = receipt.headers.get("etag", "")
        require(
            etag.startswith('"') and etag.endswith('"'),
            f"missing quoted ETag for {key}",
        )
        return etag

    def get_part(self, key, upload_id, number, etag, expected_body, state, span=None):
        receipt = self.request(
            "GET",
            key,
            query={"part": "", "partNumber": number, "uploadId": upload_id},
            headers=() if span is None else (f"Range: bytes={span[0]}-{span[1]}",),
            expected=(200,) if span is None else (206,),
        )
        require(
            receipt.headers.get(STATUS_HEADER) == state,
            f"{key} part {number} should be {state}",
        )
        observed_etag = receipt.headers.get("etag", "")
        require(
            observed_etag.startswith('"') and observed_etag.endswith('"'),
            f"{key} part {number} returned no quoted ETag",
        )
        require(
            etag is None or observed_etag == etag,
            f"{key} part {number} returned {observed_etag}, expected {etag}",
        )
        if span is not None:
            start, end = span
            require(
                receipt.headers.get("content-range")
                == f"bytes {start}-{end}/{len(expected_body)}",
                f"{key} part {number} returned the wrong Content-Range",
            )
            expected_body = expected_body[start : end + 1]
        require(
            receipt.body == expected_body,
            f"{key} part {number} returned the wrong bytes",
        )
        return time.perf_counter(), observed_etag

    def complete(
        self, key, upload_id, etags, *, expected_errors=(), discard_receipt=False
    ):
        root = ET.Element("CompleteMultipartUpload")
        for number, etag in enumerate(etags, 1):
            part = ET.SubElement(root, "Part")
            ET.SubElement(part, "PartNumber").text = str(number)
            ET.SubElement(part, "ETag").text = etag
        manifest = self.directory / "complete.xml"
        manifest.write_bytes(ET.tostring(root))
        receipt = self.request(
            "POST",
            key,
            query={"uploadId": upload_id},
            headers=("Content-Type: application/xml", "If-None-Match: *"),
            data=manifest,
            expected=(200, 400, 412) if expected_errors else (200,),
            discard_receipt=discard_receipt,
        )
        if receipt is None:
            return
        response = ET.fromstring(receipt.body)
        if expected_errors and element_name(response) == "Error":
            error = response.findtext("{*}Code")
            require(
                error in expected_errors,
                f"unexpected completion error for {key}: {receipt.body[:300]!r}",
            )
            return error
        # S3 can report XML Error after sending HTTP 200 on this operation.
        require(
            element_name(response) == "CompleteMultipartUploadResult",
            f"could not complete {key}: {receipt.body[:300]!r}",
        )
        self.uploads.remove((key, upload_id))

    def recover_completed(self, key, upload_id, expected_bytes):
        receipt = self.request("GET", key, expected=(200, 404))
        if receipt.status == 404:
            return None
        require(
            receipt.body == expected_bytes, f"{key} recovered the wrong completed bytes"
        )
        etag = receipt.headers.get("etag", "")
        require(
            etag.startswith('"') and etag.endswith('"'),
            f"missing completed ETag for {key}",
        )
        self.uploads.remove((key, upload_id))
        return etag

    def abort(self, key, upload_id):
        self.request("DELETE", key, query={"uploadId": upload_id}, expected=(204,))
        self.uploads.remove((key, upload_id))

    def list_owned_uploads(self):
        prefix = self.prefix + "/"
        query = {"uploads": "", "prefix": prefix, "max-uploads": 1}
        uploads = set()
        for _ in range(self.initiations + 1):
            receipt = self.request("GET", None, query=query)
            result = ET.fromstring(receipt.body)
            truncated = result.findtext("{*}IsTruncated")
            entries = result.findall("{*}Upload")
            require(
                element_name(result) == "ListMultipartUploadsResult"
                and truncated in ("true", "false")
                and len(entries) <= 1,
                "invalid page of multipart uploads",
            )
            for entry in entries:
                full_key = entry.findtext("{*}Key") or ""
                upload_id = entry.findtext("{*}UploadId")
                key = full_key.removeprefix(prefix)
                require(
                    full_key.startswith(prefix)
                    and key in self.started_keys
                    and upload_id,
                    f"multipart listing escaped this run's initiated keys: {full_key!r}",
                )
                require(
                    (key, upload_id) not in uploads,
                    "multipart listing repeated an upload",
                )
                uploads.add((key, upload_id))
                require(
                    len(uploads) <= self.initiations,
                    "multipart listing returned more uploads than the probe attempted",
                )
            if truncated == "false":
                return uploads
            marker = (
                result.findtext("{*}NextKeyMarker"),
                result.findtext("{*}NextUploadIdMarker"),
            )
            require(
                len(entries) == 1 and marker == (full_key, upload_id),
                "multipart listing did not advance to the last upload",
            )
            query["key-marker"], query["upload-id-marker"] = marker
        raise RuntimeError(
            "multipart listing exceeded the number of attempted initiations"
        )

    def cleanup(self):
        errors = []
        owned_uploads = self.uploads.copy()
        try:
            owned_uploads.update(self.list_owned_uploads())
        except (RuntimeError, subprocess.SubprocessError, ET.ParseError) as error:
            errors.append(str(error))
        for key, upload_id in sorted(owned_uploads):
            try:
                self.request(
                    "DELETE", key, query={"uploadId": upload_id}, expected=(204, 404)
                )
            except (RuntimeError, subprocess.SubprocessError) as error:
                errors.append(str(error))
        for key in sorted(self.keys):
            try:
                self.request("DELETE", key, expected=(204, 404))
            except (RuntimeError, subprocess.SubprocessError) as error:
                errors.append(str(error))
        require(not errors, f"cleanup failed under {self.prefix}: {'; '.join(errors)}")

    def check_empty_prefix(self):
        prefix = self.prefix + "/"
        for query, root, entry in (
            (
                {"list-type": 2, "prefix": prefix, "max-keys": 1},
                "ListBucketResult",
                "Contents",
            ),
            (
                {"uploads": "", "prefix": prefix, "max-uploads": 1},
                "ListMultipartUploadsResult",
                "Upload",
            ),
        ):
            receipt = self.request("GET", None, query=query)
            result = ET.fromstring(receipt.body)
            require(
                element_name(result) == root
                and result.findtext("{*}IsTruncated") == "false"
                and result.find("{*}" + entry) is None,
                f"cleanup left {entry} under {prefix}: {receipt.body[:300]!r}",
            )


def qualify(probe, files, bodies):
    key = "replace"
    upload_id = probe.begin(key)
    original = probe.put(key, files[0], upload_id, 1)
    probe.request(
        "GET",
        key,
        query={"part": "", "partNumber": 2, "uploadId": upload_id},
        expected=(404,),
    )
    probe.request(
        "PUT",
        key,
        query={"partNumber": 0, "uploadId": upload_id},
        data=files[1],
        expected=(400,),
    )
    probe.get_part(key, upload_id, 1, original, bodies[0], "IN_PROGRESS", span=(8, 23))
    replacement = probe.put(key, files[1], upload_id, 1)
    require(replacement != original, "a different part must have a different ETag")
    probe.get_part(key, upload_id, 1, replacement, bodies[1], "IN_PROGRESS")
    missing_etag = '"00000000000000000000000000000000"'
    require(
        missing_etag not in (original, replacement), "unexpected fixture ETag collision"
    )
    missing_error = probe.complete(
        key, upload_id, (missing_etag,), expected_errors=INVALID_PART_ERRORS
    )
    require(missing_error, "completion accepted an ETag that was never uploaded")
    probe.request("GET", key, expected=(404,))

    replaced_error = probe.complete(
        key, upload_id, (original,), expected_errors=INVALID_PART_ERRORS
    )
    if replaced_error:
        probe.request("GET", key, expected=(404,))
        selected_etag, selected_body = replacement, bodies[1]
        probe.complete(key, upload_id, (selected_etag,))
    else:
        # An endpoint may still retain the earlier part and select it by ETag.
        selected_etag, selected_body = original, bodies[0]
    _, completed_etag = probe.get_part(
        key, upload_id, 1, None, selected_body, "COMPLETED"
    )
    read_object(probe, key, selected_body)

    key = "abort"
    upload_id = probe.begin(key)
    probe.put(key, files[0], upload_id, 1)
    probe.abort(key, upload_id)
    probe.request(
        "GET",
        key,
        query={"part": "", "partNumber": 1, "uploadId": upload_id},
        expected=(404,),
    )
    probe.request("GET", key, expected=(404,))
    return {
        "unknown_etag_error": missing_error,
        "replaced_etag_completion": replaced_error or "selected_earlier_part",
        "completed_part_etag_matches_upload": completed_etag == selected_etag,
    }


def read_object(probe, key, expected_body):
    receipt = probe.request("GET", key)
    require(receipt.body == expected_body, f"{key} returned the wrong bytes")
    return time.perf_counter()


def qualify_immutable_completion(probe, files, bodies):
    key = "guarded-object"
    original_etag = probe.put(key, files[0])
    upload_id = probe.begin(key)
    part_etag = probe.put(key, files[1], upload_id, 1)
    error = probe.complete(
        key, upload_id, (part_etag,), expected_errors=("PreconditionFailed",)
    )
    require(
        error == "PreconditionFailed",
        "multipart completion replaced a create-only object",
    )
    receipt = probe.request("GET", key)
    require(
        receipt.headers.get("etag") == original_etag and receipt.body == bodies[0],
        "failed conditional completion changed the existing object",
    )
    return error


def qualify_unreceipted_uploads(probe, files, bodies):
    key = "orphan"
    probe.begin(key, discard_receipt=True)
    probe.begin(key, discard_receipt=True)
    uploads = sorted(
        upload_id
        for listed_key, upload_id in probe.list_owned_uploads()
        if listed_key == key
    )
    require(
        len(uploads) == 2, "listing lost an upload with a discarded initiation receipt"
    )
    for upload_id in uploads:
        etag = probe.put(key, files[0], upload_id, 1)
        probe.get_part(key, upload_id, 1, etag, bodies[0], "IN_PROGRESS", span=(8, 23))
    return len(uploads)


def qualify_completion_recovery(probe, files, bodies):
    key = "recover"
    head = "recovered-head"
    upload_id = probe.begin(key)
    etags = tuple(
        probe.put(key, file, upload_id, number) for number, file in enumerate(files, 1)
    )
    expected_bytes = bodies[0] + bodies[1]

    # A missing receipt is also possible when the completion was never sent.
    require(
        probe.recover_completed(key, upload_id, expected_bytes) is None,
        "an open upload was treated as a completed object",
    )
    probe.request("GET", head, expected=(404,))

    probe.complete(key, upload_id, etags, discard_receipt=True)
    etag = probe.recover_completed(key, upload_id, expected_bytes)
    require(
        etag is not None, "completion with a discarded receipt could not be recovered"
    )
    probe.get_part(key, upload_id, 2, None, bodies[1], "COMPLETED", span=(8, 23))

    record = write_publication_record(probe, key, etag)
    previous_head_etag = probe.put(head, record)
    read_object(probe, head, record.read_bytes())
    return head, previous_head_etag


def write_publication_record(probe, key, etag):
    record = probe.directory / f"head-{key}.json"
    record.write_text(json.dumps({"key": f"{probe.prefix}/{key}", "etag": etag}) + "\n")
    return record


def qualify_publication_race(probe, files, bodies, head, previous_head_etag):
    candidates = []
    for number, (file, payload) in enumerate(zip(files, bodies, strict=True), 1):
        key = f"candidate-{number}"
        upload_id = probe.begin(key)
        part_etag = probe.put(key, file, upload_id, 1)
        probe.complete(key, upload_id, (part_etag,))
        completed = probe.request("GET", key)
        etag = completed.headers.get("etag", "")
        require(
            completed.body == payload and etag.startswith('"') and etag.endswith('"'),
            f"{key} must be complete before publishing",
        )
        candidates.append(
            PublicationCandidate(
                key, etag, payload, write_publication_record(probe, key, etag)
            )
        )

    condition = (f"If-Match: {previous_head_etag}",)
    start = threading.Barrier(len(candidates), timeout=10)

    def publish(candidate):
        start.wait()
        return probe.request(
            "PUT", head, headers=condition, data=candidate.record, expected=(200, 412)
        )

    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as writers:
        responses = list(writers.map(publish, candidates))

    statuses = [response.status for response in responses]
    require(sorted(statuses) == [200, 412], f"expected one head update, got {statuses}")
    winner = candidates[statuses.index(200)]
    loser = candidates[statuses.index(412)]
    published = probe.request("GET", head)
    new_etag = responses[statuses.index(200)].headers.get("etag", "")
    require(
        new_etag
        and new_etag != previous_head_etag
        and published.headers.get("etag") == new_etag
        and published.body == winner.record.read_bytes(),
        "a fresh reader did not see the winning publication",
    )

    probe.request("DELETE", loser.key, expected=(204,))
    probe.request("GET", loser.key, expected=(404,))
    probe.request("PUT", head, headers=condition, data=loser.record, expected=(412,))
    retained = probe.request("GET", head)
    require(
        retained.headers.get("etag") == new_etag and retained.body == published.body,
        "a stale publication changed the winning head",
    )
    payload = probe.request("GET", winner.key, headers=(f"If-Match: {winner.etag}",))
    require(
        payload.body == winner.payload,
        "losing cleanup removed or changed the winning data",
    )


def compare(probe, files, bodies, trials):
    def completed_objects(reader, key):
        first_key, second_key = f"{key}-1", f"{key}-2"
        probe.put(first_key, files[0])
        first = reader.submit(read_object, probe, first_key, bodies[0])
        probe.put(second_key, files[1])
        first_verified = first.result()
        return first_verified, read_object(probe, second_key, bodies[1]), 4

    def multipart(reader, key):
        upload_id = probe.begin(key)
        first_etag = probe.put(key, files[0], upload_id, 1)
        first = reader.submit(
            probe.get_part, key, upload_id, 1, first_etag, bodies[0], "IN_PROGRESS"
        )
        second_etag = probe.put(key, files[1], upload_id, 2)
        first_verified, _ = first.result()
        probe.get_part(key, upload_id, 2, second_etag, bodies[1], "IN_PROGRESS")
        probe.complete(key, upload_id, (first_etag, second_etag))
        return first_verified, read_object(probe, key, bodies[0] + bodies[1]), 7

    paths = (("completed_objects", completed_objects), ("multipart", multipart))
    results = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as reader:
        for trial in range(1, trials + 1):
            ordered = paths if trial % 2 else paths[::-1]
            measurements = {}
            for name, run in ordered:
                started = time.perf_counter()
                first, end, requests = run(reader, f"trial-{trial}/{name}")
                measurements[name] = {
                    "first_verified_ms": round((first - started) * 1000, 3),
                    "all_verified_ms": round((end - started) * 1000, 3),
                    "requests": requests,
                }
            results.append({"order": [name for name, _ in ordered], **measurements})
    return {"part_bytes": PART_BYTES, "trials": results}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trials", type=int, choices=range(1, 9), default=1)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="pos3ql-multipart-") as directory:
        probe = Probe(directory)
        print(f"Testing isolated prefix {probe.prefix}", file=sys.stderr, flush=True)
        patterns = (bytes(range(251)), bytes(range(250, -1, -1)))
        bodies = tuple(
            (pattern * (PART_BYTES // len(pattern) + 1))[:PART_BYTES]
            for pattern in patterns
        )
        files = [Path(directory) / f"part-{number}" for number in (1, 2)]
        for path, body in zip(files, bodies, strict=True):
            path.write_bytes(body)
        try:
            qualification = qualify(probe, files, bodies)
            head, previous_head_etag = qualify_completion_recovery(probe, files, bodies)
            qualify_publication_race(probe, files, bodies, head, previous_head_etag)
            qualification["immutable_completion_conflict"] = (
                qualify_immutable_completion(probe, files, bodies)
            )
            qualification["uploads_recovered_without_receipt"] = (
                qualify_unreceipted_uploads(probe, files, bodies)
            )
            measurements = compare(probe, files, bodies, args.trials)
        finally:
            probe.cleanup()
        probe.check_empty_prefix()
        qualification["recovered_completion_before_publication"] = True
        qualification["one_winning_publication_after_loser_cleanup"] = True
        qualification["cleanup_verified_empty"] = True
        print(json.dumps({"qualification": qualification, **measurements}, indent=2))


if __name__ == "__main__":
    main()
