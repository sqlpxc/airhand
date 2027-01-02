# Airhand 原生桌面控制台

[English](#english) · [返回项目](../README.zh-CN.md)

原生桌面应用的入口是 `desktop/src/main.rs`。Rust / GPUI Kit 直接使用 Airhand 链路和原生播放器，运行时不启动浏览器内核，不需要 Node.js。Windows 安装包中的 `airhand.exe` 同时是控制台、托盘、服务、会话代理和辅助进程的入口，权限和生命周期按启动角色隔离。

## 运行

在仓库根目录运行：

```sh
cargo run --locked --manifest-path desktop/Cargo.toml
```

使用 Rust 1.100 或更高版本、C/C++ 工具链、CMake 和 Perl。x86-64 建议安装 NASM，便于 OpenH264 / libaom 启用汇编优化。Windows 使用 MSVC、Windows SDK 和 D3D11；HEVC / AV1 硬件解码需要对应的系统视频扩展。macOS 需要 Xcode 命令行工具。Linux 需要 GPUI 的 [X11/Wayland 依赖](https://gpui.rs/docs/platforms/linux/)、ALSA 和 GStreamer 1.22+。例如 Ubuntu 24.04：

```sh
sudo apt install build-essential cmake pkg-config nasm perl libfontconfig-dev libvulkan1 \
  libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev \
  libasound2-dev libpulse-dev libpipewire-0.3-dev libglib2.0-dev libsdl2-dev \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  gstreamer1.0-plugins-base gstreamer1.0-plugins-bad gstreamer1.0-gl gstreamer1.0-libav
```

点击右上角的服务器名称或地址，可以查看连接状态、切换快速连接使用的服务器，或选择「管理服务器…」进入「设置 → 连接与服务器」。在这里填写 `host:port` 和证书 SHA-256 指纹。未指定地址时默认 `127.0.0.1:4433`。`AIRHAND_SERVER` 和 `AIRHAND_SERVER_FP` 在编译时提供初始值，运行时设置则只覆盖本次启动的控制端。未设置指纹时首次连接会记住证书，请先独立核实指纹。

- **快速连接**：输入 6 位控制码，选择连接方式，点「连接」或按回车。远控和仅观看在独立于控制台的会话窗口中打开，每个连接在自己的标签内配对。
- **会话标签**：左右拖动排序，拖离标签栏可拆成独立窗口，把标签拖到另一个会话窗口可合并。左侧「总览」包含已拆出的会话，点击预览切换到对应标签。关闭标签只断开该连接；关闭窗口会断开其中的所有标签。
- **窗口与外观**：拖动标题栏空白处移动窗口，点 Airhand 旁的按钮收起或展开侧栏。主窗口和配对窗口默认使用系统毛玻璃效果，透明度取决于系统设置。为避免拖动卡顿，Windows 10 和 Windows 11 21H2 改用跟随明暗主题的不透明渐变背景。在「设置 → 通用」可切换界面语言和明暗主题，或开启「减少动态效果」。
- **我的设备**：左侧选设备，右侧直接打开远程控制、仅观看、终端、远程应用或扩展屏。设备偏好按「服务器 + 控制码」保存，画面、输入、防窥、对方扬声器、选路、本机声音、扩展屏尺寸与位置分别设置。分辨率上限不会改变扩展屏物理尺寸。设备操作不覆盖临时连接的草稿。
- **画面设置**：新连接默认 **RIV**，手动偏好优先。在「画面 → 高级参数」也可选择 AV1、HEVC、H.264 或 AV1 真彩（4:4:4）。`airhand-link` 根据被控端的编码能力和本机解码能力协商，不支持所选格式时回退到 H.264。RIV 的视频层单独协商，必要时可退到纯无损桌面。连接后点工具栏的「画质」调整本次会话的画质和本地缩放。
- **多屏**：在「显示器」选择单屏或拼接显示。拼接时可在「在单独窗口查看」下打开其中一路，与会话窗口共用同一连接。
- **会话**：在「设置 → 会话」选择连接后全屏、剪贴板同步、系统快捷键（Windows）和鼠标模式。「我的设备 → 控制与隐私」可以单独设置或恢复跟随全局。用工具栏切换全屏，未接管键盘时也可按 F11。点击屏幕编号轮换单屏；「拼接」按远端显示器的真实位置和大小组合，最多四路，受对方上限约束。重叠显示器横向排列。工具栏中的帧率来自会话统计，Windows 上「GPU 直显 / 内存帧」表示第 0 路最后成功呈现的实际路径。远程终端使用 `Ctrl+Shift+V` / `Cmd+V` 粘贴。
- **剪贴板**：「更多 → 单次粘贴」只把本机剪贴板里的文字输入到远端，不改变同步开关。新远控窗口取得控制权限和画面后默认同步新复制的文字、图片和文件。在「更多 → 同步剪贴板」直接开关，同一窗口重连保留选择。切到资源管理器等其他应用时仍会同步，文件在粘贴时按需传输；Linux 需 FUSE，macOS 在工具栏选择「接收文件到…」。切到另一 Airhand 窗口、改为仅观看或断线时停止同步。
- **鼠标**：默认「自动」，点击画面后才允许按需锁定。「桌面」始终使用本地指针，不锁定；「游戏」锁定鼠标，由对方显示光标。详见[鼠标](../docs/usage.zh-CN.md#鼠标)。
- **键盘**：在工具栏的「键盘 → 自定义快捷键与映射」中添加全局或单设备规则。触发键留空即可创建纯按钮，最多固定两项到宽屏横向工具栏。映射保存在控制端 `preferences/keymaps.json`，不会随设备 JSON 导入。Windows 接管时按物理键位转发，包括 Win、Esc、F11 和小键盘。
- **暂停接管**：单独按住 `Ctrl+Alt+Shift` 0.8 秒暂停当前的键盘接管和鼠标锁定，不退出游戏模式或全屏，不停止手柄。左键点击画面恢复，这次点击不发往远端。窗口失焦时自动松开按键、解除鼠标锁定并暂停手柄输入和振动。
- **[终端](../docs/usage.zh-CN.md#远程终端)**：点「＋ 新建终端」在同一窗口打开最多 8 个标签，双击标签改名，Ctrl+Tab 切换。断开会保留全部程序；「结束终端」只停止当前标签中的程序。在「共享本机 → 本机终端」可只读查看和管理其他设备在本机打开的终端。
- **声音**：点击工具栏的扬声器切换本机播放。远控时，若对方支持，可在「更多 → 外设与输出」中单独开启「静音对方扬声器」。
- **[Airhand Screen → OBS](../docs/usage.zh-CN.md#airhand-screen-输出到-obs)**：Windows / Linux 原生控制端可在「更多 → 外设与输出」中手动开启，再在本机 OBS 中选择 **Airhand Screen** 视频采集设备。仅输出第 0 路画面，不合并多屏。需在控制端安装 USB/IP 驱动，使用时可能从 GPU 回读画面。
- **外设转发**：在可交互的会话中打开**更多 → 外设与输出**，按需开启。收起面板、切换标签或最小化窗口不会关闭这些开关。默认麦克风通过 Opus 持续转发；Windows 仅在对方使用虚拟摄像头时打开本机第一台摄像头（720p JPEG）。手柄最多四个，分别用 XInput、GameController 和 SDL2 采集，切回前台后恢复输入和振动。对方需要相应驱动和权限。手动关闭、改为仅观看或断开连接时停止转发。

## 原生被控端

```sh
# GPUI 主窗口直接共享本机，关闭主窗口即停止
cargo run --locked --manifest-path desktop/Cargo.toml -- --host
# Windows / Linux：不启动任何 GUI 的前台被控端，必须在交互终端运行
cargo run --locked --release --manifest-path desktop/Cargo.toml -p airhand-host -- --serve
```

**未安装的开发构建**默认只控制其它设备，不会自动共享。`--controller` 明确选择只控制模式，不启动被控端或服务。未安装的 `--host` 是前台共享，关闭主窗口停止；明确使用 `--host --background` 则驻留托盘。`--serve` 仍是单独的交互终端入口：输入 `codes` 按服务器查看号码，`rotate <host:port>` 更换指定服务器的配对码，`disconnect` 断开全部，`quit` 退出。macOS 用 `--host` 保持 AppKit 主循环。

被控身份、配对列表和权限由 `airhand-host` 管理。独立运行时在 [host/config.toml](../docs/usage.zh-CN.md#配置文件) 中为每个 `[[relays]]` 设置 `server`、`fingerprint` 和 `enabled`。构建时的默认值只用于首次创建配置。Windows 独立运行和仅为我安装使用同一用户的被控端目录，不在程序旁保存数据。不要复制服务账户的私钥。没有系统服务时无法控制安全桌面。

## 与托盘一起使用

**安装版**自动使用原生托盘。关闭窗口不会退出被控端；再次启动激活已有窗口。登录项使用 `--background`，仅用户明确退出时请求停止服务；升级和系统注销不等于用户请求停止。没有可用托盘时保留可见窗口，避免留下用户找不到的后台共享进程。

```powershell
# Windows：从仓库根目录构建原生程序和 NSIS 安装包
cargo build --locked --release --manifest-path desktop/Cargo.toml
node packaging/windows/build.mjs
```

见 [Windows 安装程序和故障恢复](../packaging/windows/README.md)、[构建文档](../docs/building.zh-CN.md)。macOS 和 Linux 用 `packaging/macos/build.sh` 和 `packaging/linux/build.sh` 打包。发布时从 `desktop/Cargo.toml` 的 `[workspace.package].version` 读取版本；仅构建时配置更新源的程序才会检查发布。下载和安装需要用户操作。

「共享本机」按服务器管理控制码、配对和活动连接。本机权限、隐私与显示设置作用于整台电脑。Windows 全用户安装使用经会话和可执行文件路径校验的服务管道，共享变更须等待服务确认；用户安装和其他平台使用进程内被控端。

Windows 的[设置 → 组件](../docs/usage.zh-CN.md#本机组件)按需管理 VDD、usbip-win2 和 ConPTY 增强包。它们从各自的 GitHub Releases 获取，不随安装包分发。安装或升级 Airhand 时不会询问或更改组件；卸载时可逐项选择移除，默认保留。

## 配置

`controller/profile.dat` 按用户保存控制端身份、服务器、证书信任、连接默认值、设备、公钥与重连凭证。**被控端密钥不和控制端共用**。重装时请保留控制端资料；要保留本机控制码和配对，请按[卸载说明](../docs/usage.zh-CN.md#卸载)操作。

关闭主窗口不影响已打开的会话保存设备信息。切回主窗口会刷新设备列表；写入时检查快照，避免覆盖其他窗口的修改。所有服务器平级，快速连接记住上次的选择。添加服务器只用于控制其他设备；要同时在多台服务器上接受连接，在「中转服务器」列表中逐台确认「共享本机」。

「设置 → 存储与数据」显示各目录，可清理已过期的未完成下载、重置外观、导出诊断摘要或导入导出设备。设备 JSON 只备份设备信息和偏好，含明文控制码和服务器地址，不含密钥、配对凭据、重连凭证或信任记录。Windows 用当前用户的 DPAPI 保护整个 `profile.dat`，Unix 上目录权限为 `0700`、文件为 `0600`。不要分享这些文件。各平台路径和应用标识见[存储与备份](../docs/storage.zh-CN.md#桌面版)。

## 实现边界

`airhand-desktop` 和下面五个桌面专用 crate 共用一个 Cargo 工作区和 `desktop/Cargo.lock`。跨端复用的链路和终端在仓库根工作区的 `crates/` 下。

| 层 | 路径 | 职责 |
| --- | --- | --- |
| 桌面生命周期 | `desktop/src/app.rs`、`desktop/src/shell.rs` | 前者管理窗口和托盘，后者管理进程内被控端或与 Windows 服务的连接 |
| GPUI Kit | `desktop/src/hub.rs`、`remote.rs`、`local.rs` | 设备、会话窗口和本机共享 |
| 会话标签 | `desktop/src/remote/tabs.rs`、`remote/tabs/` | 跨窗口移动标签、切换输入焦点和多主机画面总览 |
| 发起连接 | `desktop/src/launch.rs`、`video_quality.rs` | 分开手动连接草稿与设备记录；两种入口和会话工具栏共用画质选项 |
| 会话画面 | `desktop/src/remote/layout.rs`、`remote/video.rs` | 前者负责屏幕与视频流的映射、拼接和命中测试，后者管理每路画面与输入事件 |
| 会话 | `desktop/src/controller.rs`、`crates/airhand-link` | `airhand-link` 负责桌面连接策略和编解码能力协商；界面直接使用 `ControllerService` / `SessionUi`，不经过本机 WebSocket |
| `airhand-host` | `desktop/host/src/` | `runtime/` 负责采集、编码和输入，`management.rs` 分派本机操作，`winsvc/` 负责 Windows 服务和 IPC |
| `airhand-profile` | `desktop/profile` | 用户配置、控制端身份、设备和服务器信任，不依赖 GUI |
| `airhand-player` | `desktop/player`、`desktop/src/playback.rs` | 每路独立解码和呈现；压缩队列超限时重取关键帧；呈现只取最新画面；Opus + CPAL 独立音频线程 |
| `airhand-clipboard` | `desktop/clipboard` | 文本、图像、文件与系统剪贴板适配；原生窗口需独占授权 |
| `airhand-updater` | `desktop/updater/src/runtime.rs` | 桌面应用启用 `runtime` 特性来检查版本、验签、下载与安装，不依赖被控端 |
| 终端 | `crates/airhand-terminal` | 与 Android/iOS 共用解析器、行数据与键盘编码，GPUI 负责绘制 |

**GPU 零拷贝在这里特指解码图像不经过 CPU 读回、RGBA 转换和重新上传**，不是指省掉网络包拷贝、GPU 色彩转换或桌面合成。

- Windows：Media Foundation 的 DXVA 纹理和 D3D11 翻转交换链共享设备。呈现线程保留样本租约，按纹理数组切片、裁切和色彩空间直接 `VideoProcessorBlt` 到后缓冲。RIV 的无损底图由 CPU 解码，更新时上传；视频窗口复用缓存的底图，在 GPU 合成。`AIRHAND_VIDEO_READBACK=1` 可强制使用 CPU 可读帧排障，不等于关闭硬件解码。
- macOS：VideoToolbox 保留 NV12 `CVPixelBuffer`，用 `CVMetalTextureCache` 直接采样两平面。Metal 缓存 RIV 的无损底图，在同一次绘制中叠加视频窗口。只要没有漏掉底图更新，就只上传变化区域。初始布局或 Metal 不可用时可走内存路径。
- Linux：GStreamer 优先硬件解码。原生 X11 上支持 GLMemory 时可走 `glcolorconvert` 和嵌入式 GL 视频表面。原生 Wayland 下，适应窗口的单屏远控或观看优先用 GPUI 下方的独立视频子表面。解码器和合成器都支持线性 NV12 时尝试 DMA-BUF；普通内存帧通过共享内存提交。硬件解码不等同于 GPU 直显。不支持时回退到 GPUI 图像，可设 `AIRHAND_VIDEO_READBACK=1` 强制使用回退路径。
- H.264 可回退 OpenH264；AV1 Main 可回退 libaom，AV1 High 使用 libaom 软件解码。软件解码和 RIV 的无损桌面不是 GPU 零拷贝路径。性能数据及复现方法见 [Windows 播放基准](../docs/native-playback.md)。

Windows 默认使用 GPUI Fast 的 DirectComposition 图层，在视频上方绘制工具栏和选择面板。圆角、描边和阴影由同一透明图层合成；不支持 DirectComposition 时回退到窗口裁切。磨砂效果只对浮层覆盖的区域做限频取色，不读取整帧或本机桌面。拖动期间复用已有纹理，松手后按新位置重新取色，不改变视频布局。

桌面支持中英文、跟随系统/明暗主题、减少动态效果与工具栏偏好。网页仍使用 React / WebCodecs，手机仍使用 Compose / SwiftUI。Linux 的 `patches/notify-rust` 只实现 GPUI 所需的桌面通知接口，走已有的 GIO 会话总线；托盘另用 StatusNotifierItem。

点击工具栏的帧率 / 延迟区域查看「网络与性能」：最近 30 秒 RTT、抖动、媒体接收速率、受损帧比例和路径探测结果。展开「帧统计与对时」可按流查看平均 / P95，区分收帧、实际原生提交、GPUI 交付、GL 入队和丢弃。跨机器采集时间用已校准的 Pong 估计，不是物理显示延迟；离线、缺少采集时间或时钟不可信时显示 `—`。仅需本地日志时可设置 `RUST_LOG=airhand_performance=debug`；逐帧诊断另需 `AIRHAND_FRAME_TRACE=1` 和 `RUST_LOG=airhand_frames=info`，不发送遥测。

排查帧率时，可按 `stream` 和 `seq` 对照被控端的 `host frame` 与控制端的 `present`。被控端的 `frame_seq` 是采集槽序号，跳号表示取了更新的画面。`window_us` 是编码前等待发送窗口及取帧的耗时，`encode_us` 是编码耗时，`handoff_us` 包括编码后等待发送空间、打包和入队，不代表网络传输时间。`host frame without packet` 表示没有生成数据包，例如 RIV 判定画面不变。

## 验证

```sh
cargo test --locked -p airhand-link --lib controller::policy::tests
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-profile --lib tests::backup::
cargo test --locked --manifest-path desktop/Cargo.toml --workspace --exclude airhand-host
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-host --lib
cargo test --locked --manifest-path desktop/Cargo.toml -p airhand-updater --features runtime
cargo test --locked -p airhand-terminal -p airhand-mobile
```

macOS 上可用以下命令测试 RIV 硬编。基准以 60 Hz 提供合成 NV12 画面，编码跟不上时只取最新帧，分别报告全屏、带黑边视频、视频窗口和窗口旁同时编辑时的出帧率、单帧耗时 P50 / P95。需要 Metal 和 HEVC 硬编，不读取真实桌面，不计采集、网络和播放时间。实际会话中 60 fps 是上限，静止画面不重复发帧。

```sh
cargo test --locked --profile perf --manifest-path desktop/Cargo.toml -p airhand-host --lib mac_riv_motion_bench -- --ignored --nocapture --test-threads=1
```

启动独立的本机测试中转后，在仓库根目录运行共享的模拟被控端，无需采集真实桌面：

```sh
cargo run --locked --release -p airhand-mobile --features synthetic-host --example synthetic_host -- --server 127.0.0.1:4433
```

调试构建可同时设置 `AIRHAND_TEST_PROFILE`（新建私有测试目录的绝对路径）和 `AIRHAND_SERVER`（回环 IP 和端口），使用与日常配置隔离的控制端测试身份。

Windows 图形桌面可在单独的 PowerShell 中运行托盘生命周期测试。它创建真实的托盘和窗口，只使用隔离资料与模拟的本机状态，不启动系统服务，也不访问摄像头、剪贴板或真实被控端。

```powershell
$env:AIRHAND_TEST_PROFILE = Join-Path $env:TEMP ("airhand-ui-" + [guid]::NewGuid())
$env:AIRHAND_SERVER = "127.0.0.1:9"
cargo test --locked --manifest-path desktop/Cargo.toml -- native_tray_lifecycle --ignored --test-threads=1

# 另起测试进程，保持两个测试窗口可见，验证标签拆分、合并和 10 个会话的滚动总览
$env:AIRHAND_TEST_PROFILE = Join-Path $env:TEMP ("airhand-tabs-" + [guid]::NewGuid())
cargo test --locked --manifest-path desktop/Cargo.toml -- native_session_tabs --ignored --test-threads=1
```

## English

Run `cargo run --locked --manifest-path desktop/Cargo.toml` at the repository root. The `airhand` binary contains both the native GPUI controller and the desktop host. Click the relay name or address at the top right to check its status, switch the Quick connect relay, or select **Manage relays…** to open **Settings → Connections & servers**. Set the relay and verified certificate fingerprint there. `AIRHAND_SERVER` and `AIRHAND_SERVER_FP` set build defaults or override the controller for a single launch. Selecting a saved device opens its settings and direct actions without editing the manual connection form.

Control and view-only sessions share a tabbed window separate from the console. Drag a tab out to detach it or onto another session window to merge it. Click **All** to preview every desktop, including detached ones. Closing a tab disconnects just that session; closing a window disconnects all its tabs.

The app and its five private crates share `desktop/Cargo.lock` and `[workspace.package].version` in `desktop/Cargo.toml`. `src/main.rs` dispatches roles, `src/app.rs` manages windows and the tray, and `src/shell.rs` connects the UI to the host or Windows service. The app enables the `runtime` feature of `airhand-updater` (`desktop/updater/src/runtime.rs`) independently of the host. See [source layout](../docs/architecture.md#source-layout) and [tests](../docs/development.md#tests).

Portable builds default to controller-only. Use `airhand --host` for foreground sharing or `airhand-host --serve` in a Windows/Linux interactive terminal. Installed builds run in the tray and reconnect to the Windows service where applicable. `--controller` starts only the controller. See [launch options](../docs/usage.md#host-default).

Open **Settings → Storage & data** for [paths and backups](../docs/storage.md#desktop). Keep your controller profile when reinstalling. To keep this computer's host code and pairings, follow the [uninstall instructions](../docs/usage.md#uninstalling). Device JSON includes device preferences, private codes and relay addresses in plain text, **not** keys, pairing credentials, reconnect tokens or trust records. Imported devices may need pairing again.

Open sessions can still save device details when the main window is closed. Set defaults for fullscreen, clipboard sync, system shortcut capture (Windows) and mouse mode in **Settings → Sessions**. Override individual choices under **My devices → Controls**. Use **Displays** to select a monitor or stitch up to four. While stitched, **View in separate window** opens one of those streams in a window sharing the same session.

`airhand-link` handles desktop connection policy and codec negotiation. **RIV is the default** unless you chose a different format. Click **Quality** to request AV1 Main/High, HEVC or H.264 for the current session. Unsupported choices fall back to H.264. RIV negotiates its video layer separately and can run lossless-only.

- **Mouse** defaults to **Auto**. Click the picture before automatic locking is allowed. **Desktop** keeps the local pointer and never locks. **Game** locks the mouse and lets the host draw its cursor. See [Mouse](../docs/usage.md#mouse).
- **Keys → Custom shortcuts & mappings** supports global and per-device shortcuts in `preferences/keymaps.json`. Leave the trigger blank for a button only. Windows capture forwards physical keys including Win, Esc, F11 and the keypad.
- **Pause capture**: hold `Ctrl+Alt+Shift` alone for 0.8 seconds to pause active keyboard capture and mouse lock without leaving Game mode, exiting fullscreen or stopping gamepad forwarding. Left-click the picture to resume; that click stays local. Losing focus releases held keys, unlocks the mouse and pauses gamepad input and rumble.
- **Clipboard**: **More → Paste once** types local clipboard text into the remote app without changing the sync setting. **More → Sync clipboard** is on by default in new control windows and remembers your choice on reconnect.
- Click the FPS / latency area for **Network & performance**, including a 30-second RTT history, media rate, probe results and expandable frame details.
- **Device forwarding**: enable the microphone, camera (Windows) or gamepads under **More → Devices & output**. Closing the panel, switching tabs or minimizing the window leaves the switches on. The microphone keeps streaming and the camera remains available on demand. Gamepad input and rumble resume when the session regains focus (up to four pads via XInput, GameController or SDL2). Turn a switch off, switch to view only or disconnect to stop forwarding.
- **[Terminal](../docs/usage.md#remote-terminal)**: use **+ New terminal** for up to eight tabs per window. Double-click to rename a tab; Ctrl+Tab switches tabs. Disconnect keeps all programs running; **End terminal** stops only the current shell. Manage incoming terminals and view their output under **Share this device → Local terminals**.
- **Sound**: click the toolbar speaker to toggle local playback. When controlling a supported host, use **More → Devices & output → Mute host speakers** to silence its speakers independently.
- **[Airhand Screen → OBS](../docs/usage.md#airhand-screen-for-obs)**: on a Windows or Linux controller, enable this manually under **More → Devices & output**, then select **Airhand Screen** in local OBS. Only stream 0 is exposed via local USB/IP. A driver is required and the output may cause GPU readback while in use.

Hardware surfaces can bypass CPU readback on Windows (DXVA → D3D11), macOS (VideoToolbox → Metal), compatible X11 GLMemory setups and Wayland with linear NV12 DMA-BUF. On native Wayland a fitted single desktop uses a subsurface below the GPUI controls; memory frames can use shared memory without a per-frame GPUI texture upload. Use `AIRHAND_VIDEO_READBACK=1` to force GPUI images on Wayland. See the [playback measurements](../docs/native-playback.md). Windows also supports XInput, microphone and webcam forwarding. Validate Apple and Linux GPU backends on target hardware before deployment.
