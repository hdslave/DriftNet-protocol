"""Collect the notices for the bundled receiver's locked Mac dependencies."""
import json
from pathlib import Path
import subprocess
import sys


def command(*args):
    return subprocess.check_output(args, text=True)


target = next(line.split()[1] for line in command("rustc", "-vV").splitlines()
              if line.startswith("host:"))
metadata = json.loads(command(
    "cargo", "metadata", "--locked", "--offline", "--manifest-path", "rx/Cargo.toml",
    "--format-version", "1", "--filter-platform", target, "--features", "live",
))
packages = {p["id"]: p for p in metadata["packages"]}
nodes = {n["id"]: n["deps"] for n in metadata["resolve"]["nodes"]}
root = metadata["resolve"]["root"]
queue = [root]
seen = set()
while queue:
    current = queue.pop()
    if current in seen:
        continue
    seen.add(current)
    for dep in nodes[current]:
        if any(kind["kind"] is None for kind in dep["dep_kinds"]):
            queue.append(dep["pkg"])

notices = ["Spante receiver dependencies", ""]
for ident in sorted(seen - {root}, key=lambda k: (packages[k]["name"], packages[k]["version"])):
    p = packages[ident]
    directory = Path(p["manifest_path"]).parent
    notices += ["=" * 70, p["name"] + " " + p["version"], p["license"], p["repository"] or "", ""]
    files = sorted(f for f in directory.iterdir() if f.is_file() and
                   f.name.upper().startswith(("LICENSE", "COPYING", "NOTICE")))
    if not files:
        if (p["name"], p["version"]) != ("dasp_sample", "0.11.0"):
            raise ValueError("Check license files for " + p["name"])
        # This crate declares a dual license without shipping the text.
        notices += ["Apache License 2.0. See LICENSE-APACHE in this directory.", ""]
    for f in files:
        notices += [f.name, f.read_text(encoding="utf-8").strip(), ""]

Path(sys.argv[1]).write_text("\n".join(notices), encoding="utf-8")
