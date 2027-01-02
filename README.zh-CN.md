<p align="center"><img src="assets/icon.svg" width="96" alt="Airhand"></p>

<h1 align="center">Airhand</h1>

<p align="center"><b>高性能、低延迟的远程桌面</b><br>QUIC 传输 · 硬件编解码 · 最高 120 fps<br>Windows · macOS · Linux · Android · iOS · 浏览器</p>

<p align="center"><a href="README.md">English</a> · <b>简体中文</b></p>

---

Airhand 是一个**高性能、低延迟**的远程桌面：画面用 GPU 硬件编码（AV1 / HEVC / H.264），最高 120 fps，经 QUIC 传输；网络变慢时直接跳到最新一帧，延迟不会越积越多；鼠标指针在本地绘制，移动感觉不到延迟。

同一个程序既是**被控端**（被远程控制的设备），也是**控制端**（你用来操作的设备）。在局域网内，可以直接输入对方的 **IP:端口**，手机也可以扫码，无需互联网和中转服务器。跨网络时可部署自己的**中转服务器**，通过 6 位**控制码**连接。

欢迎加入 [Airhand Discord 交流频道](https://discord.gg/HJrPpkHB92)，分享使用经验、提问或反馈问题。

> [!IMPORTANT]
> **安装 [Airhand 0.6](https://github.com/sqlpxc/airhand/releases) 前，建议先[备份数据](docs/storage.zh-CN.md)，再[卸载旧版](docs/usage.zh-CN.md#卸载)。** 在 Android 和 iOS 上，删除应用会同时清除本机设置、已保存的设备和控制码。
>
> 0.6 候选版（RC）不支持迁移旧配置，请在独立环境中测试。

> [!NOTE]
> [协议 v10](docs/development.zh-CN.md#协议版本) 仍在开发中。中转服务器、客户端和网页服务须从同一版源码构建。

## 性能

从采集到显示，每一环都为低延迟设计：

- **硬件编解码**：被控端用 GPU 硬件编码（Windows Media Foundation NVENC / Quick Sync / AMF、macOS VideoToolbox、Linux GStreamer VA-API / NVENC、Android MediaCodec），低延迟模式、无 B 帧。原生桌面播放器用 Media Foundation、VideoToolbox 或 GStreamer 解码，必要时回退到软件解码。浏览器用 WebCodecs
- **视频编码**：桌面、网页、Android（含电视）和 iOS 默认优先使用 **RIV**，也可手动选择双方支持的其他格式。[画质设置](docs/usage.zh-CN.md#画质)
- **[RIV 混合编码](https://github.com/sqlpxc/riv)**：桌面共享时可将运动窗口单独用 AV1、HEVC 或 H.264 编码，周围文字仍然无损。手机共享时优先复用系统视频编码器，在预算允许时用无损画面补清静止内容
- **延迟不堆积**：被控端限制在途字节（≈ 码率 ×（RTT + 50 ms）），网络慢时跳到最新一帧；码率每次确认都按量到的排队时延和带宽调整，几百毫秒内降下来，恢复后逐步回升
- **直连**：两端双向打洞，支持 IPv4 / IPv6 双栈映射。可选自动、优先直连或仅中转。会话统计显示当前音视频路径，直连中断时自动回退
- **QUIC + BBR**：BBR 拥塞控制在 Wi-Fi、跨境等丢包网络上比 Cubic 更稳；控制消息、声音、画面分开排队，鼠标和 Ping 不会排在大帧后面；中转服务器只转发字节，不解析画面
- **丢包不卡整条画面**：每帧一条 QUIC 流，一帧丢了包只卡它自己；一直等不到的帧整条放弃（不再重传过时的数据），编码器从控制端已经收到的长期参考帧接着编（参考帧失效），不用发大的关键帧（Windows 的 H.264、NVIDIA 的 AV1；别的编码器发关键帧）
- **原生播放**：每块显示器独立解码。硬件支持时，画面从解码到显示都留在 GPU 上，分别通过 D3D11、Metal 或 X11 GLMemory 呈现。[播放路径和实测数据](docs/native-playback.md)
- **游戏输入**：Windows、macOS 和 Linux 原生控制端可在会话中手动锁定鼠标，发送相对移动。Windows 控制端还会在可操作的远程桌面获得焦点时自动转发常用系统快捷键。按 Esc 或切出窗口即可释放。[使用说明](docs/usage.zh-CN.md#鼠标)
- **省带宽**：画面不再变化、最后一帧补清晰后就不再发帧，静止桌面几乎不占视频带宽

详见[工作原理 → 画面](docs/architecture.zh-CN.md#画面)。

## 功能

- **Windows 系统服务**：锁屏、登录界面和 UAC 确认框也能看到、能操作，开机后登录之前就能被控制
- **显示器关了也能控制**（Windows）：被控端的显示器关了电源（或者根本没接）时自动补上一块虚拟显示器；有控制端连着时不熄屏、不睡眠。Mac 上合着笔记本的盖子（接着电源）、Mac mini 没接显示器时也一样
- **Mac 走 Wi-Fi 也流畅**（macOS）：隔空投送等用的 Wi-Fi 直连（AWDL）每隔一会儿就借走 Mac 的无线网卡，走 Wi-Fi 的远程控制会周期性地卡顿。遇到时控制端会提示；菜单里的一个选项可以在走 Wi-Fi 的远程控制期间（被控制、控制别人都算）暂停 AWDL，结束后恢复
- **[无线扩展屏](docs/usage.zh-CN.md#无线扩展屏)**（Windows、macOS）：把手机、平板或另一台电脑用作第二块显示器。电脑主屏照常用，可以把窗口拖到新屏上，不是镜像
- **[防窥模式](docs/usage.zh-CN.md#防窥模式)**（Windows、macOS）：隐藏被控端桌面，默认拦截本机键鼠，断开后自动恢复，可设置为恢复前先锁屏。Windows 10 2004 起默认使用不改变桌面布局的隐私屏保，支持自定义图片，也可选物理屏幕隔离
- **固定的控制码**：重启、升级，甚至服务器重启之后都不变，直到你主动更换
- **[多服务器共享](docs/usage.zh-CN.md#配置文件)**：电脑、[Android 手机](docs/android.zh-CN.md#手机共享本机被控)和 [iPhone / iPad](docs/ios.zh-CN.md#共享本机被看) 都能同时在家庭和办公服务器上线。每台服务器有独立的控制码和配对，停止其中一台的共享不影响其他连接
- **原生桌面端**：在 GPUI 主窗口管理本机共享和已保存的设备，也可以只启动控制端，不共享本机。每个会话都有独立窗口，同一会话中还可将[单个显示器放到独立窗口](docs/usage.zh-CN.md#多屏)。关闭主窗口不影响已打开的会话保存设备信息
- **网页控制台**：控制端也能用 Docker 部署，浏览器里用标签页连接多台设备，用多屏总览同时看所有画面，操作的电脑上什么都不用装
- **仅观看**：只看画面、听声音，不发送操作或同步剪贴板。连接时可选，被控端也可设置为仅允许观看。[使用说明](docs/usage.zh-CN.md#控制端)
- **远程应用**：从桌面版或网页选一个 Windows 上已打开的程序窗口，在本地独立窗口里操作，不传整个桌面。[详细说明](docs/usage.zh-CN.md#远程应用)
- **[文件传输](docs/usage.zh-CN.md#文件管理器)**（Windows、macOS）。从已保存设备或快速连接打开双栏文件管理器，拖放上传或下载文件和文件夹，无需启动远程画面或同步剪贴板。可在共享设置中单独关闭。
- **远程终端**：只想在对方电脑上跑 `claude`、`codex`、`pi` 这类命令行程序时，不传画面、只开一个终端（Windows / macOS / Linux 被控端，以登录的用户的身份运行），电脑和手机（Android / iOS）上都能开：几乎不占带宽，断线重连后接回原来的终端，里面的程序一直在跑。[详细说明](docs/usage.zh-CN.md#远程终端)
- **Android**：在手机上用触控板或触屏的方式控制电脑、手机，也能共享自己的屏幕让别人协助（对方第一次连接时要输入手机上显示的配对码，有设备连上来时会提醒你）；在电视上用遥控器看画面
- **iPhone / iPad**：和 Android 一样控制电脑、手机（触控板 / 触屏手势、键盘、外接鼠标，iPad 上可以锁定指针、游戏按键），也能用系统的屏幕广播共享自己的屏幕（只能被看：iOS 不允许别的应用操作本机）
- **声音**：用 Opus 传输被控端的系统声音。桌面端可分别控制本机播放和[被控端静音](docs/usage.zh-CN.md#被控端静音)。也可将麦克风转发给 Windows、macOS 14.2+ 和 Linux（PipeWire）被控端。在对方的会议软件或语音输入设置里选 **Airhand Microphone** 即可。[详情](docs/usage.zh-CN.md#麦克风)
- **[Airhand Screen 输出到 OBS](docs/usage.zh-CN.md#airhand-screen-输出到-obs)**：Windows 或 Linux 原生控制端可在会话工具里手动开启。仅将第 0 路画面输出为本机 USB/IP 视频设备，需安装驱动，使用时可能从 GPU 回读画面
- **USB 视频**：从 Windows 控制端或网页控制台把本机摄像头转发成被控端的 **Airhand Camera**。[使用方法](docs/usage.zh-CN.md#usb-视频)
- **USB 键鼠**（Windows）：被控端装了 usbip-win2 时，经 [airhand-dock](https://github.com/sqlpxc/airhand-dock) 接入虚拟 USB 键盘和鼠标。没装驱动也能照常控制。[详情](docs/usage.zh-CN.md#windows-安装版)
- **手柄**：Windows、macOS、Linux、浏览器、Android 和 iOS 控制端可经 [airhand-dock](https://github.com/sqlpxc/airhand-dock) 把手柄作为有线 Xbox 360 手柄接入 Windows、Linux 被控端，支持震动。Windows 被控端需在[设置 → 组件](docs/usage.zh-CN.md#本机组件)安装 usbip-win2。[详情](docs/usage.zh-CN.md#手柄)
- **会话工具**：原生桌面远控默认双向同步新复制的文字、图片和文件。文件和文件夹在粘贴时传输，也可[在两台远程电脑之间复制](docs/usage.zh-CN.md#复制粘贴文件)，无需先保存到控制端。可切换显示器或拼接最多四路画面、发送快捷键、调整画质
- **默认安全**：会话端到端加密，中转服务器看不到画面和键盘输入；第一次连接要输入对方共享面板上的配对码（不经过服务器），之后认得出对方的身份；TLS 1.3 + 证书指纹固定，控制码防暴力猜测；被控端随时能看到谁连着，一键断开
- **身份分开保存**：被控端把控制码和配对记录写入 `config.toml`。每个用户的控制端身份、信任的中转服务器和已保存设备另存到 `profile.dat`。见[配置文件](docs/usage.zh-CN.md#配置文件)和[卸载](docs/usage.zh-CN.md#卸载)
- **自动更新**：发布的版本从 GitHub Releases 检查新版本，可以选正式版（默认）或预发布版；电脑上点一下就下载、校验、安装（Windows、macOS、Linux），Android 交给系统安装，iOS 打开下载页面。[详情](docs/usage.zh-CN.md#自动更新)
- **中英双语**：跟随系统语言；对方电脑和服务器发来的提示也按**你**的语言显示

## 支持的平台

| 平台 | 被控端 | 控制端 | 说明 |
|---|:-:|:-:|---|
| Windows 10 / 11 | ✅ | ✅ | 控制端可独立运行；为所有用户安装时，被控端作为系统服务运行 |
| macOS 13+ | ✅ | ✅ | 被控端需要“屏幕与系统录音”和“辅助功能”权限 |
| Linux | ✅ | ✅ | [X11 和 Wayland](docs/usage.zh-CN.md#被控端默认)，支持登录启动、门户授权恢复及独立无屏桌面；GStreamer VA-API / NVENC 硬件编码，自动回退 OpenH264 |
| Android 7+ 手机 / 平板 | ✅ | ✅ | 开启无障碍服务后才能被操作，否则只能被看；控制端同一时间连一台 |
| Android TV / Google TV | — | 只看画面 | 全部用遥控器操作 |
| iOS / iPadOS 17+ | 只能被看 | ✅ | 共享本机用系统的屏幕广播；iOS 不允许别的应用操作本机 |
| 浏览器（网页控制台） | — | ✅ | Chrome / Edge、Safari 16.4+、Firefox 130+ |

各平台的已知问题见[已知限制](docs/limitations.zh-CN.md)。

## 工作方式

**局域网直连**：控制端直接向被控端显示的地址发起 QUIC 连接（默认 UDP 4434）。配对、输入、音视频、剪贴板和文件都走这一条连接，不经过中转，也不会自动切到中转。以下是另一种方式——**控制码连接**：

```mermaid
flowchart LR
    host["被控端<br>Windows / macOS / Linux / Android / iOS"]
    relay["中转服务器<br>airhand-server（Docker）"]
    ctrl["控制端<br>桌面控制台 / 网页控制台 / Android / iOS"]
    host <-->|"QUIC · UDP 4433"| relay
    relay <-->|"QUIC · UDP 4433"| ctrl
    host -. "直连（打得通时）" .- ctrl
```

被控端启动后连上中转服务器，领到一个 6 位控制码，控制端用控制码找到它。服务器只负责登记控制码、配对会话和转发字节；会话是端到端加密的，服务器看不到内容。被控端和控制端都是主动连接服务器，不需要开放端口，也不需要公网 IP。会话开始后两端还会试着打洞直连。直连打通且延迟比中转低或相近时，画面和声音就不再经过服务器。详见[工作原理](docs/architecture.zh-CN.md)。

## 快速开始

### 在局域网内使用（无需部署）

1. 在被控端的**共享本机**中开启**局域网共享**。未安装的桌面构建请用 `airhand --host` 启动；手机需开始系统录屏或屏幕广播。
2. 在控制端输入显示的地址，例如 `192.168.1.20:4434` 或 `[fd00::20]:4434`。使用 Tailscale 等虚拟网络时，选择对应的 CGNAT 地址，例如 `100.101.102.103:4434`。Android 手机和 iPhone / iPad 也可以在局域网连接页扫描对方的二维码。
3. 首次连接输入对方**局域网共享**下的配对码。二维码只含地址。详见[局域网直连](docs/usage.zh-CN.md#局域网直连)。

### 使用控制码跨网络连接

需要准备：

- 一台两端都能访问到的机器，装好 Docker，开放 **UDP 4433**
- 构建原生桌面端用的稳定版 Rust、C/C++ 工具链、CMake 和 Perl。各平台的依赖和打包工具见[构建](docs/building.zh-CN.md#依赖)

### 1. 部署中转服务器

```bash
git clone https://github.com/sqlpxc/airhand.git
cd airhand
docker compose up -d
docker compose logs airhand | grep fingerprint   # 记下证书的 SHA-256 指纹
```

请妥善保管并备份 `data/`，里面有证书、私钥和控制码数据库。[升级](docs/deploy.zh-CN.md#镜像与升级)时保留这个目录。更换证书后，固定了原指纹的客户端会拒绝连接。

### 2. 构建客户端

在仓库根目录构建原生桌面端，把服务器地址和第 1 步记下的指纹编译进程序。无需构建网页前端。

Windows（PowerShell）：

```powershell
$env:AIRHAND_SERVER    = "relay.example.com:4433"
$env:AIRHAND_SERVER_FP = "<第 1 步的指纹>"
cargo build --locked --release --manifest-path desktop/Cargo.toml
```

macOS / Linux：

```bash
export AIRHAND_SERVER=relay.example.com:4433
export AIRHAND_SERVER_FP="<第 1 步的指纹>"
cargo build --locked --release --manifest-path desktop/Cargo.toml
```

Windows 生成 `desktop/target/release/airhand.exe`，macOS 和 Linux 生成 `desktop/target/release/airhand`。**未安装时默认使用 `--controller`**，不启动被控端。要以当前登录用户的身份在进程内共享本机，需显式加上 `--host`。

需要常驻被控端和托盘时，请在编译后运行对应的[原生打包命令](docs/building.zh-CN.md#编译和打包)：Windows 用 `node packaging/windows/build.mjs`，macOS 用 `bash packaging/macos/build.sh`，Linux 用 `bash packaging/linux/build.sh`。安装包输出到 `dist/`。安装版默认启动被控端，自动启动时用 `--background` 进入托盘。Android APK 见[构建 → Android](docs/building.zh-CN.md#androidapk)。

### 3. 连接

1. 在**被控**的电脑上打开安装版，或用 `--host` 启动程序。Windows 上要控制锁屏和 UAC，需为所有用户安装；macOS 上请按提示授予权限。
2. 在被控端打开**共享本机**，查看 6 位**控制码**。只把**配对码**告诉你信任的人。
3. 在**你自己**的电脑上用 `--controller` 启动 Airhand，就不会启动本机被控端。选择相同的中转服务器，在**快速连接**中输入控制码，选择**远程控制**，点**连接**或按回车。首次连接时在会话窗口里输入配对码。

完整的使用说明见[使用指南](docs/usage.zh-CN.md)。

### 不装客户端：网页控制台

所有浏览器共用网页控制台的控制端身份。开放端口前请限制网络访问，并在 `web/.env` 中设置 `AIRHAND_WEB_PASSWORD`。在装了 Docker 的机器上，从仓库根目录运行：

```bash
cd web
export AIRHAND_SERVER=relay.example.com:4433 AIRHAND_SERVER_FP="<指纹>"
docker compose up -d
```

网页控制台的数据单独保存在 `web/data/`。在这台机器上打开 `http://localhost:8080`，从其它电脑打开 `https://<这台机器的地址>:8080`。`web/.env`、HTTPS 证书和反向代理见[部署 → 网页控制台](docs/deploy.zh-CN.md#网页控制台docker)。

## 文档

| 文档 | 内容 |
|---|---|
| [使用指南](docs/usage.zh-CN.md) | 被控端、Windows 安装版、配置文件、卸载、控制台、画质、界面语言 |
| [存储与备份](docs/storage.zh-CN.md) | 重装时保留控制码和配对、备份设备和自建服务 |
| [部署](docs/deploy.zh-CN.md) | 中转服务器的配置、网页控制台、反向代理 |
| [Android](docs/android.zh-CN.md) | 用手机控制别人、共享本机、手势、电视 |
| [iOS](docs/ios.zh-CN.md) | iPhone / iPad：控制别人、共享本机、构建 IPA |
| [构建](docs/building.zh-CN.md) | 各平台的依赖和安装包、签名、APK |
| [工作原理](docs/architecture.zh-CN.md) | 架构、代码目录、Windows 服务、画面和声音、磁盘上的文件 |
| [安全](docs/security.zh-CN.md) | 加密和证书固定、防暴力猜码、控制码和重连凭证 |
| [已知限制](docs/limitations.zh-CN.md) | 按平台列出的已知问题 |
| [开发](docs/development.zh-CN.md) | 测试、调试工具、项目约定 |

## 安全须知

- 全程 TLS 1.3（QUIC），客户端用证书指纹校验服务器。构建时不设置指纹，客户端就在第一次连上服务器时记住它的证书，之后证书变了就拒绝连接，只有第一次连接防不了中间人；正式发布时请固定指纹
- **端到端加密**：画面、声音、键盘鼠标、剪贴板在被控端和控制端之间加密，中转服务器看不到、也改不了；它只知道谁在什么时候连了谁、流量多大。网页控制台是端到端加密的终点，它所在的机器看得到画面
- **控制码 + 配对码**：服务器知道所有控制码，所以第一次连接还要输入被控端 Airhand 窗口里的配对码。配对码不经过服务器，连续失败 5 次就暂停配对。配对之后被控端记住这个控制端。Windows **为所有用户安装**时，被控端以 SYSTEM 身份运行，远程控制拥有管理员权限。请只和信任的人配对

详见[安全](docs/security.zh-CN.md)。

## 参与开发

| 目录 | 内容 |
|---|---|
| `crates/` | 共用的协议（`airhand-proto`）、链路和会话（`airhand-link`）、手机核心（`airhand-mobile`）、原生终端（`airhand-terminal`）和存储路径（`airhand-paths`） |
| [`server/`](server/README.md) | 中转服务器 |
| [`desktop/`](desktop/README.md) | 原生 GPUI 应用、会话窗口和托盘。应用与五个桌面专用 crate 共用一个 Cargo 工作区和 `desktop/Cargo.lock` |
| `desktop/host/` | 桌面被控端和 Windows 服务。Windows / Linux 还可在交互终端里运行独立前台被控端 `airhand-host --serve` |
| `desktop/profile/` | 当前用户的控制端身份、设备、证书信任和连接默认值 |
| `desktop/player/`、`desktop/clipboard/`、`desktop/updater/` | 原生播放和外设采集、系统剪贴板、更新检查和安装 |
| [`web/`](web/README.md) | Rust 控制端服务（`airhand-web`）、浏览器 WebSocket 协议及 Docker 部署 |
| `web/ui/` | React / TypeScript 网页控制台（`airhand-web-ui`） |
| `packaging/`、`assets/` | 原生安装包、共享图标及许可证 |
| `tools/` | 开发产物整理、[原生播放基准](docs/native-playback.md)和 Linux 集成测试 |
| `android/` | Android 应用（Kotlin + Jetpack Compose），手机核心的 JNI 包装 |
| `ios/` | iOS / iPadOS 应用（SwiftUI + UIKit）、屏幕广播扩展，手机核心的 C 接口包装 |

怎么跑测试、调试工具和项目约定（PR 标题、协议版本、界面文案等）见[开发](docs/development.zh-CN.md)。

## 许可证

[MIT](LICENSE)
