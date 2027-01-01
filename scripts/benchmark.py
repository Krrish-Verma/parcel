#!/usr/bin/env python3
"""Measure local uploads and simulate a process crash after one durable checkpoint."""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request

MIB = 1024 * 1024
CHUNK = 4 * MIB


def request(url, method="GET", payload=None, headers=None):
    return urllib.request.urlopen(
        urllib.request.Request(url, method=method, data=payload, headers=headers or {}),
        timeout=180,
    )


@contextmanager
def server(binary, base, data, scrub=False):
    address = base.removeprefix("http://")
    command = [binary, "serve", "--bind", address, "--data", data]
    if scrub:
        command += ["--scrub"]
    process = subprocess.Popen(command, stdout=subprocess.DEVNULL)
    try:
        for _ in range(200):
            if process.poll() is not None:
                raise RuntimeError("Parcel exited before becoming healthy")
            try:
                with request(f"{base}/api/health"):
                    break
            except OSError:
                time.sleep(0.05)
        else:
            raise RuntimeError("Parcel did not become healthy")
        yield process
    finally:
        if process.poll() is None:
            process.terminate()
        process.wait(timeout=10)


def rss_kib(pid):
    status = Path(f"/proc/{pid}/status")
    try:
        match = re.search(r"^VmRSS:\s+(\d+)", status.read_text(), re.M)
        return int(match[1]) if match else 0
    except FileNotFoundError:
        return 0


def upload(binary, base, source, state, adaptive, parallel):
    command = [binary, "upload", source, "--server", base, "--state", state,
               "--parallel", str(parallel)]
    if adaptive:
        command += ["--adaptive"]
    result = subprocess.run(command, check=True, capture_output=True, text=True)
    return result.stdout.strip()


def benchmark(args):
    with tempfile.TemporaryDirectory(prefix="parcel-benchmark-", dir=args.work_dir) as temp:
        root = Path(temp)
        source = root / "parcel-test.bin"
        size = args.mib * MIB
        with source.open("wb") as file:
            block = b"Parcel benchmark fixture\n" * (MIB // 25 + 1)
            for _ in range(args.mib):
                file.write(block[:MIB])
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            base = f"http://127.0.0.1:{sock.getsockname()[1]}"
        data = root / "data"
        results = []
        with server(args.binary, base, data) as process:
            for trial in range(args.trials):
                # Alternate order to reduce filesystem cache and warm-up bias.
                for adaptive in (False, True) if trial % 2 == 0 else (True, False):
                    state = root / f"trial-{trial}-{adaptive}.json"
                    halt = threading.Event()
                    samples = []

                    def sample():
                        while not halt.is_set():
                            samples.append(rss_kib(process.pid))
                            halt.wait(0.01)

                    thread = threading.Thread(target=sample)
                    thread.start()
                    start = time.monotonic()
                    try:
                        upload(args.binary, base, source, state, adaptive, args.parallel)
                        elapsed = time.monotonic() - start
                    finally:
                        halt.set()
                        thread.join()
                    results.append({
                        "trial": trial + 1, "strategy": "adaptive" if adaptive else "fixed",
                        "seconds": round(elapsed, 3), "mib_per_second": round(args.mib / elapsed, 2),
                        "peak_rss_mib": round(max(samples, default=0) / 1024, 2),
                    })

            hashes = []
            with source.open("rb") as file:
                while chunk := file.read(CHUNK):
                    hashes.append(hashlib.sha256(chunk).hexdigest())
            manifest = {"filename": source.name, "size": size, "hashes": hashes, "hours": 1}
            with request(f"{base}/api/transfers", "POST", json.dumps(manifest).encode(),
                         {"Content-Type": "application/json"}) as response:
                created = json.load(response)
            transfer = f"{base}/api/transfers/{created['id']}"
            headers = {"Authorization": f"Bearer {created['owner_token']}"}
            with source.open("rb") as file, request(f"{transfer}/chunks/0", "PUT", file.read(CHUNK), headers):
                pass
            process.kill()
            process.wait(timeout=10)

        start = time.monotonic()
        with server(args.binary, base, data):
            with request(transfer, headers=headers) as response:
                checkpoint = json.load(response)
            assert checkpoint["confirmed"] == [0]
            state_path = root / "crash.json"
            state_path.write_text(json.dumps({
                "server": base + "/", "id": created["id"],
                "content_id": created["content_id"], "owner_token": created["owner_token"],
            }))
            link = upload(args.binary, base, source, state_path, False, args.parallel)
            with request(f"{base}/api/metrics") as response:
                metrics = response.read().decode()
            sent_after_restart = int(re.search(r"^parcel_upload_confirmed_bytes_total (\d+)", metrics, re.M)[1])
            duplicates = int(re.search(r"^parcel_upload_duplicate_chunks_total (\d+)", metrics, re.M)[1])
            assert sent_after_restart == size - CHUNK and duplicates == 0
            with request(f"{base}/api/shares/{link.rsplit('/', 1)[1]}/download") as response:
                with source.open("rb") as expected:
                    size_checked = 0
                    while actual := response.read(MIB):
                        assert actual == expected.read(len(actual))
                        size_checked += len(actual)
                    assert size_checked == size and not expected.read(1)
        return {
            "kernel": platform.release(), "machine": platform.machine(),
            "cpu_threads_visible": os.cpu_count(), "profile": args.profile,
            "file_mib": args.mib, "parallel_limit": args.parallel, "trials": results,
            "crash": {"confirmed_bytes_recovered": checkpoint["confirmed_bytes"],
                      "new_bytes_confirmed_after_restart": sent_after_restart,
                      "retransmitted_confirmed_chunks": duplicates,
                      "download_matches_source": True,
                      "restart_resume_and_verify_seconds": round(time.monotonic() - start, 3)},
        }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="./target/release/parcel")
    parser.add_argument("--mib", type=int, default=64)
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--parallel", type=int, default=3)
    parser.add_argument("--profile", default="loopback")
    parser.add_argument("--work-dir", default=".")
    args = parser.parse_args()
    if args.mib <= 4 or args.trials <= 0 or not 1 <= args.parallel <= 16:
        parser.error("Use more than 4 MiB, at least one trial, and a parallel limit of 1–16")
    print(json.dumps(benchmark(args), indent=2))
