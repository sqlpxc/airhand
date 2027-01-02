# 部署：中转服务器与网页控制台

[← 返回 README](../README.zh-CN.md) · [English](deploy.md)

**升级时保留原数据目录。** 独立部署时，将两个服务放在不同目录，各自使用程序旁的 `data/`。停服后原地替换程序，再启动即可。

两个 Compose 文件都用 `./data:/data`：中转数据在 `data/`，网页控制台数据在 `web/data/`。自定义目录只改冒号左侧，例如 `/srv/airhand/relay:/data`。

直接运行时，用 `AIRHAND_RELAY_DATA_DIR` 或 `AIRHAND_WEB_DATA_DIR` 设置对应服务的[数据目录](storage.zh-CN.md#中转服务器与网页控制台)。自定义证书路径只指定证书。

## 中转服务器

在仓库根目录启动中转服务器，监听 **UDP 4433**：

```bash
docker compose up -d
docker compose logs airhand | grep fingerprint
```

请妥善保管整个中转数据目录。客户端靠证书指纹识别服务器，`airhand.db` 保存控制码绑定。停机后备份完整目录，包括可能存在的 `-wal`、`-shm` 文件。服务器只初始化空库或打开当前格式（SQLite `user_version = 3`）的数据库；遇到其他版本会停止启动，不会转换或清空已有数据。

客户端、网页控制台服务和中转服务器均使用信令 v10，请一起升级。视频每帧独占一条 QUIC 流。[帧流与参考帧失效](architecture.zh-CN.md#帧流与参考帧失效)

**双栈直连候选**：默认监听 IPv4 和 IPv6，请检查两边的防火墙规则。只想开放 IPv4 时明确设置 `AIRHAND_LISTEN=0.0.0.0:4433`。要让两端同时获取两种公网映射，客户端应填写同时有 A 和 AAAA 记录的中转域名，两个地址族的 UDP 端口都要能到达同一中转、使用同一张证书。检查 Docker 网络或 UDP 代理是否保留了客户端真实的源 IP 和端口（只发布端口不一定能保留 IPv6 来源）。只有单栈、填写 IP 字面量或另一路不可达时，仍使用已有映射和本机网卡候选；不会查询第三方 STUN。

环境变量（见 `docker-compose.yml`）：

| 变量 | 默认值 | 说明 |
|---|---|---|
| `AIRHAND_LISTEN` | `[::]:4433` | UDP 双栈；未指定且双栈不可用时回退 `0.0.0.0:4433` |
| `AIRHAND_RELAY_DATA_DIR` | 程序旁的 `data/` | 独立部署时可指定绝对路径。Docker 镜像已设为 `/data` |
| `AIRHAND_CERT` / `AIRHAND_KEY` | 中转数据目录里的 `cert.pem` / `key.pem` | TLS 证书和私钥，两者都不存在时自动生成 |
| `AIRHAND_CERT_NAMES` | `airhand,localhost` | 自动生成证书时写入的 SAN |
| `AIRHAND_DB` | 中转数据目录里的 `airhand.db`，不随 `AIRHAND_CERT` 改变 | 保存固定和已作废控制码的 SQLite 数据库。丢失后，控制码可能被分给别的被控端。数据库打不开或版本不支持时，服务器拒绝启动 |
| `AIRHAND_MAX_SESSIONS` | `4` | 每台被控端同时允许的控制端数量 |
| `AIRHAND_MAX_CONNS_PER_IP` | `128` | 同一个 IPv4 地址 / IPv6 的 /64 同时最多几条连接（网页控制台每个标签页一条；很多被控端共用一个出口 IP 时调大） |
| `AIRHAND_NEW_CODES_PER_IP` | `30` | 同一个 IPv4 地址 / IPv6 的 /48 每 10 分钟最多分配几个新控制码（取回原来的控制码不算） |
| `AIRHAND_CONNECTS_PER_MINUTE` | `6` | 同一个 IPv4 地址 / IPv6 的 /64 一分钟内最多向同一台被控端发起几次连接（不低于 `AIRHAND_MAX_SESSIONS`；很多控制端共用一个出口 IP 连同一台被控端时调大） |
| `AIRHAND_MAX_FILE_SIZE` | `50MiB` | 剪贴板传文件时，一次粘贴经中转最多传多少（可以写 `512KiB`、`2GiB` 或字节数；`0`：中转不传文件；`unlimited`：不限）。两端直连通着时不经中转，不受它限制。服务器只看得到密文，按单条流兜底，这是资源上的限制，不是安全边界 |
| `AIRHAND_MAX_TRANSFER_SIZE` | 留空 | 独立文件管理器分段传输的单批上限。需为大于 `AIRHAND_MAX_FILE_SIZE` 的有限值。原上限为 `0` 或 `unlimited` 时忽略此项。 |
| `RUST_LOG` | `info` | 日志级别 |

### 分段传输大文件

两台新版桌面端会在首次列目录时协商自动分片。只要现有中转下发了正的单流上限，就可以直接使用，无需升级中转或配置额外参数。每段大小取两端收到的较小上限。上限为 `0` 时禁止中转传文件，双方都收到 `unlimited` 时无需分片。修改服务器单流配置后，重新连接中转以读取新值。

**可选的单批上限**。若管理员还希望将独立文件管理器的每批总量限制为 2 GiB，可在支持该选项的中转上配置以下两个值。使用本仓库的 Docker Compose 时，在 `docker-compose.yml` 同级的 `.env` 中加入以下两行。

```dotenv
AIRHAND_MAX_FILE_SIZE=50MiB
AIRHAND_MAX_TRANSFER_SIZE=2GiB
```

仅在需要增加单批限制时，从包含该选项的源码运行 `docker compose up -d --build airhand`，再重新连接两台已更新的桌面端。独立文件管理器队列会显示单批上限和每段大小。120 MiB 的文件会自动分为 50、50、20 MiB 三段，接收端只保存一个校验通过的文件。服务器只按单条流限制密文字节数，双方客户端按整批总量检查限额。旧版中转仅支持原有的 `AIRHAND_MAX_FILE_SIZE`，直接调高它也会放宽剪贴板限额。

镜像（`ghcr.io/sqlpxc/airhand-server`）基于 distroless，在容器里以 root 运行。在 Linux 宿主机上使用 rootful Docker 时，挂载目录里生成的文件通常属于 root。备份或切换服务账户时请检查所有权。

**UDP 缓冲区**：服务器把 socket 的收发缓冲区设成 8 MiB（系统默认只有约 208 KB，几十 Mbps 的画面一个突发就能把它填满、整批丢包，表现为卡顿和延迟尖峰）。Linux 内核会把超过 `net.core.rmem_max` / `wmem_max` 的部分悄悄截掉（容器里改不了，要在宿主机上改），被截掉时服务器启动时会在日志里警告：

```bash
sudo sysctl -w net.core.rmem_max=8388608 net.core.wmem_max=8388608
# 重启后仍然有效：
echo -e 'net.core.rmem_max=8388608\nnet.core.wmem_max=8388608' | sudo tee /etc/sysctl.d/90-airhand.conf
```

## 网页控制台（Docker）

网页控制台是独立的控制端，[原生桌面端](../desktop/README.md)不依赖它。被控电脑仍需运行 Airhand 被控端。访问同一网页服务的浏览器共用该服务的控制端身份，不使用桌面版的用户资料。请只允许信任的人访问。

从仓库根目录切换到 `web/` 运行 Compose。从源码构建时，`web/Dockerfile` 以仓库根目录为构建上下文，把 React 界面（`web/ui/`）和 Rust 服务（`web/src/`）打进同一个镜像。

```bash
cd web
export AIRHAND_SERVER=relay.example.com:4433 AIRHAND_SERVER_FP="<服务器证书指纹>"
docker compose up -d
```

然后用浏览器打开：

- 运行容器的这台电脑：`http://localhost:8080`
- 其它电脑：`https://<这台电脑的地址>:8080`

同一个端口同时支持 HTTP 和 HTTPS。WebCodecs 视频解码要求 HTTPS 或 localhost。首次启动时生成的自签名 HTTPS 证书保存在 `web/data/`。浏览器首次提示时请先核实证书再继续。需要 Chrome / Edge、Safari 16.4+ 或 Firefox 130+。

环境变量（见 `web/docker-compose.yml` 和 `web/.env.example`）：

| 变量 | 默认值 | 说明 |
|---|---|---|
| `AIRHAND_SERVER` | Compose 必填，直接运行时为 `127.0.0.1:4433` | 中转服务器地址 `host:port` |
| `AIRHAND_WEB_DATA_DIR` | 程序旁的 `data/` | 独立部署时可指定绝对路径。Docker 镜像已设为 `/data` |
| `AIRHAND_SERVER_FP` | 空 | 固定已核实的中转证书指纹。留空则首次连接时记住证书，以后证书变化时拒绝连接 |
| `AIRHAND_SERVER_TRUST` | 网页控制台数据目录里的 `server-trust.txt` | 首次连接的信任记录。更改信任前请独立核实新证书 |
| `AIRHAND_NAME` | `Airhand Web` | 被控端托盘里“谁在控制”显示的名称 |
| `AIRHAND_WEB_IDENTITY` | 网页控制台数据目录里的 `controller-key.txt` | 所有标签页共用的控制端私钥，丢失后需重新配对。端到端加密的终点是网页控制台，它所在的机器看得到画面（见[安全](security.zh-CN.md#端到端加密)） |
| `AIRHAND_WEB_PASSWORD` | 空 | 访问密码：浏览器弹出登录框，用户名随意。留空则任何能访问这个端口的人都能使用控制台（连接每台电脑仍然需要它的控制码） |
| `AIRHAND_WEB_PORT` | `8080` | 映射到宿主机的端口 |
| `AIRHAND_WEB_LISTEN` | `0.0.0.0:8080` | 服务监听的 TCP 地址，HTTP 和 HTTPS 共用 |
| `AIRHAND_WEB_ROOT` | Docker 内为 `/usr/share/airhand/www`；从 `web/` 运行时为 `ui/dist` | 只放公开的静态资源，不能放私有数据或链接 |
| `AIRHAND_VERSION` | `latest` | 使用的镜像版本（见[镜像与升级](#镜像与升级)） |
| `AIRHAND_WEB_CERT_NAMES` | `localhost` | 自动生成 HTTPS 证书时写入的域名 / IP（逗号分隔）。想把证书导入系统信任时，填上实际访问用的地址 |
| `AIRHAND_WEB_CERT` / `AIRHAND_WEB_KEY` | 网页控制台数据目录里的 `cert.pem` / `key.pem` | HTTPS 证书和私钥。修改路径不影响身份或信任文件的位置 |
| `RUST_LOG` | `info` | 日志级别 |

- 每个浏览器标签页是一个独立的控制台，有自己到中转服务器的连接；关闭或刷新标签页会断开它的会话（有会话时浏览器会先确认）。和网页服务的连接断了会自动重连，会话随后自动恢复
- 画面要等浏览器收到后才确认，被控端的在途控制因此把“服务 → 浏览器”这段网络也算进去，这段网络慢时画面不会越积越多。工具栏显示的延迟 = 服务到被控端的往返 + 浏览器到服务的往返，所以服务最好部署在离浏览器近的地方（例如同一个局域网）
- 剪贴板用的是浏览器的剪贴板：对方复制的文本写进本机剪贴板（页面在前台时）；本机复制的文本在回到这个页面时发给对方，需要浏览器允许读取剪贴板（Chrome / Edge 第一次会询问）。Firefox 不允许网页自动读取剪贴板，只能从对方同步过来
- 不全屏时，Ctrl+W、Ctrl+T 等快捷键会被浏览器拦截；全屏时 Chrome / Edge 会锁定键盘，Win、Alt+Tab 等也发给远端
- 放在反向代理后面（例如用自己的域名和证书）：代理到容器的 `http://…:8080`，需要转发 WebSocket（`/ws`）并保留 `Host` 头（或设置 `X-Forwarded-Host`），否则会被当成跨站请求拒绝。可以放在子路径下
- 镜像（`ghcr.io/sqlpxc/airhand-web`）和中转镜像一样基于 distroless，在容器中以 root 运行。只需要出站的 UDP（到中转服务器）和入站的这一个 TCP 端口

## 镜像与升级

每次发布新版本时，中转服务器和网页控制台的 Docker 镜像也会发布到 GitHub Container Registry，支持 linux/amd64 和 linux/arm64：

| 镜像 | 用途 |
|---|---|
| `ghcr.io/sqlpxc/airhand-server` | 中转服务器（`docker-compose.yml`） |
| `ghcr.io/sqlpxc/airhand-web` | 网页控制台（`web/docker-compose.yml`） |

每个版本都有版本号标签（`X.Y.Z`，预发布版是 `X.Y.Z-rc.N`）；正式版还会更新次版本标签（`X.Y`）和 `latest`。

两个 Compose 文件默认用 `latest`，也就是最新的正式版。`docker compose up -d` 时本机还没有这个镜像就拉取，拉不到（例如这个平台没有发布的镜像）才从源码构建；本机已经有了就直接用，不会自己更新。

- **升级**：保留并备份原数据目录，在各服务的 Compose 文件所在目录运行：

  ```bash
  docker compose pull     # 拉取最新的镜像
  docker compose up -d    # 沿用原挂载目录，重新创建容器
  ```

- **固定版本**：在对应的 `.env` 中写入 `AIRHAND_VERSION=X.Y.Z`，将 `X.Y.Z` 替换为实际的发布标签。升级时修改标签，再执行上面两条命令；回退时恢复目标版本和对应备份
- **从源码构建**（改了代码，或者要用还没发布的改动）：`docker compose up -d --build`。构建出来的镜像也用上面的名字，之后执行 `docker compose pull` 会把它换回发布的镜像
- 不用 Compose 也可以直接运行，例如中转服务器（环境变量用 `-e` 传入）：

  ```bash
  docker run -d --name airhand-server --restart unless-stopped \
    -p 4433:4433/udp -v "$PWD/data:/data" ghcr.io/sqlpxc/airhand-server:latest
  ```
