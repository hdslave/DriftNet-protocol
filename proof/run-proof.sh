#!/bin/sh
# Spante milestone 1 proof: C sender -> Rust file receiver, bit-exact gate.
set -u
export DOCKER_HOST=unix://$HOME/.colima/default/docker.sock
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
NET=spante-net
VOL=spante-shared
SECS=15

echo "== cleanup previous =="
docker rm -f spante-tx spante-rx 2>/dev/null || true
docker network create $NET 2>/dev/null || true
docker volume rm $VOL 2>/dev/null || true
docker volume create $VOL >/dev/null

echo "== build images =="
docker build -f "$ROOT/tx/Dockerfile" -t spante/tx "$ROOT" || exit 1
docker build -f "$ROOT/rx/Dockerfile" -t spante/rx \
  --build-arg BUILD_FLAGS= --build-arg BUILD_TYPE=debug "$ROOT" || exit 1

echo "== start rx (join first) =="
docker run -d --name spante-rx --network $NET -v $VOL:/shared \
  spante/rx sh -c 'spante-rx -o /shared/cap.raw --seconds '"$((SECS+10))"'; echo done > /shared/done-rx; sleep 300'
sleep 3

echo "== start tx =="
docker run -d --name spante-tx --network $NET -v $VOL:/shared \
  spante/tx sh -c 'spante-tx -d '"$SECS"' -r /shared/ref.raw; sleep 300'

echo "== wait for capture =="
CAPTURED=no
for i in $(seq 1 60); do
  if docker exec spante-rx test -e /shared/done-rx 2>/dev/null; then CAPTURED=yes; echo captured; break; fi
  sleep 2
done

echo "== collect =="
mkdir -p "$HERE/out"
docker logs spante-tx > "$HERE/out/tx.log" 2>&1 || true
docker logs spante-rx > "$HERE/out/rx.log" 2>&1 || true
docker cp spante-rx:/shared/cap.raw "$HERE/out/" 2>/dev/null || echo "NO cap.raw (captured=$CAPTURED)"
docker cp spante-tx:/shared/ref.raw "$HERE/out/" 2>/dev/null || echo "NO ref.raw"
ls -la "$HERE/out"

echo "== verify =="
docker cp "$HERE/verify.py" spante-tx:/shared/verify.py
docker run --rm -v $VOL:/shared python:3.13-alpine python3 /shared/verify.py /shared/ref.raw /shared/cap.raw || echo "VERIFY FAILED"

echo "== done; containers left running for inspection (spante-tx spante-rx) =="
