#!/bin/sh
# A fresh bridge and a fresh output directory for each run. Preserve the logs.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
mkdir -p "$HERE/out"
OUT=$(mktemp -d "$HERE/out/run.XXXXXX")
NAME=driftnet-$(basename "$OUT")
SECS=${SECS:-15}
echo "Proof output $OUT"
docker build -f "$ROOT/tx/Dockerfile" -t driftnet/tx:proof "$ROOT"
docker build -f "$ROOT/rx/Dockerfile" -t driftnet/rx:proof "$ROOT"
docker network create "$NAME" >/dev/null
cleanup() {
    docker stop -t 1 "$NAME-rx" >/dev/null 2>&1 || :
    docker network rm "$NAME" >/dev/null 2>&1 || :
}
trap cleanup EXIT
trap 'exit 1' INT TERM
docker run --rm --name "$NAME-rx" --network "$NAME" -v "$OUT:/shared" \
    -e DRIFTNET_READY_FILE=/shared/ready driftnet/rx:proof \
    driftnet-rx -o /shared/cap.raw --seconds "$((SECS + 4))" >"$OUT/rx.log" 2>&1 &
pid=$!
n=0
until [ -f "$OUT/ready" ]; do
    n=$((n + 1))
    if [ "$n" -gt 100 ]; then cat "$OUT/rx.log"; exit 1; fi
    sleep 0.1
done
docker run --rm --network "$NAME" -v "$OUT:/shared" driftnet/tx:proof \
    driftnet-tx -d "$SECS" -r /shared/ref.raw >"$OUT/tx.log" 2>&1 || { cat "$OUT/tx.log"; exit 1; }
wait "$pid" || { cat "$OUT/rx.log"; exit 1; }
cat "$OUT/tx.log" "$OUT/rx.log"
python3 "$HERE/verify.py" "$OUT/ref.raw" "$OUT/cap.raw"
