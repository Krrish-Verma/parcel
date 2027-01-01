<div align="center">
  <img src="assets/parcel-hero.svg" alt="Parcel — resumable file sharing" width="100%" />
  <h3>Send a large file through a link.<br />Pick up exactly where you left off.</h3>
  <p>Self-hosted file transfers for interrupted connections and files too large to start over.</p>
</div>

## Run Parcel

```sh
docker compose up --build
```

Open [http://localhost:3000](http://localhost:3000). Choose one file and an expiration, then start the upload. If the browser closes, reopen Parcel on the same browser profile, select the saved transfer, and reselect the original file. Parcel verifies the file and uploads the missing chunks. Recipients can download through an expiring link without an account.

For a native build, use Rust 1.96+, Node.js 22.12+ or 24, and Python 3.10+ for the test scripts.

```sh
npm --prefix frontend ci
npm --prefix frontend run build
cargo run --locked -- serve
```

For frontend development, keep the Rust server running and start `npm --prefix frontend run dev`. The Vite server proxies the API to Parcel.

### CLI

```sh
cargo build --locked --release
./target/release/parcel upload ./archive.tar --hours 24 --adaptive
./target/release/parcel download 'https://parcel.example/s/TOKEN' --output ./archive-copy.tar
```

An interrupted upload can resume by rerunning the same command. The CLI stores the owner capability in a sidecar, or at the path given by `--state`. Downloads save a partial file and resume with a byte range and ETag. The CLI verifies the complete file against the manifest ID before publishing the output file.

## How it works

- **Durable checkpoints.** Rust, Tokio, Axum, and SQLite track verified 4 MiB chunks. A successful PUT acknowledges persisted data. Concurrent retries are idempotent.
- **Bounded transfers.** Uploads stream through a digest into staging. Downloads stream through bounded reads and support HTTP byte ranges. Requests share configurable concurrency limits, storage quotas, and a token bucket for transfer creation.
- **Browser recovery.** A Web Worker hashes the selected file. IndexedDB stores sender state and Web Locks coordinate transfer work across tabs where available. Upload concurrency adapts between one and three chunks.
- **Capability links.** The sender can revoke, rotate, or delete a link. Owner tokens use the Authorization header. Recipient responses are served as attachments and excluded from shared caches.

[Read the protocol and recovery model](docs/protocol.md).

## Deployment

The default Compose service binds to localhost and keeps state on one volume. The service exposes the following settings as environment variables or equivalent flags.

| Setting | Default |
| --- | --- |
| `PARCEL_MAX_FILE` | 16 GiB in bytes |
| `PARCEL_QUOTA` | 64 GiB in bytes |
| `PARCEL_MAX_TRANSFERS` | 1,024 |
| `PARCEL_CONCURRENCY` | 16 uploads and 16 downloads |
| `PARCEL_CREATES_PER_MINUTE` | 60, with a burst up to that value |
| `PARCEL_SCRUB_ON_START` | Disabled. Set to `true` to verify persisted chunk digests on startup. |

### HTTPS and HTTP/3

Point a DNS name at the host and allow incoming TCP 80, TCP 443, and UDP 443. The Caddy edge negotiates HTTP/1.1, HTTP/2, and QUIC/HTTP/3 and proxies to the Rust origin.

```sh
PARCEL_DOMAIN=parcel.example.com docker compose -f compose.yaml -f compose.edge.yaml up --build
```

### Cloudflare R2 or another S3-compatible store

Create a private bucket. Configure an endpoint, a deployment-specific prefix, a bucket name, and credentials scoped to list, read, write and delete objects for that deployment. For R2, use `https://<ACCOUNT_ID>.r2.cloudflarestorage.com` and region `auto`. Supply `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` through your deployment secret store or local environment.

```sh
export PARCEL_S3_BUCKET=parcel
export PARCEL_S3_ENDPOINT=https://ACCOUNT_ID.r2.cloudflarestorage.com
export PARCEL_S3_PREFIX=parcel-prod
docker compose -f compose.yaml -f compose.s3.yaml up --build
```

SQLite and upload staging still need the local volume. Use a fresh data directory for a change of backend, bucket, endpoint, or prefix.

### Prometheus

```sh
docker compose -f compose.yaml -f compose.metrics.yaml up --build
```

Prometheus listens on localhost port 9090. Query `rate(parcel_upload_confirmed_bytes_total[5m])` and `rate(parcel_download_streamed_bytes_total[5m])` for throughput. Duplicate and rejected chunk counters help diagnose retries. Caddy keeps `/api/metrics` off the public edge. Add `--profile dashboard` before `up` for the Grafana dashboard at `http://localhost:3001`. Set `PARCEL_GRAFANA_PASSWORD` before the first launch to set the `admin` password. The fallback password for local testing is `parcel-local`.

## Verify

```sh
cargo test --locked
npm --prefix frontend test
cargo build --locked
npm --prefix frontend exec -- playwright install chromium
npm --prefix frontend run test:e2e
```

The Rust tests cover concurrent duplicate PUTs, a killed process, orphan cleanup, same-length corruption during a scrub, capability rotation, range responses, and expiry. Playwright checks browser restart recovery, file verification, recipient downloads, link management, and the mobile layout. See [benchmark reproduction](docs/benchmarks.md).
