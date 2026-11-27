#!/usr/bin/env bash
# Cut a CopySync release and (optionally) publish it to a server's release
# channel, from which every paired desktop client updates itself
# (clients/desktop/core/src/update.rs; served at GET /releases/{name} to paired
# devices only).
#
#   scripts/release.sh 0.2.0                       # bump versions + build + stage dist/releases/0.2.0
#   scripts/release.sh 0.2.0 --publish ./data      # ...and copy into <data>/releases/ (live for clients)
#   scripts/release.sh 0.2.0 --publish ./data --tag   # ...and `git tag v0.2.0`
#
# Builds the native agent+GUI and the Tauri app for Windows (mingw cross) and
# the agent+GUI for Linux. Needs the conda env `csdesk` and x86_64-w64-mingw32-*.
set -euo pipefail
V=${1:?usage: release.sh VERSION [--publish DATA_DIR] [--tag]}; shift
[[ $V =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "version must be MAJOR.MINOR.PATCH"; exit 1; }
PUBLISH="" TAG=0
while [ $# -gt 0 ]; do
  case $1 in
    --publish) PUBLISH=$2; shift 2 ;;
    --tag) TAG=1; shift ;;
    *) echo "unknown arg $1"; exit 1 ;;
  esac
done
ROOT=$(cd "$(dirname "$0")/.." && pwd)
DESK=$ROOT/clients/desktop

echo "=== bump versions to $V ==="
# [workspace.package] version is the first `version =` line in the workspace manifest.
sed -i "0,/^version = \"[^\"]*\"/s//version = \"$V\"/" "$DESK/Cargo.toml"
sed -i "0,/\"version\": \"[^\"]*\"/s//\"version\": \"$V\"/" "$DESK/src-tauri/tauri.conf.json"
IFS=. read -r MA MI PA <<<"$V"
sed -i -E "s/versionCode = [0-9]+/versionCode = $((MA * 10000 + MI * 100 + PA))/; s/versionName = \"[^\"]*\"/versionName = \"$V\"/" \
  "$ROOT/clients/android/app/build.gradle.kts"

echo "=== build ==="
source ~/miniforge3/etc/profile.d/conda.sh && conda activate csdesk
export CC=x86_64-conda-linux-gnu-cc CXX=x86_64-conda-linux-gnu-c++ AR=x86_64-conda-linux-gnu-ar
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc \
  AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar CXX_x86_64_pc_windows_gnu=x86_64-w64-mingw32-g++
( cd "$DESK"
  cargo build --release -p copysync-agent -p copysync-gui
  cargo build --release --target x86_64-pc-windows-gnu -p copysync-agent -p copysync-gui -p copysync-desktop )

echo "=== stage dist/releases/$V ==="
OUT=$ROOT/dist/releases/$V
rm -rf "$OUT"; mkdir -p "$OUT"
stage() { # app platform built-file ext
  cp "$3" "$OUT/$1-$V-$2$4"
}
W=$DESK/target/x86_64-pc-windows-gnu/release
L=$DESK/target/release
for app in copysync-agent copysync-gui copysync-desktop; do stage $app windows-x86_64 "$W/$app.exe" .exe; done
for app in copysync-agent copysync-gui; do stage $app linux-x86_64 "$L/$app" ""; done
python3 - "$OUT" "$V" <<'PY'
import hashlib, json, os, re, sys
out, v = sys.argv[1], sys.argv[2]
assets = []
for f in sorted(os.listdir(out)):
    m = re.match(rf"^(copysync-[a-z]+)-{re.escape(v)}-([a-z]+-[a-z0-9_]+)(\.exe)?$", f)
    if not m:
        continue
    b = open(os.path.join(out, f), "rb").read()
    assets.append({"platform": m.group(2), "app": m.group(1), "file": f,
                   "sha256": hashlib.sha256(b).hexdigest(), "size": len(b)})
json.dump({"version": v, "notes": "", "assets": assets}, open(os.path.join(out, "latest.json"), "w"), indent=2)
print(f"{len(assets)} assets")
PY

# First-install bundle for Windows (not in the manifest: an unpaired PC cannot use
# the release channel). Unzip, run CopySync\install.cmd; it auto-updates after that.
python3 - "$OUT/copysync-windows-x86_64-$V.zip" "$W" "$DESK/windows/install.cmd" <<'PY'
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w", zipfile.ZIP_DEFLATED) as z:
    for app in ("copysync-agent.exe", "copysync-gui.exe"):
        z.write(f"{sys.argv[2]}/{app}", f"CopySync/{app}")
    z.write(sys.argv[3], "CopySync/install.cmd")
PY

if [ -n "$PUBLISH" ]; then
  echo "=== publish to $PUBLISH/releases ==="
  mkdir -p "$PUBLISH/releases"
  for f in "$OUT"/copysync-*; do case $f in *.zip) ;; *) cp "$f" "$PUBLISH/releases/" ;; esac; done
  # The manifest goes last (atomically), so clients never see it before its files.
  cp "$OUT/latest.json" "$PUBLISH/releases/.latest.json.tmp" && mv "$PUBLISH/releases/.latest.json.tmp" "$PUBLISH/releases/latest.json"
fi
if [ "$TAG" = 1 ]; then git -C "$ROOT" tag "v$V"; fi
echo "done: $OUT  (new Windows PC: unzip copysync-windows-x86_64-$V.zip, run CopySync\\install.cmd)"
