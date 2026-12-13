#!/usr/bin/env bash
# Run only in a newly created network namespace. The host's interfaces and
# queueing disciplines are never changed. Build the binary before entering.
set -euo pipefail
binary=${1:-target/release/harness}
out=${2:-harness-report/netem}
[[ -x "$binary" ]] || { echo "Build harness in release mode first" >&2; exit 2; }
mkdir -p "$out"
exec unshare --net bash -euo pipefail -s -- "$binary" "$out" <<'ISOLATED'
ip link set lo up
"$1" --scenario bad-wifi --only game-1080p60 --load 0 --seed 42 --check --out "$2" &
pid=$!
trap 'kill "$pid" 2>/dev/null || true' EXIT
# Start the clock at the first established stream, after mDNS discovery.
for i in {1..200}; do
    kill -0 "$pid"
    if [[ -n $(ss -Htn state established) ]]; then break; fi
    sleep 0.1
done
[[ -n $(ss -Htn state established) ]] || exit 2
sleep 9
# Both TCP hops traverse lo. Include jitter, correlated loss and a brief
# deep queue. Remove the impairment before measuring sustained recovery.
tc qdisc add dev lo root netem delay 2ms 1ms loss gemodel 0.3% 60% 100% 0%
sleep 3
tc -s qdisc show dev lo | tee "$2/netem.txt"
tc qdisc change dev lo root netem delay 80ms 15ms limit 1500
sleep 1
tc -s qdisc show dev lo | tee -a "$2/netem.txt"
tc qdisc del dev lo root
nstat -az TcpRetransSegs | tee -a "$2/netem.txt"
trap - EXIT
wait "$pid"
grep -Eq 'dropped [1-9][0-9]*' "$2/netem.txt" || { echo 'No packet loss observed' >&2; exit 1; }
ISOLATED
