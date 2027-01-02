# Airhand web console · 网页控制台

**Docker Compose** (from `web/`, TCP 8080) · **Docker Compose**（在 `web/` 下，TCP 8080）：

```bash
export AIRHAND_SERVER=relay.example.com:4433 AIRHAND_SERVER_FP="<SHA-256>"
docker compose up -d
```

**Build and test from source** (from `web/`) · **源码构建与测试**（在 `web/` 下）：

```sh
(cd ui && npm ci && npm test && npm run build)
cargo build --locked --release
cargo test --locked
```

- **Upgrade:** [back up](../docs/storage.md#relay-and-web-console) and keep `web/data/`. Run `docker compose pull && docker compose up -d` in `web/`. All browsers share this controller identity; restrict access and set `AIRHAND_WEB_PASSWORD` before exposing the port. [Deployment](../docs/deploy.md#web-console-docker)
- **Direct launch:** [build the UI and run the service](../docs/development.md#web-console). Standalone binaries use the adjacent `data/`; Cargo builds in this checkout use `data/web/` at the repository root. Keep private files outside `AIRHAND_WEB_ROOT` and separate from the relay.

## Backend LAN (optional)

LAN access is **off by default**. The browser still uses the console’s same-origin WebSocket. The **Rust service or container** must be able to reach the Airhand host’s LAN listener over UDP. The browser does not discover devices or dial addresses.

```sh
# From web/. Set AIRHAND_WEB_PASSWORD to a strong secret before starting.
export AIRHAND_WEB_LAN_ALLOW='192.168.1.20:4434,[fd00::20]:4434'
export AIRHAND_SERVER=lan
docker compose up -d
```

- `AIRHAND_SERVER=lan` requires a nonempty list and starts without a relay. To keep both connection methods, use your usual relay address and fingerprint instead. LAN sessions work even when that relay is offline and never fall back to it.
- Specify exact IP and port pairs, separated by commas. The usual port is `4434`. Accepted addresses are RFC 1918 IPv4, CGNAT (`100.64.0.0/10`, e.g. `100.101.102.103:4434` on Tailscale) and IPv6 ULA (`fc00::/7`). No DNS names, loopback, link-local addresses, ranges, wildcards, or port zero. A malformed entry stops startup. Restart the service after changes.
- All console users can see and use the list and share the controller identity. Restrict access and use HTTPS. Select **Backend LAN** (automatic in LAN-only mode), then type, paste or choose an allowed address. In the UI a bare IP uses port `4434`; use `IP:port` or `[IPv6]:port` to specify a different one. Choose a session type, enter the host’s pairing code when prompted, and verify the safety code. Recent devices and their host keys stay in this page only. LAN devices use the address, not a control code, a relay resume token or an online-status subscription.

---

- **升级**：[备份](../docs/storage.zh-CN.md#中转服务器与网页控制台)并保留 `web/data/`，在 `web/` 下执行 `docker compose pull && docker compose up -d`。所有浏览器共用控制端身份，开放端口前请限制访问并设置 `AIRHAND_WEB_PASSWORD`。见[部署](../docs/deploy.zh-CN.md#网页控制台docker)。
- **直接运行**：[先构建界面，再启动服务](../docs/development.zh-CN.md#网页控制台)。独立程序默认使用旁边的 `data/`，仓库内的 Cargo 构建使用仓库根目录下的 `data/web/`。私有文件须放在 `AIRHAND_WEB_ROOT` 之外，且与中转数据分开。

## 服务端局域网（可选）

**默认禁用**。浏览器仍只通过同源 WebSocket 连接控制台，不扫描局域网，也不直接连接设备。请确认**运行 Rust 服务的电脑或容器**能通过 UDP 访问被控端的 Airhand 局域网监听端口。

- 按上面的示例设置 `AIRHAND_WEB_LAN_ALLOW`。`AIRHAND_SERVER=lan` 表示只用局域网，必须指定至少一个目标，不会连接中转。如需同时支持控制码，保留原来的中转地址和指纹即可。中转离线不影响局域网连接，局域网连接失败也不会改走中转。
- 目标必须写明 IP 和端口（通常为 `4434`），多个目标用逗号分隔。接受 RFC 1918 私网 IPv4、CGNAT（`100.64.0.0/10`，例如 Tailscale 上的 `100.101.102.103:4434`）和 IPv6 ULA（`fc00::/7`，写成 `[地址]:端口`）。不接受域名、回环、链路本地地址、网段、通配符或端口 0。任一条无效都会导致启动失败。修改后重启服务。
- 所有控制台用户都能看到和使用列表中的目标，并且共用控制端身份。请限制访问、设置强密码 `AIRHAND_WEB_PASSWORD` 并使用 HTTPS。选择“服务端局域网”（仅局域网模式下自动选择），输入、粘贴或选择允许的地址。界面上只填 IP 时使用默认端口 `4434`，也可填 `IP:端口` 或 `[IPv6]:端口`。选择会话类型，按提示输入被控端的配对码并核对安全码。最近设备及其公钥只保留在当前页面中；局域网设备按地址区分，不使用控制码或中转重连凭证，也不向中转订阅在线状态。
