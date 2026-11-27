#!/usr/bin/env bash
# Headless end-to-end check of the NATIVE desktop daemon (copysync-agent) against
# a throwaway Go server + copyctl peer: IPC socket permissions, single instance,
# stale-socket reclaim, CLI pairing, relay both ways, reconnect after a server
# restart, unauthorized → long backoff, SIGTERM cleanup. Linux-only (the
# clipboard itself is not exercised — there is no display).
#
#   bash clients/desktop/verify_agent.sh [path/to/copysync-agent]
set -u
export PATH=/home/syaro/.local/go/bin:$PATH
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SRV=$ROOT/server
AGENT=${1:-$ROOT/clients/desktop/target/release/copysync-agent}
PORT=8479
W=$(mktemp -d /tmp/cs-agent.XXXXXX)
export XDG_CONFIG_HOME=$W/xdg_config XDG_DATA_HOME=$W/xdg_data XDG_RUNTIME_DIR=$W/rt COPYSYNC_DEBUG=1
mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_RUNTIME_DIR"; chmod 700 "$XDG_RUNTIME_DIR"
napp(){ timeout "$1" tail -f /dev/null 2>/dev/null || true; }
pass(){ echo "  PASS: $1"; }
fail(){ echo "  FAIL: $1"; FAILED=1; }
FAILED=0
PIDS=()
cleanup(){ for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done; rm -rf "$W"; }
trap cleanup EXIT
[ -x "$AGENT" ] || { echo "agent binary not found: $AGENT (cargo build --release -p copysync-agent)"; exit 1; }

echo "=== build go binaries ==="
( cd "$SRV" && go build -o "$W/copysyncd" ./cmd/copysyncd && go build -o "$W/copyctl" ./cmd/copyctl ) || exit 1
CTL="$W/copyctl"
start_server(){
  COPYSYNC_DATA_DIR=$W/data COPYSYNC_HTTPS_ADDR=":$PORT" COPYSYNC_SERVER_NAME="AgentSrv" COPYSYNC_ADMIN_PASS=changeme \
    "$W/copysyncd" >>"$W/s.log" 2>&1 &
  SPID=$!; PIDS+=("$SPID")
  curl -ks --retry 40 --retry-delay 1 --retry-connrefused https://127.0.0.1:$PORT/healthz >/dev/null
}
echo "=== start server on :$PORT ==="
start_server
PIN=$(grep -oP 'spkiPin="\K[^"]+' "$W/s.log" | head -1)
BASE="https://127.0.0.1:$PORT"
curl -ks -c "$W/jar" -X POST "$BASE/admin/login" -H 'Content-Type: application/json' -d '{"username":"admin","password":"changeme"}' >/dev/null
curl -ks -b "$W/jar" -X POST "$BASE/admin/password" -H 'X-CopySync-CSRF: 1' -H 'Content-Type: application/json' -d '{"current":"changeme","new":"changeme-strong-1"}' >/dev/null
mint_otp(){ curl -ks -b "$W/jar" -X POST "$BASE/admin/pairing" -H 'X-CopySync-CSRF: 1' | grep -oP '"otp":"\K[^"]+' | head -1; }

echo
echo "=== A: daemon up, socket permissions, status ==="
"$AGENT" serve >"$W/agent1.out" 2>&1 &
APID=$!; PIDS+=("$APID"); napp 2
SOCK="$XDG_RUNTIME_DIR/copysync/agent.sock"
[ -S "$SOCK" ] && pass "socket created at $SOCK" || { fail "no socket at $SOCK"; cat "$W/agent1.out"; }
[ "$(stat -c %a "$SOCK" 2>/dev/null)" = "600" ] && pass "socket mode 0600" || fail "socket mode $(stat -c %a "$SOCK" 2>/dev/null)"
[ "$(stat -c %a "$XDG_RUNTIME_DIR/copysync")" = "700" ] && pass "socket dir 0700" || fail "socket dir mode"
"$AGENT" status | grep -q '"paired":false' && pass "status: not paired" || fail "status reply"

