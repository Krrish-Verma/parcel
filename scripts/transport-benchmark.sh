#!/usr/bin/env bash
set -euo pipefail
if [[ $# -lt 1 ]]; then
  echo "Usage: $0 SHARE_URL [additional curl options, such as --cacert CA.pem]" >&2
  exit 2
fi
share=${1%/}
shift
token=${share##*/}
if [[ ! $token =~ ^[a-f0-9]{64}$ || ${share%/*} != */s ]]; then
  echo "Expected a Parcel /s/ share link" >&2
  exit 2
fi
url="${share%/s/*}/api/shares/$token/download"
for mode in --http1.1 --http2 --http3-only; do
  curl --silent --show-error --fail --output /dev/null "$mode" "$@" \
    --write-out '{"http_version":"%{http_version}","bytes":%{size_download},"time_seconds":%{time_total},"bytes_per_second":%{speed_download}}\n' "$url"
done
