# Deployment: relay server and web console

[← Back to README](../README.md) · [简体中文](deploy.zh-CN.md)

**Keep the existing data directories when upgrading.** Install standalone services in separate directories. Each uses `data/` next to its executable. Stop the service, replace the binary in place and restart.

Both Compose files use `./data:/data`: `data/` for the relay and `web/data/` for the web console. To change the host directory, edit only the left side, e.g. `/srv/airhand/relay:/data`.

For standalone services, set the [data directory](storage.md#relay-and-web-console) with `AIRHAND_RELAY_DATA_DIR` or `AIRHAND_WEB_DATA_DIR`. A custom certificate path selects only the certificate.

## Relay server

From the repository root, start the relay on **UDP 4433**:

```bash
docker compose up -d
docker compose logs airhand | grep fingerprint
```

Keep the whole relay directory private. Clients recognize the certificate by its fingerprint; `airhand.db` holds the control-code bindings. Back up the directory with the service stopped, including any `-wal` and `-shm` files. The relay initializes an empty database or opens the current schema (SQLite `user_version = 3`). It refuses to start with other versions rather than converting or clearing existing data.

Upgrade the clients, web console service and relay together. All use signaling v10 and send video on one QUIC stream per frame. [Frame streams and reference invalidation](architecture.md#frame-streams-and-reference-invalidation)

**Dual-stack candidates**: the relay now listens on both IPv4 and IPv6 by default. Check firewall rules for both, or set `AIRHAND_LISTEN=0.0.0.0:4433` for IPv4 only. To discover both public mappings, configure clients with a relay hostname that has A and AAAA records. UDP on both families must reach the same relay with the same certificate. Check that Docker networking or UDP proxies preserve source IPs and ports; publishing a port alone may not preserve IPv6 sources. With an IP literal, a single-stack network or an unreachable second family, clients keep the original mapping and local interface candidates. No third-party STUN service is contacted.

Environment variables (see `docker-compose.yml`):

| Variable | Default | Description |
|---|---|---|
| `AIRHAND_LISTEN` | `[::]:4433` | Dual-stack UDP. If unset and dual stack is unavailable, falls back to `0.0.0.0:4433` |
| `AIRHAND_RELAY_DATA_DIR` | `data/` beside the binary | Optional absolute path for standalone deployments. The Docker image sets `/data` |
| `AIRHAND_CERT` / `AIRHAND_KEY` | `cert.pem` / `key.pem` in the relay directory | TLS certificate and private key; generated when both are absent |
| `AIRHAND_CERT_NAMES` | `airhand,localhost` | SANs written into an auto-generated certificate |
| `AIRHAND_DB` | `airhand.db` in the relay directory, independent of `AIRHAND_CERT` | SQLite database of fixed and retired codes. Losing it can release codes to other hosts. If the database cannot be opened or has an unsupported version, startup fails |
| `AIRHAND_MAX_SESSIONS` | `4` | Max simultaneous controllers per host |
| `AIRHAND_MAX_CONNS_PER_IP` | `128` | Max simultaneous connections per IPv4 address / IPv6 /64 (a web console uses one per browser tab; raise it if many hosts share one public IP) |
| `AIRHAND_NEW_CODES_PER_IP` | `30` | Max fresh control codes per IPv4 address / IPv6 /48 per 10 minutes (getting an existing code back doesn't count) |
| `AIRHAND_CONNECTS_PER_MINUTE` | `6` | Max connections per minute from one IPv4 address / IPv6 /64 to the same host (never lower than `AIRHAND_MAX_SESSIONS`; raise it if many controllers behind one public IP connect to the same host) |
| `AIRHAND_MAX_FILE_SIZE` | `50MiB` | Clipboard file transfer: the most one paste may send through the relay (`512KiB`, `2GiB` or a byte count; `0`: the relay carries no files; `unlimited`: no limit). Doesn't apply while the two ends have a direct path. The server only sees ciphertext and enforces it per stream: it's a resource limit, not a security boundary |
| `AIRHAND_MAX_TRANSFER_SIZE` | unset | Optional batch limit for segmented file-manager transfers. Use a finite value larger than `AIRHAND_MAX_FILE_SIZE`. Ignored when the original limit is `0` or `unlimited`. |
| `RUST_LOG` | `info` | Log level |

### Segmented large transfers

Two updated desktop apps negotiate automatic segmentation on their first directory listing. Existing relays already advertise the stream size, so no relay update or setting change is required. The smaller advertised limit wins. Zero prohibits relaying file data. If both report unlimited, the transfer needs no segmentation. Reconnect to the relay to refresh changed limits.

**Optional batch limit**. To additionally restrict each file manager batch to 2 GiB on a relay supporting this option, use the following settings in the `.env` file next to this checkout’s `docker-compose.yml`.

```dotenv
AIRHAND_MAX_FILE_SIZE=50MiB
AIRHAND_MAX_TRANSFER_SIZE=2GiB
```

To apply that optional batch limit, run `docker compose up -d --build airhand` from a checkout that includes the option, then reconnect both updated desktop apps. The file manager queue shows the batch and segment limits. A 120 MiB file uses three streams of 50, 50 and 20 MiB and appears as one verified file at the destination. The relay enforces the wire budget per stream. The clients enforce the aggregate selection size. On older relays, increasing `AIRHAND_MAX_FILE_SIZE` also increases the clipboard limit.

The distroless image (`ghcr.io/sqlpxc/airhand-server`) runs as root inside the container. With rootful Docker on Linux, the files it creates in the bind mount normally belong to root. Check ownership when backing up or switching to a different service account.

**UDP buffers**: the server sets its socket's send and receive buffers to 8 MiB (the system default is only about 208 KB, which a burst of video at a few tens of Mbps fills up, dropping whole batches of packets: stutter and latency spikes). The Linux kernel silently caps anything above `net.core.rmem_max` / `wmem_max` (this can't be changed from inside the container; set it on the host), and the server logs a warning at startup when that happens:

```bash
sudo sysctl -w net.core.rmem_max=8388608 net.core.wmem_max=8388608
# to keep it after a reboot:
echo -e 'net.core.rmem_max=8388608\nnet.core.wmem_max=8388608' | sudo tee /etc/sysctl.d/90-airhand.conf
```

## Web console (Docker)

The web console is a separate controller, not a dependency of the [native desktop app](../desktop/README.md#english). The computer being controlled still needs an Airhand host. Browsers using this service share its controller identity, not your desktop profile. Restrict access to trusted users.

From the repository root, switch to `web/` for Compose. A source build uses `web/Dockerfile` with the repository root as its build context, packaging the React UI (`web/ui/`) with the Rust service (`web/src/`).

```bash
cd web
export AIRHAND_SERVER=relay.example.com:4433 AIRHAND_SERVER_FP="<relay certificate fingerprint>"
docker compose up -d
```

Then open it in a browser:

- On the computer running the container: `http://localhost:8080`
- From other computers: `https://<this computer's address>:8080`

The same port speaks both HTTP and HTTPS. WebCodecs requires HTTPS or localhost. The self-signed HTTPS certificate is generated on first start and kept in `web/data/`. Verify it before accepting the first browser warning. Needs Chrome / Edge, Safari 16.4+ or Firefox 130+.

Environment variables (see `web/docker-compose.yml` and `web/.env.example`):

| Variable | Default | Description |
|---|---|---|
| `AIRHAND_SERVER` | Required by Compose; `127.0.0.1:4433` otherwise | Relay server address `host:port` |
| `AIRHAND_WEB_DATA_DIR` | `data/` beside the binary | Optional absolute path for standalone deployments. The Docker image sets `/data` |
| `AIRHAND_SERVER_FP` | empty | Pin the verified relay certificate fingerprint. If unset, the first certificate is remembered and a different one is refused later |
| `AIRHAND_SERVER_TRUST` | `server-trust.txt` in the web directory | First-use trust record. Independently verify certificate changes before updating trust |
| `AIRHAND_NAME` | `Airhand Web` | The name shown in the host's tray under who is controlling it |
| `AIRHAND_WEB_IDENTITY` | `controller-key.txt` in the web directory | Private controller key shared by all tabs. Losing it requires pairing again. End-to-end encryption ends at the console, so the machine running it can see the picture (see [Security](security.md#end-to-end-encryption)) |
| `AIRHAND_WEB_PASSWORD` | empty | Access password: the browser shows a login prompt, any user name works. Empty means anyone who can reach the port can use the console (connecting to a computer still needs its control code) |
| `AIRHAND_WEB_PORT` | `8080` | Port published on the Docker host |
| `AIRHAND_WEB_LISTEN` | `0.0.0.0:8080` | Service TCP listener for both HTTP and HTTPS |
| `AIRHAND_WEB_ROOT` | `/usr/share/airhand/www` in Docker; `ui/dist` when run from `web/` | Public static files only. Keep all private data and links out of this directory |
| `AIRHAND_VERSION` | `latest` | Image version to run (see [Images and upgrades](#images-and-upgrades)) |
| `AIRHAND_WEB_CERT_NAMES` | `localhost` | Names / IPs written into the generated HTTPS certificate (comma-separated). List the address you actually use if you want the OS to trust the certificate |
| `AIRHAND_WEB_CERT` / `AIRHAND_WEB_KEY` | `cert.pem` / `key.pem` in the web directory | HTTPS certificate and key. Changing them does not move identity or trust files |
| `RUST_LOG` | `info` | Log level |

- Each browser tab is a separate console with its own connection to the relay; closing or reloading the tab disconnects its sessions (the browser asks first while there are sessions). If the connection to the web service drops, the page reconnects and the sessions resume on their own
- Frames are acknowledged only once the browser has them, so the host's in-flight control covers the service-to-browser link too, and a slow link there doesn't make frames pile up. The latency in the toolbar is the service-host round trip plus the browser-service round trip, so run the service close to the browser (on the same LAN, for example)
- The clipboard is the browser's: text copied on the remote computer is written to this computer's clipboard (while the page is in front); text copied here is sent when you come back to the page, which needs the browser's permission to read the clipboard (Chrome / Edge ask the first time). Firefox doesn't let pages read the clipboard on their own, so there it only syncs from the remote side
- Outside fullscreen the browser keeps some shortcuts (Ctrl+W, Ctrl+T…) for itself; in fullscreen Chrome / Edge lock the keyboard, so the Win key, Alt+Tab and the like go to the remote computer
- Behind a reverse proxy (for your own domain and certificate): proxy to the container's `http://…:8080`, forward WebSockets (`/ws`) and keep the `Host` header (or set `X-Forwarded-Host`), otherwise the WebSocket is rejected as cross-site. A sub-path works too
- The distroless image (`ghcr.io/sqlpxc/airhand-web`) runs as root like the relay image. It only needs outbound UDP (to the relay) and this one inbound TCP port

## Images and upgrades

Every release also publishes the Docker images of the relay server and the web console to the GitHub Container Registry, for linux/amd64 and linux/arm64:

| Image | For |
|---|---|
| `ghcr.io/sqlpxc/airhand-server` | Relay server (`docker-compose.yml`) |
| `ghcr.io/sqlpxc/airhand-web` | Web console (`web/docker-compose.yml`) |

Every release is tagged with its version (`X.Y.Z`; pre-releases `X.Y.Z-rc.N`); stable releases also move the minor-version tag (`X.Y`) and `latest`.

Both Compose files use `latest`, the newest stable release, by default. `docker compose up -d` pulls the image if it isn't on the machine yet, and builds it from source only if the pull fails (for example, when there's no published image for this platform); an image already on the machine is used as is and never updated on its own.

- **Upgrade**: keep and back up the existing data directories. In each service's Compose directory:

  ```bash
  docker compose pull     # fetch the newest image
  docker compose up -d    # recreate the container with the same mount
  ```

- **Pin a version**: put `AIRHAND_VERSION=X.Y.Z` in the appropriate `.env` file, replacing `X.Y.Z` with the release tag. To update, change the tag and repeat the commands above. For rollback, restore the chosen release and its matching backup
- **Build from source** (you changed the code, or want changes that aren't released yet): `docker compose up -d --build`. The built image gets the same name as above, so a later `docker compose pull` replaces it with the published one
- Without Compose, run the image directly, e.g. the relay (pass environment variables with `-e`):

  ```bash
  docker run -d --name airhand-server --restart unless-stopped \
    -p 4433:4433/udp -v "$PWD/data:/data" ghcr.io/sqlpxc/airhand-server:latest
  ```
