#!/usr/bin/env bash
# Runs the Windows-only RDP clipboard-hang reproduction test
# (core/tests/win_hung_owner.rs) from a Linux host: cross-builds the test
# executable for x86_64-pc-windows-gnu and executes it under Wine in a
# container with a virtual framebuffer. Wine implements the pieces the test
# exercises (user32 clipboard with delayed rendering, synchronous
# WM_RENDERFORMAT, IsHungAppWindow, QueryFullProcessImageNameW), so this
# checks the detection logic end to end; the WTSDisconnected branch still
# needs a real RDP session (see TESTING.md).
#
#   bash clients/desktop/verify_win_hang.sh
set -euo pipefail
cd "$(dirname "$0")"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=${CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER:-x86_64-w64-mingw32-gcc}
export CC_x86_64_pc_windows_gnu=${CC_x86_64_pc_windows_gnu:-x86_64-w64-mingw32-gcc}
export AR_x86_64_pc_windows_gnu=${AR_x86_64_pc_windows_gnu:-x86_64-w64-mingw32-ar}
export CXX_x86_64_pc_windows_gnu=${CXX_x86_64_pc_windows_gnu:-x86_64-w64-mingw32-g++}
EXE=$(cargo test --target x86_64-pc-windows-gnu -p copysync-core --test win_hung_owner --no-run 2>&1 | sed -n 's/.*Executable .*(\(.*\.exe\)).*/\1/p' | tail -1)
[ -n "$EXE" ] || { echo "test executable not built"; exit 1; }
W=$(mktemp -d /tmp/cs-winhang.XXXXXX); trap 'rm -rf "$W"' EXIT
cp "$EXE" "$W/win_hung_owner.exe"
docker run --rm -v "$W":/t --entrypoint /bin/bash scottyhardy/docker-wine:latest -c \
  'export WINEDEBUG=-all WINEPREFIX=/tmp/wp; timeout 180 xvfb-run -a wine /t/win_hung_owner.exe --test-threads=1 2>&1 | grep -v "^X connection"'
