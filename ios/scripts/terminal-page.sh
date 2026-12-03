#!/bin/bash
# 远程终端的页面（client/mobile-terminal）加上 xterm.js（从 client/node_modules 拷，和桌面控制台同一个版本），
# 拷进 App 的 terminal 文件夹（Airhand/Terminal/TerminalWebView.swift 从那里打开）。
#
# Xcode 的构建阶段调用（project.yml 的 postCompileScripts），也可以手动运行：terminal-page.sh <输出目录>。
# 先在 client 里 npm ci（或者 npm install）。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CLIENT="$HERE/../client"
XTERM="$CLIENT/node_modules/@xterm"
OUT="${1:-${TARGET_BUILD_DIR:?}/${UNLOCALIZED_RESOURCES_FOLDER_PATH:?}/terminal}"

for f in "$XTERM/xterm/lib/xterm.js" "$XTERM/xterm/css/xterm.css" "$XTERM/addon-unicode11/lib/addon-unicode11.js"; do
  if [ ! -f "$f" ]; then
    echo "error: the remote terminal page needs xterm.js from client/node_modules: run \`npm ci\` in client/ first (missing $f)" >&2
    exit 1
  fi
done

rm -rf "$OUT"
mkdir -p "$OUT"
cp "$CLIENT/mobile-terminal/"*.html "$CLIENT/mobile-terminal/"*.js "$OUT/"
cp "$XTERM/xterm/css/xterm.css" "$OUT/"
# 没有拷 .map：去掉指向它的注释
for f in "$XTERM/xterm/lib/xterm.js" "$XTERM/addon-unicode11/lib/addon-unicode11.js"; do
  sed '/^\/\/# sourceMappingURL=/d' "$f" > "$OUT/$(basename "$f")"
done
