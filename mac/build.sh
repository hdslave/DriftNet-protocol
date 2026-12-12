#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
export MACOSX_DEPLOYMENT_TARGET=14.0
version=$(plutil -extract CFBundleShortVersionString raw -o - mac/Info.plist)
test "$version" = "$(plutil -extract CFBundleShortVersionString raw -o - mac/driver/Info.plist)"
# Keep build-machine paths out of the release binaries, including Rust panics.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/build"
cargo build --manifest-path rx/Cargo.toml --locked --release --features live
app=out/Spante.app
bin=$app/Contents/MacOS
res=$app/Contents/Resources
mkdir -p "$bin" "$res" out/Spante.iconset
swift mac/Icon.swift out/Spante.iconset
iconutil -c icns out/Spante.iconset -o "$res/Spante.icns"
cp mac/Info.plist "$app/Contents/Info.plist"
cp LICENSE-MIT LICENSE-APACHE "$res/"
python3 mac/notices.py "$res/ThirdPartyNotices.txt"
plutil -lint "$app/Contents/Info.plist"
cp rx/target/release/spante-rx "$bin/spante-rx"
test "$("$bin/spante-rx" --version)" = "spante-rx $version"
swiftc -swift-version 5 -target "$(uname -m)-apple-macos14.0" -parse-as-library -O -whole-module-optimization \
    mac/Discovery.swift mac/Bridge.swift mac/Spante.swift -o "$bin/Spante"
codesign --force --sign - "$bin/spante-rx"
codesign --force --sign - "$app"
codesign --verify --deep --strict --verbose=2 "$app"
mac/driver/build.sh
cargo test --manifest-path rx/Cargo.toml --locked --release --features live paired_network_to_driver -- --ignored --nocapture
# An isolated staging root keeps logs, tests and other artifacts out of the package.
stage=$(mktemp -d "$PWD/out/package.XXXXXX")
trap 'rm -rf "$stage"' EXIT
root="$stage/root"
mkdir -p "$root/Applications" "$root/Library/Audio/Plug-Ins/HAL"
ditto "$app" "$root/Applications/Spante.app"
ditto out/Spante16.driver "$root/Library/Audio/Plug-Ins/HAL/Spante16.driver"
pkgbuild --analyze --root "$root" "$stage/bundles.plist"
python3 - "$stage/bundles.plist" <<'PY'
import plistlib,sys
from pathlib import Path
p = Path(sys.argv[1])
items = plistlib.loads(p.read_bytes())
assert {b["RootRelativeBundlePath"] for b in items} == {"Applications/Spante.app", "Library/Audio/Plug-Ins/HAL/Spante16.driver"}
for item in items:
    item["BundleIsRelocatable"] = False
    item["BundleOverwriteAction"] = "upgrade"
p.write_bytes(plistlib.dumps(items))
PY
installer="out/Spante-$(uname -m).pkg"
pkgbuild --root "$root" --identifier com.hdslave.Spante.package --version "$version" \
  --ownership recommended --install-location / --component-plist "$stage/bundles.plist" "$installer"
pkgutil --payload-files "$installer" | grep -E '/MacOS/(Spante|Spante16|spante-rx)$'
mac/verify-package.sh "$installer"
echo "$PWD/$installer"
