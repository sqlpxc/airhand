# 存储与备份

[← 返回 README](../README.zh-CN.md) · [English](storage.md)

## 桌面版

使用[对应平台的安装包](building.zh-CN.md#编译和打包)：

- **Windows**：运行安装程序，选择[为所有用户安装或仅为我安装](usage.zh-CN.md#windows-安装版)，按提示确认权限。
- **macOS**：退出 Airhand，将磁盘映像中的 `Airhand.app` 拖到“应用程序”。
- **Linux**：用 `sudo apt install "./<文件名>.deb"` 安装本地软件包，请替换为实际文件名。

**打算重装？** 请保留控制端资料。Windows 和 macOS 在[卸载](usage.zh-CN.md#卸载)时选择保留本机控制码和配对，使用同一账户重装，Windows 还要选择相同的安装范围。Linux 卸载软件包会保留个人配置。

**想备份设备列表？** 打开 **设置 → 存储与数据 → 导出 JSON**。它不包含配对凭据，不能恢复本机控制码。

<details>
<summary>查看文件位置、备份内容和便携版说明</summary>

在**设置 → 存储与数据**中查看用户数据和临时数据。Windows 还会列出**系统数据**，即使当前只运行控制端，也能看到系统服务和虚拟显示器的配置路径。查看和刷新不会创建目录，只有可访问的目录才能打开。**已创建**只说明目录存在，不代表正在共享本机。

**程序目录**指当前运行的可执行文件所在的目录。Windows 还会列出该目录下的 `conpty` 终端增强组件。

| 系统 | 持久数据 | 缓存、日志与运行时 |
|---|---|---|
| Windows | `%LOCALAPPDATA%\Airhand\` 下的 `controller`、`preferences`、`host`（仅为我安装或独立运行）。为所有用户安装时，只有系统服务的被控端使用 `%ProgramData%\Airhand\host`。 | `%LOCALAPPDATA%\Airhand` 下的 `cache\updates`、`logs`、`runtime` |
| macOS | `~/Library/Application Support/Airhand/` 下的 `controller`、`preferences`、`host` | `~/Library/Caches/Airhand`、`~/Library/Logs/Airhand`、私有临时目录 |
| Linux | `$XDG_DATA_HOME/airhand/controller`；`$XDG_CONFIG_HOME/airhand/` 下的 `preferences`、`host` | `$XDG_CACHE_HOME/airhand`、`$XDG_STATE_HOME/airhand/logs`、`$XDG_RUNTIME_DIR/airhand` 或用户私有临时目录 |

Linux 默认目录：数据 `~/.local/share`、配置 `~/.config`、缓存 `~/.cache`、状态 `~/.local/state`。

- `controller/profile.dat` 保存控制端身份、中转列表和信任记录、设备和重连凭证。会话默认值和设备对全屏、剪贴板、系统快捷键、鼠标模式的覆盖也保存在这里，不随设备 JSON 导入导出。`host/config.toml` 为每个中转地址保存**独立的**被控端身份、控制码和配对记录，包括已停止但未移除的共享。请勿分享这两个文件。Windows 的防窥图片保存在 `host/privacy.png`，驱动设置仍在 `%ProgramData%\Airhand\VirtualDisplay`。
- `preferences/` 保存 `settings.json`、`window.json` 和自定义快捷键文件 `keymaps.json`。快捷键按全局或已验证的被控端公钥区分，不含配对凭据，不随设备 JSON 导出。**重置外观**让语言、主题和动效跟随系统，重置工具栏和窗口大小（重启后生效），保留快捷键、设备和服务器。
- **清理缓存**只清理本次安装中已满 24 小时且未锁定的未完成下载，不影响正在下载的更新和安装包。
- **导出 JSON** 只备份设备信息和偏好。请选择本机上新的 `.json` 文件。文件**以明文保存私密的设备控制码和中转服务器地址**，不含密钥、配对凭据、重连凭证或信任记录。**导入 JSON** 只添加缺失的设备，不恢复身份，请核实中转服务器，必要时重新配对。
- **导出诊断摘要**另存版本、系统、架构、服务器连接状态和设备数量到本机，不含日志，也不是备份，不会上传。
- **日志**默认关闭。设置 `AIRHAND_LOG_FILE=1` 后启动桌面版，可在 `logs/desktop.log` 中保留最多 256 KiB 的启动、退出时间及警告和错误的模块与行号，不保存消息正文、路径或凭据。开发终端的标准错误输出独立于此日志。

便携版和开发构建使用上表中的用户目录。Windows 上不要把系统服务的凭据复制到用户目录。见[被控端设置](usage.zh-CN.md#配置文件)。

应用标识：桌面端 `app.airhand.desktop`、Android `app.airhand.android`、iOS `app.airhand.ios`、屏幕广播扩展 `app.airhand.ios.broadcast`、macOS 隔空投送助手 `app.airhand.awdl`。

</details>

## 中转服务器与网页控制台

**升级时保留原目录。** 独立部署只需停服、原地替换程序、重启；Docker 沿用原挂载[更新镜像](deploy.zh-CN.md#镜像与升级)。两个服务的私有数据应分开存放。

| 运行方式 | 中转服务器 | 网页控制台 |
|---|---|---|
| 独立部署 | 中转程序旁的 `data/` | 网页服务程序旁的 `data/` |
| Docker Compose（相对于仓库根目录） | `data/` | `web/data/` |
| 仓库内标准 Cargo 构建（相对于仓库根目录） | `data/relay/` | `data/web/` |
| 独立部署自定义目录 | `AIRHAND_RELAY_DATA_DIR` | `AIRHAND_WEB_DATA_DIR` |
| 单文件覆盖（优先级最高） | `AIRHAND_CERT`、`AIRHAND_KEY`、`AIRHAND_DB` | `AIRHAND_WEB_CERT`、`AIRHAND_WEB_KEY`、`AIRHAND_WEB_IDENTITY`、`AIRHAND_SERVER_TRUST` |

直接运行时，自定义目录须用绝对路径。Compose 只需修改 `./data:/data` 左侧的宿主机路径，相对路径以各自的 Compose 文件为准。单独指定证书不会改变数据库、身份或信任文件的位置。

备份时保留各自的 `cert.pem` 和 `key.pem`，以及中转的 `airhand.db` 和 SQLite 附属文件、网页控制台的 `controller-key.txt` 和已有的 `server-trust.txt`。

<details>
<summary>开发产物</summary>

仓库根目录 `target/airhand-cache/` 存放可重新生成的 `web/riv_web.wasm`。开发时的私有产物放在 `artifacts/{screenshots,benchmarks,reports,logs}/`，发布包放在 `dist/`。这些都不是服务数据目录。

</details>
