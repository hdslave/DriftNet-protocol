#!/bin/bash
# Inspect the finished installer without installing it or loading a system plug-in.
set -euo pipefail
cd "$(dirname "$0")/.."
pkg=${1:-out/Spante-$(uname -m).pkg}
stage=$(mktemp -d "$PWD/out/verify.XXXXXX")
trap 'rm -rf "$stage"' EXIT
pkgutil --expand-full "$pkg" "$stage/extracted"
base="$stage/extracted/Payload"
app="$base/Applications/Spante.app"
driver="$base/Library/Audio/Plug-Ins/HAL/Spante16.driver"
python3 - "$stage/extracted" <<'PY'
import plistlib,sys,xml.etree.ElementTree as ET
from pathlib import Path
unpacked=Path(sys.argv[1])
root=unpacked/'Payload'
info=ET.parse(unpacked/'PackageInfo').getroot()
assert info.get('install-location')=='/' and info.get('identifier')=='com.hdslave.Spante.package'
assert info.find('scripts') is None and not (unpacked/'Scripts').exists()
app='Applications/Spante.app/Contents/'
driver='Library/Audio/Plug-Ins/HAL/Spante16.driver/Contents/'
allowed={app+'MacOS/Spante',app+'MacOS/spante-rx',driver+'MacOS/Spante16'}
for prefix in app, driver:
    allowed.update({prefix+'Info.plist',prefix+'_CodeSignature/CodeResources'})
    meta=plistlib.loads((root/prefix/'Info.plist').read_bytes())
    assert meta['CFBundleShortVersionString']==info.get('version')
for name in 'ThirdPartyNotices.txt', 'Spante.icns', 'LICENSE-APACHE', 'LICENSE-MIT':
    allowed.add(app+'Resources/'+name)
actual=set()
for item in root.rglob('*'):
    assert not item.is_symlink()
    if not item.is_dir():
        assert item.is_file()
        actual.add(str(item.relative_to(root)))
        assert str(Path.home()).encode() not in item.read_bytes(), item.name
assert actual==allowed, actual ^ allowed
print('PASS  installer',info.get('version'),len(actual),'files, two bundles, no install scripts')
PY
codesign --verify --deep --strict "$app"
codesign --verify --strict "$driver"
for name in Spante spante-rx; do
    cmp "out/Spante.app/Contents/MacOS/$name" "$app/Contents/MacOS/$name"
done
cmp out/Spante16.driver/Contents/MacOS/Spante16 "$driver/Contents/MacOS/Spante16"
for binary in "$app"/Contents/MacOS/* "$driver"/Contents/MacOS/*; do
    lipo "$binary" -verify_arch "$(uname -m)"
    otool -L "$binary" | awk 'NR>1 && $1 !~ /^(@rpath\/libswift|\/System\/Library\/|\/usr\/lib\/)/ {print "Unexpected dependency", $1; exit 1}'
done
out/driver-probe "$driver"
"$app/Contents/MacOS/spante-rx" --version
shasum -a 256 "$pkg"
