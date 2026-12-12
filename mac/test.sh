#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
make -C tx
swiftc -swift-version 5 -target "$(uname -m)-apple-macos14.0" -D SMOKE -parse-as-library \
  mac/Discovery.swift mac/Bridge.swift mac/Spante.swift mac/Smoke.swift -o out/Spante-smoke
out/Spante-smoke "$@"