echo
echo "=== B: single instance + stale-socket reclaim ==="
"$AGENT" serve >"$W/agent2.out" 2>&1; RC=$?
[ $RC -ne 0 ] && grep -q "already running" "$W/agent2.out" && pass "second instance refused" || { fail "second instance not refused (rc=$RC)"; cat "$W/agent2.out"; }
kill -9 "$APID"; wait "$APID" 2>/dev/null; napp 1
[ -S "$SOCK" ] && pass "kill -9 left a stale socket file (expected)" || echo "  note: no stale file after kill -9"
"$AGENT" serve >"$W/agent3.out" 2>&1 &
APID=$!; PIDS+=("$APID"); napp 2
"$AGENT" status >/dev/null 2>&1 && pass "new daemon reclaimed the socket" || { fail "daemon did not come up after stale socket"; cat "$W/agent3.out"; }

echo
echo "=== C: CLI pairing + relay both ways ==="
OTP1=$(mint_otp); OTP2=$(mint_otp)
# Both sides share an E2E passphrase so the relay checks below (and the chunked
# file checks in C2) exercise the encrypted path.
PASS="agent-e2e-pass-$RANDOM"
"$CTL" pair --server "$BASE" --otp "$OTP1" --name goctl --pin "$PIN" --e2e-pass "$PASS" --config "$W/goctl.json" >/dev/null || fail "copyctl pair"
# The agent pairs WITHOUT a pin: SPAKE2 with the code as the password must
# deliver the server's real pin authenticated.
"$AGENT" pair --server "$BASE" --otp "$OTP2" --name rustagent --e2e "$PASS" >"$W/pair.out" 2>&1 || { fail "agent pair (SPAKE2)"; cat "$W/pair.out"; }
grep -q "\"pin\": *\"$PIN\"" "$XDG_CONFIG_HOME/copysync/config.json" && pass "SPAKE2 pairing learnt the correct SPKI pin without TOFU" || { fail "pin after SPAKE2 pairing != server pin"; grep -o '"pin":[^,]*' "$XDG_CONFIG_HOME/copysync/config.json"; }
# Wrong code → refused with pairing_invalid (not merely rate-limited: let the
# per-IP pairing limiter — 1 req/2s, burst 5 — refill first), nothing stored.
napp 6
"$CTL" pair --server "$BASE" --otp "999-00000000" --name badctl --config "$W/bad.json" >"$W/badpair.out" 2>&1 && fail "pairing with an unknown code succeeded"
grep -q "pairing_invalid" "$W/badpair.out" && pass "unknown pairing code refused with pairing_invalid" || { fail "unexpected refusal"; cat "$W/badpair.out"; }
[ -e "$W/bad.json" ] && fail "config written for a failed pairing" || pass "no config written for a failed pairing"
napp 4
"$AGENT" status | grep -q '"connected":true' && pass "agent connected after pairing" || { fail "agent not connected"; "$AGENT" status; }
CFG="$XDG_CONFIG_HOME/copysync/config.json"
[ "$(stat -c %a "$CFG" 2>/dev/null)" = "600" ] && pass "config.json 0600" || fail "config.json mode $(stat -c %a "$CFG" 2>/dev/null)"
[ -e "$CFG.tmp" ] && fail "leftover config.json.tmp" || pass "no temp file left by atomic save"
"$CTL" watch --config "$W/goctl.json" --save-dir "$W/recv" >"$W/watch.log" 2>&1 &
WPID=$!; PIDS+=("$WPID"); napp 2
MSG="hello-from-agent-$RANDOM"
"$AGENT" send "$MSG" >/dev/null
napp 2
grep -qF "text: $MSG" "$W/watch.log" && pass "agent → copyctl text" || { fail "copyctl did not receive agent text"; cat "$W/watch.log"; }
kill "$WPID" 2>/dev/null; wait "$WPID" 2>/dev/null; napp 1
MSG2="hello-from-copyctl-$RANDOM"
"$CTL" send --text "$MSG2" --config "$W/goctl.json" >/dev/null 2>&1
napp 2
"$AGENT" history | grep -q "$MSG2" && pass "copyctl → agent text in history" || { fail "agent history lacks copyctl text"; "$AGENT" history | head -c 600; }

