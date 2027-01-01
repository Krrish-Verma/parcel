# Parcel benchmarks

Build the Rust release binary before measuring. The driver alternates fixed and adaptive client upload order, measures end-to-end wall time including file fingerprinting, and samples the server's resident memory every 10 ms using Linux `/proc`. It also kills the server after one acknowledged chunk, resumes the transfer, checks duplicate and accepted-byte counters, and compares the recipient download byte for byte.

```sh
cargo build --locked --release
python3 scripts/benchmark.py --mib 64 --trials 3
```

These measurements include a single server and one client on the same machine. Disk, filesystem, CPU limits, TLS, concurrent users, and proxy configuration all affect performance. The default run uses loopback without shaping. The benchmark writes a separate object for every trial. Plan for approximately `(2 × trials + 2) × file size` of free disk space. Use `--work-dir` to choose the filesystem under test.

## Network profiles

The optional Linux script applies `tc netem` to loopback inside a disposable network namespace. It requires unprivileged user namespaces and a kernel with `sch_netem` available. Delay and loss apply to outbound and return traffic. Values describe nominal conditions and approximate round-trip loss.

| Profile | Added RTT | Loss each way | Rate |
| --- | --- | --- | --- |
| lan | 1 ms | 0% | 1,000 Mbit/s |
| wifi | 25 ms | 0.05% | 100 Mbit/s |
| cellular | 80 ms | 0.5% | 20 Mbit/s |
| poor | 200 ms | 2.5% | 5 Mbit/s |
| satellite | 600 ms | 1% | 10 Mbit/s |

```sh
scripts/network-profile.sh cellular python3 scripts/benchmark.py --mib 16 --trials 3 --profile cellular
```

For transport comparison, upload a file behind the HTTPS edge and pass its share URL to the script below. It uses curl built with HTTP/2 and HTTP/3, reports the negotiated version from each request, and discards the downloaded body.

```sh
scripts/transport-benchmark.sh 'https://parcel.example/s/TOKEN'
```

## S3 smoke test

Run against a local Moto emulator with fake credentials.

```sh
python3 -m venv /path/to/parcel-test-env
/path/to/parcel-test-env/bin/pip install 'moto[server]>=5,<6'
/path/to/parcel-test-env/bin/python scripts/s3-smoke.py ./target/release/parcel
```

The smoke test covers persistence and scrub after restart, an S3-backed range response, CLI download resume, and object deletion after revocation.

## Measured loopback run

On a Linux 6.18.64 x86-64 Cloud workspace exposing three AMD EPYC 9V74 CPU threads, a release build transferred 64 MiB per trial with at most three concurrent PUTs. The filesystem was the workspace overlay. The figures are from three trials per strategy and represent a single client.

| Strategy | Median upload goodput | Highest sampled server RSS |
| --- | ---: | ---: |
| Fixed concurrency | 271.17 MiB/s | 16.07 MiB |
| Adaptive concurrency | 247.25 MiB/s | 17.18 MiB |

The process-kill trial recovered the first 4 MiB checkpoint, confirmed the remaining 60 MiB, and downloaded an exact match. No already-confirmed chunk reached the server after restart. Restart, upload, and verification together took 0.885 seconds. Fixed concurrency had higher median goodput in this loopback run. The run contains no lossy-network trials.

[Raw loopback measurements](benchmark-loopback.json)
