#!/usr/bin/env bash
# The loopback qdisc is changed only inside a disposable namespace.
set -euo pipefail
if [[ $# -lt 2 ]]; then
  echo "Usage: $0 {lan|wifi|cellular|poor|satellite} command [args...]" >&2
  exit 2
fi
profile=$1
shift
case "$profile" in
  lan) latency=0.5ms; loss=0%; bandwidth=1000mbit ;;
  wifi) latency=12.5ms; loss=0.05%; bandwidth=100mbit ;;
  cellular) latency=40ms; loss=0.5%; bandwidth=20mbit ;;
  poor) latency=100ms; loss=2.5%; bandwidth=5mbit ;;
  satellite) latency=300ms; loss=1%; bandwidth=10mbit ;;
  *) echo "Unknown profile: $profile" >&2; exit 2 ;;
esac
exec unshare --user --map-root-user --net bash -euc '
  ip link set lo up
  tc qdisc add dev lo root netem delay "$1" loss "$2" rate "$3" limit 10000
  shift 3
  exec "$@"
' parcel-netem "$latency" "$loss" "$bandwidth" "$@"