echo
echo "=== C2: chunked E2E files both ways through the real engine (> 4 MiB ⇒ aes-256-gcm-chunked) ==="
# agent → copyctl: 6 MiB. Over the 5 MiB on-demand threshold, so the engine
# streams the chunked ciphertext into a parked file (park_sealed_stream),
# advertises on demand, and serves it when copyctl pulls.
head -c $((6*1024*1024)) /dev/urandom > "$W/big.bin"
ORIG_BIG=$(sha256sum "$W/big.bin" | cut -d' ' -f1)
"$CTL" watch --config "$W/goctl.json" --save-dir "$W/recvBig" >"$W/watchBig.log" 2>&1 &
WPID=$!; PIDS+=("$WPID"); napp 2
"$AGENT" send-file "$W/big.bin" >/dev/null 2>&1 || fail "agent send-file rejected"
napp 8
SAVED=$(ls -S "$W"/recvBig/*.blob 2>/dev/null | head -1)
if [ -n "$SAVED" ] && [ "$(sha256sum "$SAVED" | cut -d' ' -f1)" = "$ORIG_BIG" ]; then
  pass "agent → copyctl 6 MiB E2E file (on-demand, chunked, sha match)"
else
  fail "agent → copyctl 6 MiB file"; tail -5 "$W/watchBig.log" | sed 's/^/    /'; grep -E "blob|send" "$XDG_CONFIG_HOME/copysync/logs/engine.log" | tail -8 | sed 's/^/    /'
fi
EXP=$((12 + 6*1024*1024 + 6*16))
STORED=$(find "$W/data" -type f -path '*blobs*' -size +6000000c | head -1)
[ -n "$STORED" ] && [ "$(stat -c%s "$STORED")" -eq "$EXP" ] && pass "server holds chunked ciphertext only ($EXP B)" || fail "stored size $(stat -c%s "$STORED" 2>/dev/null) != $EXP"
[ -z "$(ls -A "$XDG_DATA_HOME/copysync/on-demand" 2>/dev/null)" ] && pass "parked ciphertext removed after serving" || fail "on-demand dir not empty: $(ls "$XDG_DATA_HOME/copysync/on-demand")"
kill "$WPID" 2>/dev/null; wait "$WPID" 2>/dev/null; napp 1
# copyctl → agent: 4.5 MiB eager (chunked, under the threshold). The engine
# downloads straight to a temp file, decrypts it disk-to-disk and renames it
# into the downloads folder.
head -c $((9*512*1024+7)) /dev/urandom > "$W/big2.bin"
ORIG_BIG2=$(sha256sum "$W/big2.bin" | cut -d' ' -f1)
timeout 60 "$CTL" send --file "$W/big2.bin" --config "$W/goctl.json" >"$W/sendBig2.log" 2>&1
napp 6
DL="$XDG_DATA_HOME/copysync/downloads/big2.bin"
if [ -f "$DL" ] && [ "$(sha256sum "$DL" | cut -d' ' -f1)" = "$ORIG_BIG2" ]; then
  pass "copyctl → agent 4.5 MiB E2E file landed in downloads (streamed decrypt, sha match)"
else
  fail "copyctl → agent 4.5 MiB file"; cat "$W/sendBig2.log" | sed 's/^/    /'; grep -E "blob|recv" "$XDG_CONFIG_HOME/copysync/logs/engine.log" | tail -8 | sed 's/^/    /'
fi
[ -z "$(ls -A "$XDG_DATA_HOME/copysync/inbound" 2>/dev/null)" ] && pass "no inbound temp files left behind" || fail "inbound dir not empty: $(ls "$XDG_DATA_HOME/copysync/inbound")"
"$AGENT" history | grep -q 'downloads/big2.bin' && pass "history row for the received file" || fail "history lacks big2.bin"

echo
echo "=== C3: folder copy between two agents (group + relative paths → same tree) ==="
# A second agent with its own dirs, running from a COPY of the binary (G swaps it).
A2=$W/a2; mkdir -p "$A2/cfg" "$A2/data" "$A2/rt" "$A2/bin"; chmod 700 "$A2/rt"
cp "$AGENT" "$A2/bin/copysync-agent"; echo "GUI-old" > "$A2/bin/copysync-gui"
a2(){ env XDG_CONFIG_HOME=$A2/cfg XDG_DATA_HOME=$A2/data XDG_RUNTIME_DIR=$A2/rt COPYSYNC_UPDATE_INTERVAL_SECS=4 "$@"; }
a2 "$A2/bin/copysync-agent" serve >"$A2/serve.out" 2>&1 &
A2PID=$!; PIDS+=("$A2PID"); napp 2
a2 "$A2/bin/copysync-agent" pair --server "$BASE" --otp "$(mint_otp)" --name rustagent2 --e2e "$PASS" >"$A2/pair.out" 2>&1 || { fail "agent2 pair"; cat "$A2/pair.out"; }
napp 4
mkdir -p "$W/Proj/src/deep"; echo alpha > "$W/Proj/a.txt"; echo beta > "$W/Proj/src/b.rs"; head -c 300000 /dev/urandom > "$W/Proj/src/deep/c.bin"
"$AGENT" send-file "$W/Proj" >/dev/null 2>&1 || fail "agent send-file <folder> rejected"
napp 8
D2=$A2/data/copysync/downloads/Proj
if [ -d "$D2" ] && diff -r "$W/Proj" "$D2" >/dev/null; then
  pass "folder arrived as the same tree (a.txt, src/b.rs, src/deep/c.bin)"
else
  fail "folder tree differs"; ls -R "$A2/data/copysync/downloads" 2>/dev/null | head -20 | sed 's/^/    /'
  grep -E "recv|group" "$A2/cfg/copysync/logs/engine.log" 2>/dev/null | tail -8 | sed 's/^/    /'
fi
grep -q "file group to clipboard" "$A2/cfg/copysync/logs/engine.log" && pass "receiver applied the files as ONE clipboard group" || fail "no grouped clipboard apply logged"

echo
echo "=== D: reconnect after server restart ==="
kill -TERM "$SPID"; wait "$SPID" 2>/dev/null; napp 3
"$AGENT" status | grep -q '"connected":false' && pass "status shows disconnected while server down" || fail "status still connected with server down"
start_server; napp 6
"$AGENT" status | grep -q '"connected":true' && pass "reconnected after server restart" || { fail "did not reconnect"; "$AGENT" status; }

echo
echo "=== E: unauthorized → long backoff, not a tight loop ==="
DEVID=$(grep -oP '"deviceId":\s*"\K[^"]+' "$CFG" | head -1)
curl -ks -b "$W/jar" -X DELETE "$BASE/admin/devices/$DEVID" -H 'X-CopySync-CSRF: 1' >/dev/null
napp 6
ENG="$XDG_CONFIG_HOME/copysync/logs/engine.log"
grep -q "unauthorized" "$ENG" && pass "engine saw unauthorized" || fail "no unauthorized in engine.log"
grep -q "waiting 300000ms" "$ENG" && pass "backoff is 300s after unauthorized" || { fail "no 300s backoff"; grep "backoff" "$ENG" | tail -3; }

echo
echo "=== G: auto-update from the server's release channel (agent2, binary copy) ==="
REL=$W/data/releases; mkdir -p "$REL"
cp "$AGENT" "$REL/copysync-agent-9.9.9-linux-x86_64"; printf 'release-marker-9.9.9' >> "$REL/copysync-agent-9.9.9-linux-x86_64"
echo "GUI-v9" > "$REL/copysync-gui-9.9.9-linux-x86_64"
python3 - "$REL" <<'PY'
import hashlib, json, os, sys
d = sys.argv[1]
assets = []
for app in ("copysync-agent", "copysync-gui"):
    f = f"{app}-9.9.9-linux-x86_64"
    b = open(os.path.join(d, f), "rb").read()
    assets.append({"platform": "linux-x86_64", "app": app, "file": f, "sha256": hashlib.sha256(b).hexdigest(), "size": len(b)})
json.dump({"version": "9.9.9", "assets": assets}, open(os.path.join(d, "latest.json"), "w"))
PY
WANT=$(sha256sum "$REL/copysync-agent-9.9.9-linux-x86_64" | cut -d' ' -f1)
for i in $(seq 1 30); do
  [ "$(sha256sum "$A2/bin/copysync-agent" | cut -d' ' -f1)" = "$WANT" ] && break; napp 1
done
rm -f "$REL/latest.json" # the relaunched build still says 0.x — stop it from updating again
[ "$(sha256sum "$A2/bin/copysync-agent" | cut -d' ' -f1)" = "$WANT" ] && pass "agent binary replaced by the verified release" || { fail "agent binary not updated"; tail -5 "$A2/cfg/copysync/logs/engine.log" | sed 's/^/    /'; }
[ "$(cat "$A2/bin/copysync-gui")" = "GUI-v9" ] && pass "sibling GUI updated in the same release" || fail "GUI not updated"
grep -q "installed 9.9.9" "$A2/cfg/copysync/logs/engine.log" && pass "update logged" || fail "no 'installed' log line"
napp 4
NEWPID=$(pgrep -f "$A2/bin/copysync-agent serve" | head -1)
if [ -n "$NEWPID" ] && [ "$NEWPID" != "$A2PID" ] && a2 "$A2/bin/copysync-agent" status | grep -q '"connected":true'; then
  pass "agent relaunched itself on the new binary and reconnected (pid $A2PID → $NEWPID)"
  PIDS+=("$NEWPID")
else
  fail "agent did not relaunch (pid now '${NEWPID}')"; tail -5 "$A2/serve.out" | sed 's/^/    /'
fi
# A tampered release (hash mismatch) must not be installed.
cp "$A2/bin/copysync-agent" "$W/before.bin"
echo "tampered" > "$REL/copysync-gui-9.9.9-linux-x86_64"
python3 - "$REL" <<'PY'
import json, os, sys
d = sys.argv[1]
json.dump({"version": "9.9.10", "assets": [{"platform": "linux-x86_64", "app": "copysync-gui", "file": "copysync-gui-9.9.9-linux-x86_64", "sha256": "00" * 32, "size": 9}]}, open(os.path.join(d, "latest.json"), "w"))
PY
for i in $(seq 1 20); do grep -q "sha256 mismatch" "$A2/cfg/copysync/logs/engine.log" && break; napp 1; done
rm -f "$REL/latest.json"
[ "$(cat "$A2/bin/copysync-gui")" = "GUI-v9" ] && pass "release with a wrong sha256 was refused" || fail "tampered release installed!"
grep -q "sha256 mismatch" "$A2/cfg/copysync/logs/engine.log" && pass "mismatch logged (a check really ran)" || { fail "no mismatch log"; grep "\[update\]" "$A2/cfg/copysync/logs/engine.log" | tail -6 | sed 's/^/    /'; }

echo
echo "=== F: SIGTERM removes the socket file ==="
kill -TERM "$APID"; napp 2
[ -e "$SOCK" ] && fail "socket file survived SIGTERM" || pass "SIGTERM cleaned up the socket file"

echo
if [ $FAILED -eq 0 ]; then echo "ALL AGENT TESTS PASSED ✓"; else echo "SOME AGENT TESTS FAILED ✗"; fi
exit $FAILED
