#!/usr/bin/env python3
"""Exercise Parcel against an isolated local S3-compatible test bucket.

Install moto[server] in a separate Python environment and run this script with its Python.
"""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
from urllib.request import urlopen, Request

import boto3
from moto.server import ThreadedMotoServer


def port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


@contextmanager
def parcel(binary, data, environment, scrub=False):
    bind = f"127.0.0.1:{port()}"
    url = f"http://{bind}"
    command = [binary, "serve", "--bind", bind, "--data", data]
    if scrub:
        command.append("--scrub")
    server = subprocess.Popen(command, env=environment)
    try:
        for _ in range(200):
            if server.poll() is not None:
                raise RuntimeError("Parcel exited during startup")
            try:
                with urlopen(f"{url}/api/health", timeout=1):
                    break
            except OSError:
                time.sleep(0.05)
        else:
            raise RuntimeError("Parcel did not start")
        yield url
    finally:
        server.terminate()
        server.wait(timeout=10)


def test(binary):
    moto = ThreadedMotoServer(ip_address="127.0.0.1", port=0, verbose=False)
    moto.start()
    try:
        host, endpoint_port = moto.get_host_and_port()
        endpoint = f"http://{host}:{endpoint_port}"
        s3 = boto3.client("s3", endpoint_url=endpoint, region_name="us-east-1",
                          aws_access_key_id="local-test", aws_secret_access_key="local-test")
        bucket = "parcel-smoke-test"
        s3.create_bucket(Bucket=bucket)
        env = os.environ | {
            "PARCEL_S3_ENDPOINT": endpoint, "PARCEL_S3_BUCKET": bucket,
            "PARCEL_S3_PREFIX": "integration", "PARCEL_S3_REGION": "us-east-1",
            "PARCEL_S3_ALLOW_HTTP": "true",
            "AWS_ACCESS_KEY_ID": "local-test", "AWS_SECRET_ACCESS_KEY": "local-test",
        }
        with tempfile.TemporaryDirectory(prefix="parcel-s3-") as scratch:
            root = Path(scratch)
            source = root / "source.bin"
            source.write_bytes(b"a" * (4 * 1024 * 1024) + b"coverage")
            state = root / "state.json"
            with parcel(binary, root / "data", env) as url:
                link = subprocess.check_output([binary, "upload", source, "--state", state, "--server", url], text=True).strip()
                token = link.rsplit("/", 1)[1]
                objects = s3.list_objects_v2(Bucket=bucket)["Contents"]
                assert len(objects) == 2
            with parcel(binary, root / "data", env, scrub=True) as url:
                download = f"{url}/api/shares/{token}/download"
                with urlopen(Request(download, headers={"Range": "bytes=-8"})) as response:
                    assert response.status == 206 and response.read() == b"coverage"
                output = root / "download.bin"
                Path(f"{output}.parcel-part").write_bytes(source.read_bytes()[:1024])
                with urlopen(Request(download, method="HEAD")) as response:
                    Path(f"{output}.parcel-etag").write_text(response.headers["ETag"])
                subprocess.run([binary, "download", f"{url}/s/{token}", "-o", output], check=True)
                assert output.read_bytes() == source.read_bytes()
                session = json.loads(state.read_text())
                deletion = Request(f"{url}/api/transfers/{session['id']}", method="DELETE",
                                   headers={"Authorization": f"Bearer {session['owner_token']}"})
                with urlopen(deletion) as response:
                    assert response.status == 204
            with parcel(binary, root / "data", env):
                assert s3.list_objects_v2(Bucket=bucket)["KeyCount"] == 0
    finally:
        moto.stop()


if __name__ == "__main__":
    import sys
    test(sys.argv[1] if len(sys.argv) > 1 else "./target/debug/parcel")
