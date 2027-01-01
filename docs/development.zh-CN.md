# 开发

[← 返回 README](../README.zh-CN.md) · [English](development.md)

## 本地文件

仓库内标准 Cargo 构建把中转和网页控制台的数据分别放在 `data/relay/`、`data/web/`，与 debug 或 release 无关。这里有**私钥**，不是构建产物。隔离测试时请分别为 `AIRHAND_RELAY_DATA_DIR`、`AIRHAND_WEB_DATA_DIR` 指定独立的绝对路径。[单文件覆盖项](storage.zh-CN.md#中转服务器与网页控制台)优先，请先清除继承的覆盖项。

构建依赖放在 `target/airhand-cache/`，发布包放在 `dist/`。`python tools/artifacts.py` 准备 `artifacts/{screenshots,benchmarks,reports,logs}/`。分享前请检查有无隐私信息。

`python tools/clean-test-data.py` 可预览 `target/test-tmp` 和系统临时目录中的旧测试数据库。确认测试已停止后，追加 `--apply --tests-stopped` 只删除能识别且超过一天的测试目录。遇到未知文件会跳过，不扫描服务数据目录。

## 测试

`.github/workflows/` 的 `core.yml`、`web.yml`、`desktop.yml`、`mobile.yml` 分别检查共享协议与中转、网页、三种桌面平台和移动端。可以按改动路径在 PR 上触发，也能手动运行。桌面检查包括 release 测试目标的编译；Linux 的 `bash tools/linux-test.sh --ci` 只跑独立 D-Bus、Xvfb 和软件 GL 下的用例。移动端检查包括 Android JNI 导出与 JVM 调用、iOS 模拟器测试和未签名设备包构建。实际系统快捷键、游戏输入、硬件解码和安装升级仍需真机验证。

这里列的是测试方法，不代表已在各平台验证。桌面应用和五个桌面专用 crate 共用 `desktop/` 工作区和 `desktop/Cargo.lock`。仓库根目录的 `cargo test` 覆盖共享库和中转服务器，**不覆盖**桌面和网页工作区。依赖见[构建](building.zh-CN.md#依赖)。集成测试可能采集桌面、注入键鼠、替换剪贴板内容、播放声音、静音或连接设备，请使用专用测试机或测试账户。

```bash
# 在仓库根目录运行：桌面连接策略、编解码能力协商与设备备份
cargo test --locked -p airhand-link --lib controller::policy::tests
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-profile --lib tests::backup::

# 桌面工作区
cargo test --locked --manifest-path desktop/Cargo.toml --workspace --exclude airhand-host
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-host --lib
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-updater --features runtime
```

**打包检查**（在仓库根目录运行）：

- `node --test .github/scripts/set-version.test.mjs` 检查版本号同步。只想查看当前桌面版版本号、不修改文件时，用 `node .github/scripts/set-version.mjs --print`。
- Windows 上的 `node packaging/windows/test.mjs` 用模拟的应用命令做隔离检查，不运行安装程序、不装驱动，也不操作真实服务。虚拟机上的验证另见 [Windows 安装包检查清单](../packaging/windows/README.md#validation)。
- Debian 构建机上用 `python3 .github/scripts/check-packaging.py` 检查发布元数据、脚本语法和打包样例。需要打包工具和 PyYAML。它不验证 GPUI 应用、macOS 授权或真实系统升级。

下面的命令按注释切换目录。在对应平台上单独运行标记为忽略的测试。注意核对执行的测试数量：名称过滤器没有匹配任何测试也可能返回成功。

```bash
# 仓库根目录：路径、协议、链路库、手机核心、终端、中转服务器（调试构建检查加锁顺序，见 server/src/broker/lock.rs）
cargo test --locked
# 中转服务器关闭默认的 client 特性，只用 airhand-link 的 wire 和 udp 模块。
cargo test --locked -p airhand-link --no-default-features

# 无服务器：单帧在途，从被控端队列到控制端解密交付；不含采集、编解码和显示
cargo test --locked --release -p airhand-link --lib -- --ignored --exact lan::tests::lan_video_bench --nocapture
# 在可信私网上短暂监听随机 UDP 端口，不启动中转，不采集真实屏幕
cargo test --locked -p airhand-mobile --test multi_relay -- --ignored --exact e2e_mobile_lan_pair_and_reconnect
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-host --lib -- --ignored --exact e2e::e2e_lan_only_host

# crates/airhand-proto/fuzz/：信令握手、信令消息和会话头；
# 需要 nightly 和 cargo-fuzz
cargo +nightly fuzz run signal    # 还有 hello、session_header

# web/：网页控制台（WebSocket 协议、访问密码、HTTPS 证书）
cargo test --locked

# web/ui/：网页界面（抖动缓冲和音画同步仿真、H.264 格式转换、界面文案）
npm ci
npm test

# desktop/host/：被控端（编码器含硬件探测、Opus 打包、格式转换等）
# 装了 ffmpeg 的话，ltr_recovery_decodes_without_the_lost_frames 还会用它检查长期参考帧恢复解出来的画面和不丢帧时逐位相同
cargo test --lib
# 每个硬件编码器的长期参考帧报告了什么（调查新显卡用）
cargo test --lib ltr_probe -- --ignored --nocapture
# 声音环回采集（需要声音输出设备，会以 -60 dBFS 播放 1.5 秒测试音，几乎听不见）
cargo test --lib loopback_captures_tone -- --ignored --nocapture
# 被控端静音（临时静音默认输出，单独运行）：多会话释放后恢复；Windows 11 / Linux 下静音期间仍能采集测试音
cargo test --lib mute_until_last_session_leaves -- --ignored
cargo test --lib muted_output_still_captures_tone -- --ignored --nocapture
# Windows：两个会话经 usbip-win2 共用一套 USB 键鼠，最后一个会话结束后拔掉（不发送按键或移动）
cargo test --lib plugs_one_keyboard_and_mouse -- --ignored --nocapture
# Windows：控制端的麦克风写进经 airhand-dock 插上的 USB 麦克风（要装好 usbip-win2），从它的录音设备录回 1 kHz 的声音；
# 关掉之后还插着，会话结束了才拔掉。AIRHAND_TEST_MIC_SERIAL=<新的序列号> 当作这台电脑没见过的麦克风（Windows 要先装好它）
cargo test --lib mic_reaches_airhand_microphone -- --ignored --nocapture
# 经 airhand-dock 插上、拔掉一个虚拟的 Xbox 360 手柄（Windows 要装好 usbip-win2；Linux 要 root 或者能用 /dev/uinput）
cargo test --lib plugs_a_virtual_gamepad -- --ignored --nocapture
# macOS 14.2+ / Linux（PipeWire、pactl）：检查强退后的清理、断开和转发期间卸载
cargo test --lib native_mic_cleanup -- --ignored --nocapture
# Windows：列出现在的显示器、哪些是虚拟显示器、本机主显示器的分辨率（只读，不改显示设置）
cargo test --lib list_displays -- --ignored --nocapture
# Windows 10 2004+ 已解锁桌面：仅遮盖测试窗口，检查黑底和图片在本机可见、DXGI 和鼠标命中仍是下层窗口，不拦截键鼠
cargo test --lib privacy_screen_is_not_captured -- --ignored --nocapture
# macOS 防窥：主显示器调黑 1 秒，读回来是黑的、恢复之后不是；调黑时采集到的画面不变（需要屏幕录制权限）。本机屏幕会黑一下
cargo test --lib blanks_and_restores -- --ignored --nocapture
cargo test --lib gamma_is_not_captured -- --ignored --nocapture

# 手机核心（Android 和 iOS 共用，crates/airhand-mobile：在途控制、关键帧、声音分发、命令格式）在仓库根目录的 cargo test 里
# ios/：Swift 单元测试（协议样例、Annex-B、AV1、Opus、抖动缓冲、手势），以及模拟器里的端到端测试，见 docs/ios.zh-CN.md 的“测试”
xcodebuild -project Airhand.xcodeproj -scheme Airhand -sdk iphonesimulator -destination 'platform=iOS Simulator,name=iPhone 17' test
# android/：手势（触控板 / 触屏 / 多点触摸 / 直通）、键盘、控制码、文案（Rust 的每种问题 / 提示 / 系统操作都有中英文文案）
./gradlew testDebugUnitTest -Pairhand.abis=x86_64
```

测试 Android 被控端不需要第二台手机：`android/native` 里有一个协议级的控制端，在电脑上连上手机的控制码，统计画面 / 声音，还可以点一下、打字。每次运行都是新的控制端身份，所以要带上手机“共享本机”页里的配对码：

```bash
# android/native/（模拟器里的应用把服务器设为 10.0.2.2:4433 就能连到本机的服务器）
cargo run --example probe -- <手机的控制码> 8 --tap 0.5,0.5 --text hello --audio --pairing <配对码>
# 多点触摸和系统操作：双指张开、打开快捷设置
cargo run --example probe -- <手机的控制码> 6 --pinch --action QuickSettings --pairing <配对码>
```

macOS 上，屏幕 / 声音采集（`sck_capture`、`loopback_captures_tone`、端到端测试里的画面和声音）和键鼠注入（`mac_move_to_center`）的测试需要先在“系统设置 → 隐私与安全性”里给运行测试的终端授予“屏幕与系统录音”和“辅助功能”权限。没有权限时 `sck_capture`、`loopback_captures_tone`、`mac_move_to_center` 会直接跳过；端到端测试会检查被控端发来的是“缺少权限”的提示而不是“采集失败”，然后跳过画面和声音的检查（剪贴板、Ping、断开等其余部分照常检查）。

端到端测试（真实服务器、带屏幕采集和编码的真实被控端、协议级控制端）：

```bash
# 仓库根目录：在本机回环地址启动专门的测试中转，单独存放数据
export AIRHAND_SERVER=127.0.0.1:4433 AIRHAND_SERVER_FP=
cargo build -p airhand-server
test_dir=$(mktemp -d) || exit 1
env -u AIRHAND_DB -u AIRHAND_CERT -u AIRHAND_KEY \
  AIRHAND_LISTEN=127.0.0.1:4433 AIRHAND_RELAY_DATA_DIR="$test_dir/relay" ./target/debug/airhand-server &

# 在同一个终端中切换目录
cd desktop/host
cargo test --lib e2e_roundtrip -- --ignored --nocapture   # 视频帧流/ 编码切换 / 剪贴板 / 声音 / Ping / 断开
cargo test --lib e2e_reconnect -- --ignored --nocapture   # 服务器重启后取回控制码、更换控制码
cargo test --lib e2e_two_relays -- --ignored --nocapture  # 两个独立的本地中转，按服务器下线、恢复、换码和移除，不采集桌面
cargo test --lib e2e_multi_display -- --ignored --nocapture  # 同时看两个显示器、再改回只看一个（只有一个显示器时跳过）
cargo test --lib e2e_mic -- --ignored --nocapture         # 从录音设备录回 1 kHz。Mac 用系统 Swift 工具，Linux 用 pipewire-pulse 和 parec，Windows 要装好 usbip-win2
cargo test --lib e2e_camera -- --ignored --nocapture      # Windows + usbip-win2 + FFmpeg：合成 JPEG 经控制端、中转、被控端，到 Airhand Camera 读回
cargo test --lib e2e_terminal -- --ignored --nocapture    # 远程终端：关掉时被拒绝，打开后跑一条命令、退出
```

剪贴板里的文件用的是本机真的剪贴板，测试会换掉剪贴板里的东西，所以也默认跳过（一个一个跑）：

```bash
# desktop/clipboard/（都会替换当前剪贴板；Linux 可在命令前加 xvfb-run -a，使用隔离的剪贴板）
cargo test --lib system_clipboard_roundtrips_a_bitmap -- --ignored
cargo test --lib clipfiles -- --ignored --test-threads=1
# Windows：虚拟文件放进剪贴板，再让资源管理器真的粘贴到一个临时目录（explorer_pastes_the_virtual_files）
# Linux：要 FUSE 和 X11（WSLg 也行），挂载之后读文件、看剪贴板里的 text/uri-list
```

### DualSense 震动排查

在仓库根目录运行。Mac 测试直接编译项目里的音频回调和 HID 代码，默认不访问硬件。加 `--device` 前先关闭原生透传，USB 连接一只标准 DualSense，静放在桌上。手柄会短震几次。

```sh
clang -std=gnu11 -fobjc-arc -fblocks desktop/tests/dualsense-playback.m \
  -framework Foundation -framework CoreFoundation -framework CoreAudio -framework AudioToolbox \
  -framework AudioUnit -framework AVFoundation -framework IOKit -o /tmp/airhand-ds-test
/tmp/airhand-ds-test
/tmp/airhand-ds-test --device
```

真机测试会先发送普通或增强震动，再发停止包，随后直接播放 ch2 或 ch3 的触觉音频。比较每段和静止时的加速度变化均方根值。应当看到 HID 和两个 PCM 段都明显高于静止值。此测试不经过 Windows 或网络。

在 Windows 控制端也可以直接验证 USB 真机。关闭原生透传，静置一只 USB 手柄。第一条测试会读取 HID 特征报告并短震，比较静止、传统震动、增强震动和两路 PCM 的加速度变化。第二条测试仅在允许录音时运行，会打开手柄麦克风约 300 毫秒，只统计帧数，随后丢弃音频。

```powershell
cargo test --manifest-path desktop/Cargo.toml windows_wired_haptics -- --ignored --nocapture
cargo test --manifest-path desktop/Cargo.toml windows_wired_microphone -- --ignored --nocapture
```

在 Windows 被控端验证远程效果时，从控制端启用原生透传并保持会话在前台。安装 [uv](https://docs.astral.sh/uv/) 后，在游戏和 Steam 退出时分别运行前两条命令。第三条命令只观察手柄播放设备，运行期间在 Steam 中点“呼叫”或在游戏里触发震动。

```powershell
uv run tools/probe-dualsense.py hid
uv run tools/probe-dualsense.py pcm
uv run tools/probe-dualsense.py watch
```

`hid` 依次测传统和增强震动的左右马达。`pcm` 先清除模拟震动模式，按 ch0–3 顺序播放，前两路用于耳机或扬声器，后两路用于触觉。`watch` 记录 30 秒的活动音频会话和设备总峰值，无法判断单个声道或 HID 报告。

## 调试工具

```bash
# 仓库根目录：只启动控制端，不启动新的被控端或服务
RUST_LOG=debug cargo run --locked --manifest-path desktop/Cargo.toml -- --controller
# 显式在进程内共享当前桌面（普通用户；不要同时运行其他被控端）
cargo run --locked --manifest-path desktop/Cargo.toml -- --host
# 浏览器音画同步实测（被控端播放闪白 + 短音，用法见脚本开头）
node web/ui/scripts/measure-avsync.mjs <控制码> [配对码]

# 在同一台机器上调试控制端时，也可以选择交互终端里的无界面被控端
#（请在控制端静音，否则播放出的声音会被再次采集，形成回声）
cargo run --locked --release --manifest-path desktop/Cargo.toml -p airhand-host -- --serve   # Windows/Linux: codes, rotate <host:port>, disconnect, quit
# 编码性能测试（抓真实屏幕，对比各编码器）
cargo run --locked --release --manifest-path desktop/Cargo.toml -p airhand-host --example encode_bench
# macOS：远程控制时暂停隔空投送的组件（desktop/host/src/awdl/helper.c，以 root 运行）的日志。
# 在 desktop/host/ 下用普通用户运行 cargo test --lib awdl 检查协议。
log stream --predicate 'subsystem == "app.airhand.awdl"' --level debug

# macOS 登录项（#194）：从“应用程序”运行打包的 Airhand.app，启动完成后只留菜单栏图标。
# 空闲时不应每隔约 2 秒就出现一批读取。停在“共享本机”不操作时再测一次，结果应相同。
sudo fs_usage -w -f filesys -t 30 backgroundtaskmanagementd | grep -F 'Contents/MacOS/airhand'
```

在 macOS 系统设置中关掉 Airhand 的“登录时打开”，切回 Airhand 的本机设置，确认开关随之关闭，重启 Airhand 后也不会自行打开。验证登录项要用放在“应用程序”里的打包版，不能用 `cargo run` 启动的程序。

测画面流畅度或音画同步时请用 release 构建：被控端回退到 CPU 缩放时，调试构建从 4K 缩到 1080p 每帧可能要约 0.5 秒。

**原生播放**：区分收帧、解码和提交显示。在目标系统上检查缩放、光标对齐、全屏、多屏布局和重连，不要用 [Windows 播放基准](native-playback.md)推断 macOS 或 Linux 的 GPU 表现。

无需采集真实桌面也能测试桌面和手机控制端。启动本机测试中转后，在**仓库根目录**运行 `crates/airhand-mobile/examples/synthetic_host.rs`：

```bash
cargo run --locked --release -p airhand-mobile --features synthetic-host --example synthetic_host -- --server 127.0.0.1:4433
```

调试构建用 `--controller` 启动时，可将 `AIRHAND_TEST_PROFILE` 设为新建私有目录的绝对路径、`AIRHAND_SERVER` 设为本机回环地址和端口。这样会隔离桌面版文件。测试资料不能用来共享桌面，也不隔离系统设备。

## 调试 Windows 服务

先在已解锁的普通用户桌面测试两种窗口采集路径和终端助手（PowerShell，仓库根目录）。用当前用户的令牌启动实际的助手，不注册或停止服务。采集测试只使用测试自己的窗口，检查完全遮挡、同尺寸更新、调整大小、窗口身份不符和退出：

```powershell
# 下载、解包和验签，仅用临时目录，不运行第三方程序
cargo test --locked --manifest-path desktop/Cargo.toml --bin airhand verify_official_packages_without_installing -- --ignored
# AIRHAND_TEST_CONPTY 指向已安装的增强包目录
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-host --lib optional_conpty_forwards_tui_requests -- --ignored
cargo build --locked --manifest-path desktop/Cargo.toml -p airhand-host --bin airhand-host
$env:AIRHAND_TEST_EXE = (Resolve-Path .\desktop\target\debug\airhand-host.exe).Path
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-host --lib -- window_capture_ terminal_helper_runs_a_shell --ignored --test-threads=1
```

验证实际服务时，在为所有用户安装的被控端登录 Windows，打开两个测试窗口。连接远程应用，检查选择、切换、锁屏后重新选择和断开；`--agent` 应以 SYSTEM 运行，`--capture-window` 以登录用户运行，结束采集后退出。桌面连接仍应能显示锁屏。

未安装的 `desktop\target\debug\airhand.exe` 默认使用 `--controller`。加 `--host` 测的是普通用户进程，**不是** SYSTEM 服务。验证服务安装、升级和卸载时，请在隔离的 Windows 测试机上使用 `node packaging/windows/build.mjs` 生成的[原生安装包](building.zh-CN.md#windows-说明)。不要把普通用户可写的构建目录里的程序注册为系统服务。

服务和被控端的日志用 `OutputDebugString` 输出：以管理员身份运行 Sysinternals 的 DebugView，勾选 Capture → Capture Global Win32。要改日志级别，在 `HKLM\SYSTEM\CurrentControlSet\Services\Airhand` 下新建多字符串值 `Environment`，写入 `AIRHAND_LOG=debug`，然后重启服务。

验证 Windows 快速启动（#105）：在为所有用户安装的电脑上启用 Windows 快速启动，关闭 Airhand 的**开机自动启动**。分别在托盘仍运行和已选**退出 Airhand** 两种情况下，从开始菜单关机再开机（不是重启）。登录前、登录后都用已配对的设备尝试连接，应始终连不上；登录后 `Get-Service Airhand` 应显示 `Stopped`。手动打开 Airhand 后应能连接，锁屏不影响连接。再打开开机自动启动，关机再开机，登录前应可连接。

## 网页控制台

从仓库根目录开始，先构建 React 界面（`airhand-web-ui`），再启动 Rust 服务（`airhand-web`）。服务要在 `web/` 里运行，才能按 `AIRHAND_WEB_ROOT` 的默认值 `ui/dist` 找到网页。这里只能放公开的静态文件，不能放链接或私有数据：

```bash
(cd web/ui && npm ci && npm run build)
cd web && AIRHAND_WEB_LISTEN=127.0.0.1:8080 cargo run --locked
```

打开 `http://localhost:8080`（默认中转地址为 `127.0.0.1:4433`）。要实时预览界面修改，在另一个终端的 `web/ui/` 里运行 `npm run dev`，打开 `http://localhost:1420`。Vite 会把 `/ws` 转给 Rust 服务。用 [Docker](deploy.zh-CN.md#网页控制台docker) 时，在 `web/` 运行 Compose，镜像构建包含界面和服务。

`web/src/protocol.rs` 实现浏览器专用的 WebSocket 协议，`web/ui/src/lib/browser.ts` 负责连接同源服务与剪贴板同步。浏览器偏好由 `store.ts` 和 `theme.ts` 管理。原生桌面程序在 `desktop/src/controller.rs` 里直接调用 `airhand-link`。

## Linux / WSL

`bash tools/linux-test.sh` 运行部分单元、X11、声音、端到端和网页前端测试。具体依赖和跳过条件见脚本。Xvfb 隔离 X11 窗口和输入，**不隔离**系统音频设备。需要 `xvfb` 和 `x11-apps`。这些测试不能代替安装包或原生 GPU 呈现验证。

在登录的 Wayland 桌面上，从 `desktop/host/` 运行 `cargo test --lib wayland_capture -- --ignored --nocapture`，在系统提示里选一块屏并允许共享。测试打印门户授予的设备和实际首帧尺寸，不发送输入。启动本地中转服务器后，还可以在同一桌面运行 `cargo test --lib e2e_roundtrip -- --ignored --nocapture` 验证授权、编码和传输（Wayland 下跳过剪贴板检查）。用另一个控制端实测时，检查拒绝不会反复弹窗、缩放后鼠标位置准确、从系统停止共享后控制端断开。

`cargo test --lib portal_restore -- --ignored` 使用私有 `dbus-daemon` 和模拟门户检查授权参数及令牌轮换。`cargo test --lib wlr_headless -- --ignored` 需要 `sway` 和 `swaymsg`，在单独启动的无头桌面上检查双屏、缩放、仅观看、键鼠和布局变化，不操作当前桌面。

在 Windows 上可以用 WSL2（Ubuntu 24.04 测过，WSLg 自带 PulseAudio）：

```bash
# 先把仓库复制到 WSL 自己的磁盘上（在 /mnt/c、/mnt/d 下编译慢很多）
rsync -a --exclude target --exclude node_modules --exclude .env --exclude /data/ \
  --exclude /web/data/ --exclude /artifacts/ --exclude /dist/ /mnt/<盘符>/<仓库路径>/airhand/ ~/airhand/
cd ~/airhand && bash tools/linux-test.sh
```

- WSLg 图形驱动可用时，可用 `cargo run --locked --manifest-path desktop/Cargo.toml -- --controller` 试运行原生控制端。Linux GPU 路径仍需在目标桌面上验证
- 隔离测试: `cd desktop/host && xvfb-run -a cargo test --lib x11_ -- --ignored --test-threads=1`
- WSL2 默认是 NAT 网络：Windows 上的程序要通过 WSL 的 IP（`ip addr show eth0`）连 WSL 里的服务器，例如 `AIRHAND_SERVER=172.30.x.x:4433`

## 约定

### PR 标题

PR 用 squash 合并，PR 标题就是 main 上的提交标题，也是发布说明里的那一行。标题按 [Conventional Commits](https://www.conventionalcommits.org/zh-hans/) 的格式写（`.github/workflows/pr-title.yml` 会检查），尽量用英文。

```text
type(scope): subject

fix(macos): keep the picture sharp after closing the lid
feat(android): copy crash logs from settings
feat(android,ios): add a privacy mode switch
feat(proto)!: bump SIGNAL_VERSION to 11
ci: build all platforms when a tag is pushed
```

- **type**：`feat`（新功能）、`fix`（修复）、`perf`（性能）、`refactor`（重构）、`docs`、`test`、`build`、`ci`、`chore`、`style`、`revert`
- **scope**（可省略，多个用逗号隔开）：

  | scope | 范围 |
  |---|---|
  | `windows`、`macos`、`linux` | 只和这个系统有关的桌面端代码（被控端或控制端） |
  | `android`、`ios` | Android / iOS 应用 |
  | `desktop` | 原生 GPUI 应用（`desktop/`）、托盘和打包 |
  | `host`、`player`、`profile` | 桌面被控端、原生播放、按用户保存的控制端资料 |
  | `terminal` | 远程终端与共用的原生终端核心 |
  | `paths` | 存储路径与文件权限（`crates/airhand-paths`） |
  | `web` | 网页界面（`web/ui/`）和网页控制台服务（`web/`） |
  | `server` | 中转服务器（`server/`） |
  | `proto`、`link`、`mobile` | `crates/airhand-proto`、`crates/airhand-link`、`crates/airhand-mobile` |
  | `clipboard`、`privacy`、`audio`、`video`、`input`、`update` | 跨平台的功能：剪贴板和复制文件、防窥模式、声音和麦克风、采集 / 编码 / 显示、键盘 / 鼠标 / 触控、自动更新 |
  | `deps` | 依赖更新 |

- **subject**：写用户能感觉到的变化，而不是怎么改的；用祈使句，除了以名称开头（`fix(windows): HDR capture …`）都用小写开头，结尾不加句号
- **破坏性改动**（比如提升协议版本号）在冒号前加 `!`
- 合并别人的 PR 时，可以在点 *Squash and merge* 之前先改标题；改了标题检查会重新运行

### 协议版本

有两个版本号（`crates/airhand-proto/src/lib.rs`），分别精确校验，不做版本区间或协议能力位协商：

- `SIGNAL_VERSION`（10）：客户端和中转交换 `ClientHello` / `ServerHello`，各报一个版本。不同就不处理后续请求。
- `SESSION_VERSION`（1）：被控端和控制端在端到端握手里校验，中转不看。不匹配就不建立会话。

v10 开发阶段可能调整线上格式。测试或部署时，请从同一版源码构建中转、桌面、Android、iOS 和网页服务。编解码约定见[协议的演进](architecture.zh-CN.md#协议的演进)。

中转延迟基准（本机回环，真实 QUIC，不包含编解码）：

```bash
cargo test --release -p airhand-server relay_video_bench -- --ignored --nocapture
```

### 一份协议，四份实现

`crates/airhand-proto/tests/v10.rs` 固定当前 v10 的握手、流头、控制消息和媒体包头的线上字节。

Rust、网页控制台（TypeScript）、Android（Kotlin）和 iOS（Swift）用同一套格式：媒体包（`crates/airhand-proto/src/media.rs`）、输入事件、界面命令、连接选项（`airhand_link::controller::Command`、`ConnectOptions`）。网页、手机界面和 Rust 之间的 JSON 全都是 camelCase：字段名、枚举值（`"h264"`、`"android"`、`"quickSettings"`），带字段的联合类型用一个字段标明是哪一种（命令 `cmd`、事件和输入 `type`、问题和提示 `kind`）。`crates/airhand-link/tests/protocol.json` 是 Rust 测试生成的样例；`npm test`（`tests/protocol.test.ts`）、`./gradlew testDebugUnitTest`（`ProtocolTest`）和 iOS 的 `xcodebuild test`（`ios/Tests/ProtocolTests.swift`）用同一个文件检查各自的解析和拼装。改了格式之后用 `AIRHAND_UPDATE_FIXTURES=1 cargo test -p airhand-link --test protocol` 重新生成，再让另外三边的测试通过。

`web/ui/tests/protocol-contract.ts` 由同一 Rust 测试生成字面量，并用 `satisfies` 和正式的 TypeScript 类型检查每个字段；`npm test` 会先运行 `tsc`。它不能替换成 `JSON.parse()` 后的类型标注，因为 `any` 会绕过检查。

### 消息是类型，不是文字

凡是经过网络、或者从 Rust 端传给界面、可能显示给用户的内容，都是枚举（`ConnectError`、`Notice`、`ByeReason`、`Problem` 等），由界面按用户的语言变成文字：

- 原生桌面端和托盘的文案随 `desktop/src/` 里的 Rust 界面维护
- 网页控制台的文案在 `web/ui/src/locales/zh.ts`（全部词条以它为准）和 `en.ts`。`web/ui/` 下的 `npm test` 检查网页端的 `Problem` / `NoticeView` 文案覆盖，不检查原生界面
- Android 的文案在 `android/app/src/main/res/values/strings.xml`（英文，默认）和 `values-zh/strings.xml`，类型和文案的对应关系在 `Messages.kt`。Rust 的 `Problem` / `NoticeView` 在 Android 上没有文案、带 `detail` 的文案没有显示它、或者两种语言的词条和参数不一致时，`./gradlew testDebugUnitTest` 会失败（`MessagesTest`）
- 日志和内部错误一律用英文

### 图标

各端共用 `assets/icon.svg` 源文件，网页界面也直接使用它，不要在 `web/ui/public/` 里另存一份。修改后同步更新 `assets/icons/` 里的 `icon.ico`、`icon.icns`、`32x32.png`、`64x64.png`、`128x128.png`、`256x256.png` 和 `512x512.png`。托盘和 Linux 安装包共用 `assets/icons/32x32.png`。请在对应系统上检查打包后的应用和托盘图标。
