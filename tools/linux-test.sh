#!/usr/bin/env bash
# Linux：原生桌面、服务端和网页控制台的单元测试 + X11 采集/输入 + 声音环回 + 端到端。
#
# X11 相关的测试会开全屏窗口、注入键鼠，所以一律放在单独的 Xvfb 虚拟屏幕上跑，不影响当前桌面。
# 声音测试会使用系统的 PulseAudio 或 PipeWire（WSLg 自带），没有时跳过。
#
#   bash tools/linux-test.sh
#   bash tools/linux-test.sh --ci   # 只跑私有 D-Bus、Xvfb、软件 GL；不访问系统音频、不启动中转
#
# 需要：Xvfb（xvfb 包）、Node.js 22.18+、npm，以及原生桌面的 Linux 构建依赖。
# 在 WSL 里使用时，建议先把仓库复制到 WSL 自己的磁盘上（例如 ~/airhand）再运行，/mnt 下编译很慢。
set -euo pipefail

if (( $# > 1 )) || [[ $# == 1 && $1 != --ci ]]; then
  echo "usage: $0 [--ci]" >&2
  exit 2
fi

ROOT=$(cd "$(dirname "$0")/.." && pwd)
scratch=$(mktemp -d)
scratch=$(cd "$scratch" && pwd -P)
PIDS=()
cleanup() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  rm -rf "$scratch"
}
trap cleanup EXIT
step() { printf '\n\033[1;36m==> %s\033[0m\n' "$*"; }

# 由 Xvfb 自己选空闲编号，启动成功后才返回。失败时不允许回落到当前桌面。
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET
Xvfb -displayfd 3 -screen 0 1920x1080x24 -nolisten tcp 3>"$scratch/display" &
xvfb=$!
PIDS+=("$xvfb")
for _ in $(seq 50); do [ -s "$scratch/display" ] && break; sleep 0.1; done
if ! kill -0 "$xvfb" 2>/dev/null || ! read -r n < "$scratch/display" || [[ ! "$n" =~ ^[0-9]+$ ]]; then
  echo 'Xvfb failed to provide an isolated display' >&2
  exit 1
fi
export DISPLAY=:$n XDG_SESSION_TYPE=x11 GST_GL_WINDOW=x11
# Do not inherit a developer's profiles, trust store, certificates or database.
export XDG_CONFIG_HOME="$scratch/config" XDG_DATA_HOME="$scratch/data" XDG_STATE_HOME="$scratch/state"
export XDG_CACHE_HOME="$scratch/cache"
export AIRHAND_RELAY_DATA_DIR="$scratch/relay" AIRHAND_WEB_DATA_DIR="$scratch/web"
mkdir -m 700 "$AIRHAND_RELAY_DATA_DIR" "$AIRHAND_WEB_DATA_DIR"
unset AIRHAND_TEST_PROFILE AIRHAND_QPC_BENCH_V1 AIRHAND_SERVER_TRUST AIRHAND_WEB_IDENTITY
unset AIRHAND_WEB_CERT AIRHAND_WEB_KEY AIRHAND_CERT AIRHAND_KEY AIRHAND_DB
# 编译时的默认值也必须是测试中转，不能连上开发者配置的服务器。
export AIRHAND_SERVER=127.0.0.1:4433 AIRHAND_SERVER_FP=

if [[ ${1:-} == --ci ]]; then
  cd "$ROOT"
  export XDG_RUNTIME_DIR="$scratch/runtime" LIBGL_ALWAYS_SOFTWARE=1
  mkdir -m 700 "$XDG_RUNTIME_DIR"
  # Only these ignored tests are isolated. A stale --exact filter yielding
  # zero tests is a failure, not a successful check.
  isolated_tests() {
    local package=$1
    shift
    kill -0 "$xvfb"
    cargo test --locked --manifest-path desktop/Cargo.toml -p "$package" --lib -- \
      --ignored --exact --test-threads=1 "$@" | tee "$scratch/results"
    if ! grep -Fq "test result: ok. $# passed;" "$scratch/results"; then
      echo "Expected $# isolated $package tests: $*" >&2
      return 1
    fi
  }
  step "Wayland 模拟门户（私有 D-Bus）"
  isolated_tests airhand-host \
    runtime::wayland::portal_test::portal_remote_requires_an_fd_list \
    runtime::wayland::portal_test::portal_restore \
    runtime::wayland::portal_test::portal_virtual_monitor \
    runtime::wayland::portal_test::portal_eis
  step "X11 采集与输入注入（虚拟屏幕 $DISPLAY）"
  isolated_tests airhand-host runtime::capture::x11::tests::x11_capture runtime::input::x11_tests::x11_input
  step "X11 播放器嵌入和回退（软件 GL）"
  AIRHAND_TEST_X11=1 isolated_tests airhand-player linux::x11::tests::gl_texture_embeds_and_falls_back
  exit 0
fi

export CARGO_TARGET_DIR="$ROOT/target"
# 让屏幕上有东西在动（端到端测试要收到画面变化）
if command -v xclock >/dev/null; then
  xclock -update 1 -geometry 300x300+100+100 >/dev/null 2>&1 &
  PIDS+=("$!")
fi

step "协议 + 链路库 + 服务器"
cd "$ROOT"
cargo test --locked --quiet
cargo build --locked --quiet -p airhand-server

step "网页控制台"
cargo test --locked --quiet --manifest-path web/Cargo.toml

step "原生桌面、控制端配置、剪贴板、播放"
cargo test --locked --quiet --manifest-path desktop/Cargo.toml --workspace --exclude airhand-host

step "被控端单元测试"
cd "$ROOT/desktop/host"
host_test() { cargo test --locked --quiet --lib "$@"; }
host_test

if command -v dbus-daemon >/dev/null; then
  step "Wayland 模拟门户（私有 D-Bus）"
  host_test runtime::wayland::portal_test:: -- --ignored
fi

step "X11 采集与输入注入（虚拟屏幕 $DISPLAY）"
kill -0 "$xvfb"
host_test x11_ -- --ignored --test-threads=1

if command -v pactl >/dev/null && pactl info >/dev/null 2>&1; then
  step "声音环回采集（-60 dBFS 测试音）"
  host_test loopback_captures_tone -- --ignored
else
  step "跳过声音测试：没有 PulseAudio/PipeWire"
fi

step "端到端：真实服务器 + 被控端 + 协议级控制端"
kill -0 "$xvfb"
AIRHAND_LISTEN="$AIRHAND_SERVER" AIRHAND_CERT="$AIRHAND_RELAY_DATA_DIR/cert.pem" \
  AIRHAND_KEY="$AIRHAND_RELAY_DATA_DIR/key.pem" AIRHAND_DB="$AIRHAND_RELAY_DATA_DIR/relay.db" \
  RUST_LOG=warn "$ROOT/target/debug/airhand-server" &
SERVER=$!
PIDS+=("$SERVER")
sleep 1
kill -0 "$SERVER"
host_test e2e_roundtrip -- --ignored
if command -v parec >/dev/null && command -v pw-cli >/dev/null && pw-cli info 0 >/dev/null 2>&1 && pactl info >/dev/null 2>&1; then
  step "麦克风转发、断线与卸载清理（PipeWire）"
  host_test e2e_mic -- --ignored
  host_test native_mic_cleanup -- --ignored
fi
kill "$SERVER"
wait "$SERVER" 2>/dev/null || true
unset 'PIDS[-1]'
# 这个测试自己启动/重启服务器
host_test e2e_reconnect -- --ignored
host_test e2e_two_relays -- --ignored

step "网页控制台前端"
cd "$ROOT/web/ui"
[ -d node_modules ] || npm ci --no-audit --no-fund
npm test

step "全部通过"
