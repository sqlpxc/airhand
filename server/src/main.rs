//! Airhand 中转服务器。
//!
//! 环境变量：
//! * `AIRHAND_LISTEN`        监听地址，默认 `[::]:4433`（UDP 双栈，不可用时回退 IPv4）
//! * `AIRHAND_RELAY_DATA_DIR`  可选的中转数据目录（绝对路径）。默认是程序旁的 `data/`，仓库内的 Cargo 构建用 `data/relay/`
//! * `AIRHAND_CERT`          证书路径，默认数据目录里的 `cert.pem`
//! * `AIRHAND_KEY`           私钥路径，默认数据目录里的 `key.pem`（两者都不存在时自动生成）
//! * `AIRHAND_DB`            SQLite 数据库（固定控制码的绑定表、作废了的控制码，见 [`codes`]），默认数据目录里的 `airhand.db`，不跟随证书路径
//! * `AIRHAND_CERT_NAMES`    自动生成证书时的 SAN，逗号分隔，默认 `airhand,localhost`
//! * `AIRHAND_MAX_SESSIONS`  每台被控端最多同时被几个控制端连接，默认 4
//! * `AIRHAND_MAX_CONNS_PER_IP` 同一个来源（IPv4 地址 / IPv6 的 /64）最多同时有几条连接，默认 128
//!   （网页控制台每个标签页一条；公司出口 IP 后面可能有很多台被控端）
//! * `AIRHAND_NEW_CODES_PER_IP` 同一个来源（IPv4 地址 / IPv6 的 /48）10 分钟内最多分配几个新控制码，默认 30
//!   （取回原来的控制码不算）
//! * `AIRHAND_CONNECTS_PER_MINUTE` 同一个来源（IPv4 地址 / IPv6 的 /64）一分钟内最多向同一台被控端发起几个会话，默认 6
//!   （不低于 `AIRHAND_MAX_SESSIONS`；带重连凭证的也算）
//! * `AIRHAND_MAX_FILE_SIZE` 剪贴板传文件时一次粘贴经中转最多传多少，默认 `50MiB`（可以写 `512KiB`、`2GiB`、字节数；
//!   `0`：中转不传文件，只能走直连；`unlimited`：不限）。直连通着时不受它限制（见 `airhand_proto::files`）
//! * `AIRHAND_MAX_TRANSFER_SIZE` 独立文件管理器可选的分段传输单批上限，必须大于有限的非零单流上限
//! * `RUST_LOG`              日志级别，默认 `info`

mod broker;
mod codes;
mod tls;

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use airhand_paths::{Service, write_new};
use airhand_proto::ALPN;
use anyhow::{Context, Result, ensure};
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{Endpoint, EndpointConfig, ServerConfig, TransportConfig, VarInt};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tracing::info;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
}

/// 断链也是已有的目录项，不能当作第一次启动。
fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("can't inspect {}", path.display())),
    }
}

fn data_paths() -> Result<[PathBuf; 3]> {
    let overrides = ["AIRHAND_CERT", "AIRHAND_KEY", "AIRHAND_DB"].map(env_path);
    // 三个路径都指定时，甚至不要求默认目录可用。
    let paths = if overrides.iter().any(Option::is_none) {
        let base = Service::Relay.paths()?;
        let files = relay_files(&base.root, overrides)?;
        base.prepare()?;
        files
    } else {
        relay_files(Path::new(""), overrides)?
    };
    #[cfg(unix)]
    for file in &paths[1..] {
        use std::os::unix::fs::MetadataExt;
        if file.metadata().is_ok_and(|meta| meta.mode() & 0o044 != 0) {
            tracing::warn!(
                "private relay file is readable by other users: {}",
                file.display()
            );
        }
    }
    Ok(paths)
}

/// SQLite 直接创建数据库时可能使用 0644。先以 0600 独占创建空文件；
/// 如另一进程抢先创建则启动失败，不覆盖它。内存库和 SQLite URI 交给 SQLite 解释。
fn prepare_database(path: &Path) -> Result<()> {
    if path == Path::new(":memory:") || path.as_os_str().as_encoded_bytes().starts_with(b"file:") {
        return Ok(());
    }
    if present(path)? {
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_file() && !airhand_paths::is_link(&meta),
            "not a regular database file: {}",
            path.display()
        );
    } else {
        ensure!(
            !has_sidecars(path)?,
            "SQLite sidecars exist without {}; restore the complete database before starting",
            path.display()
        );
        write_new(path, b"")?;
    }
    Ok(())
}

fn has_sidecars(path: &Path) -> Result<bool> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        if present(Path::new(&file))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn relay_files(root: &Path, [cert, key, db]: [Option<PathBuf>; 3]) -> Result<[PathBuf; 3]> {
    if !root.as_os_str().is_empty() {
        ensure!(
            !present(&root.join("controller-key.txt"))?
                && !present(&root.join("server-trust.txt"))?,
            "found web console data in {}; choose a separate AIRHAND_RELAY_DATA_DIR",
            root.display()
        );
    }
    let cert = cert.unwrap_or_else(|| root.join("cert.pem"));
    let key = key.unwrap_or_else(|| root.join("key.pem"));
    let db = db.unwrap_or_else(|| root.join("airhand.db"));
    ensure!(
        cert != key && db != cert && db != key,
        "AIRHAND_CERT, AIRHAND_KEY and AIRHAND_DB must be distinct files"
    );
    Ok([cert, key, db])
}

/// 针对实时画面优化的传输参数（客户端见 `crates/airhand-link/src/net.rs`）。
///
/// QUIC 的空闲超时取两端中较短的一个：客户端设置的更短（10 秒，2 秒保活），掉线检测以客户端为准；
/// 这里的值兜底那些不发保活的连接。
pub fn transport_config() -> TransportConfig {
    let mut t = TransportConfig::default();
    // 双向流只有信令流；会话的通道是单向流，控制和大块通道每端各一条，
    // 画面每帧一条（每个会话每端同时开着的不超过 MAX_FRAME_STREAMS 条）
    t.max_concurrent_bidi_streams(VarInt::from_u32(1));
    t.max_concurrent_uni_streams(VarInt::from_u32(1024));
    t.max_idle_timeout(Some(Duration::from_secs(20).try_into().unwrap()));
    t.keep_alive_interval(Some(Duration::from_secs(4)));
    // 服务器只转发：收到就转出去，窗口只要盖住一段链路的带宽时延积（100 Mbps × 300 ms ≈ 3.75 MB）。
    // 窗口就是服务器肯替一条连接缓存多少：不读数据的一方（或者故意这样做的攻击者）最多让服务器缓存
    // 接收 16 MiB + 发送 16 MiB，而不是几百 MiB。在途的画面由应用层 ACK 控制，不靠这里的窗口：
    // 每个会话最多 码率 × (RTT + 50 ms)、不超过 4 MiB（airhand_link::flow），画面占不满发送窗口，
    // 同一连接上的 Bye 还写得进去
    t.stream_receive_window(VarInt::from_u32(4 * 1024 * 1024));
    t.receive_window(VarInt::from_u32(16 * 1024 * 1024));
    t.send_window(16 * 1024 * 1024);
    // 多会话共享一条连接。限制声音及控制数据报的缓存，满时优先发新包。
    t.datagram_receive_buffer_size(Some(256 * 1024));
    t.datagram_send_buffer_size(256 * 1024);
    // BBR：在有随机丢包的网络（Wi-Fi/跨境）上比 Cubic 更能维持吞吐，且排队延迟更低
    t.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    t
}

pub fn server_config(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .context("the certificate and private key don't match")?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.max_early_data_size = 0;

    let mut cfg = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    cfg.transport_config(Arc::new(transport_config()));
    Ok(cfg)
}

/// 两个地址族共用一个 QUIC 端点和一份控制码登记。显式指定的地址绝不改绑到别处。
fn bind_relay(configured: &str, default_port: u16) -> Result<UdpSocket> {
    use airhand_link::udp::bind;
    if !configured.is_empty() {
        let addr: SocketAddr = configured.parse().context("invalid AIRHAND_LISTEN")?;
        return bind(addr, addr.is_ipv6() && addr.ip().is_unspecified())
            .with_context(|| format!("can't listen on {addr}"));
    }
    bind((Ipv6Addr::UNSPECIFIED, default_port).into(), true)
        .or_else(|e| {
            tracing::warn!("dual-stack UDP is unavailable ({e}), trying IPv4");
            bind((Ipv4Addr::UNSPECIFIED, default_port).into(), false)
        })
        .with_context(|| format!("can't listen on UDP port {default_port}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let [cert_path, key_path, db_path] = data_paths()?;
    let names: Vec<String> = env_or("AIRHAND_CERT_NAMES", "airhand,localhost")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let max_sessions: usize = env_or("AIRHAND_MAX_SESSIONS", "4")
        .parse()
        .unwrap_or(4)
        .max(1);
    let number = |key: &str, default: usize| -> usize {
        env_or(key, &default.to_string())
            .parse()
            .unwrap_or(default)
            .max(1)
    };
    let max_conns_per_ip = number(
        "AIRHAND_MAX_CONNS_PER_IP",
        broker::Config::DEFAULT_MAX_CONNS_PER_IP,
    );
    let new_codes_per_ip = number(
        "AIRHAND_NEW_CODES_PER_IP",
        broker::Config::DEFAULT_NEW_CODES_PER_IP,
    );
    // 不低于每台被控端的会话数：不然同一个出口 IP 后面的人坐不满一台被控端
    let connects_per_minute = number(
        "AIRHAND_CONNECTS_PER_MINUTE",
        broker::Config::DEFAULT_CONNECTS_PER_MINUTE,
    )
    .max(max_sessions);
    let file_limit = match std::env::var("AIRHAND_MAX_FILE_SIZE") {
        Ok(v) if !v.trim().is_empty() => {
            parse_size(&v).with_context(|| format!("invalid AIRHAND_MAX_FILE_SIZE: {v:?}"))?
        }
        _ => Some(broker::Config::DEFAULT_FILE_LIMIT),
    };

    let manager_limit = manager_budget(file_limit, &env_or("AIRHAND_MAX_TRANSFER_SIZE", ""))?;
    if let Some(limit) = manager_limit {
        info!(
            "segmented file manager transfers: up to {} per batch",
            format_size(limit)
        );
    }

    let cert = tls::load_or_generate(&cert_path, &key_path, &names)?;
    info!("Certificate SHA-256 fingerprint: {}", cert.fingerprint);
    info!(
        "(set AIRHAND_SERVER_FP when building clients or starting the web console. For installed clients use Settings. In desktop host config.toml use fingerprint in the matching [[relays]] entry; controller trust is configured separately.)"
    );

    // 收发缓冲区调大了的 socket（见 airhand_link::udp；Linux 上还要在宿主机上调大 net.core.rmem_max / wmem_max）
    let socket = bind_relay(&env_or("AIRHAND_LISTEN", ""), 4433)?;
    let listen = socket.local_addr()?;
    let runtime = quinn::default_runtime().context("no async runtime")?;
    let endpoint = Endpoint::new(
        EndpointConfig::default(),
        Some(server_config(cert.chain, cert.key)?),
        socket,
        runtime,
    )
    .with_context(|| format!("can't listen on {listen}"))?;
    info!("Airhand server started on udp://{listen}, up to {max_sessions} sessions per host");
    match file_limit {
        None => info!("clipboard files: no limit on what the relay carries"),
        Some(0) => info!("clipboard files: not relayed (direct connections only)"),
        Some(n) => info!(
            "clipboard files: up to {} per paste through the relay (no limit on direct connections)",
            format_size(n)
        ),
    }

    prepare_database(&db_path)?;
    let broker = broker::Broker::new(broker::Config {
        max_sessions_per_host: max_sessions,
        db: Some(db_path),
        max_conns_per_ip,
        new_codes_per_ip,
        connects_per_minute,
        file_limit,
        manager_limit,
    })?;
    tokio::spawn(broker.clone().janitor());
    {
        let broker = broker.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(300));
            tick.tick().await;
            loop {
                tick.tick().await;
                let st = broker.stats();
                info!(
                    "status: {} host(s) online, {} session(s) ({} still starting), {} fixed control code(s), \
                     {} retired control code(s), {} of clipboard files relayed since startup",
                    st.hosts,
                    st.sessions,
                    st.starting,
                    st.fixed,
                    st.retired,
                    format_size(broker.relayed_file_bytes())
                );
            }
        });
    }

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                tokio::spawn(broker.clone().handle_incoming(incoming));
            }
            _ = &mut shutdown => {
                info!("shutting down…");
                break;
            }
        }
    }
    endpoint.close(VarInt::from_u32(0), b"server shutdown");
    let _ = tokio::time::timeout(Duration::from_secs(3), endpoint.wait_idle()).await;
    broker.flush_bindings().await;
    Ok(())
}

/// 解析大小：字节数，或者带单位（`KiB` / `MiB` / `GiB`，`K` / `KB` / `M` / `MB` / `G` / `GB` 也按 1024 算，不分大小写）。
/// `unlimited` / `none` 是不限（`None`）
fn parse_size(s: &str) -> Result<Option<u64>> {
    let s = s.trim().to_ascii_lowercase();
    if s == "unlimited" || s == "none" {
        return Ok(None);
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (digits, unit) = s.split_at(split);
    let n: u64 = digits.parse().context("not a number")?;
    let shift = match unit.trim() {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 10,
        "m" | "mb" | "mib" => 20,
        "g" | "gb" | "gib" => 30,
        "t" | "tb" | "tib" => 40,
        other => anyhow::bail!("unknown unit {other:?}"),
    };
    let n = n.checked_mul(1 << shift).context("too large")?;
    Ok(Some(n))
}

fn manager_budget(stream: Option<u64>, value: &str) -> Result<Option<u64>> {
    if value.trim().is_empty() || stream.is_none() || stream == Some(0) {
        return Ok(None);
    }
    let limit = parse_size(value)
        .context("invalid AIRHAND_MAX_TRANSFER_SIZE")?
        .context("AIRHAND_MAX_TRANSFER_SIZE requires a finite size")?;
    anyhow::ensure!(
        limit > stream.unwrap(),
        "AIRHAND_MAX_TRANSFER_SIZE must exceed AIRHAND_MAX_FILE_SIZE"
    );
    Ok(Some(limit))
}

#[test]
fn segmentation_is_optional_and_cannot_enable_a_disabled_relay() {
    assert_eq!(manager_budget(Some(50 << 20), "").unwrap(), None);
    assert_eq!(manager_budget(Some(0), "2GiB").unwrap(), None);
    assert_eq!(manager_budget(None, "2GiB").unwrap(), None);
    assert_eq!(
        manager_budget(Some(50 << 20), "2GiB").unwrap(),
        Some(2 << 30)
    );
    for invalid in ["1MiB", "unlimited", "-1", "101Z"] {
        assert!(manager_budget(Some(50 << 20), invalid).is_err());
    }
}

/// 日志里的大小（二进制单位，一位小数）
fn format_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("signal");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = term.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_creation_is_private_and_does_not_replace_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay/airhand.db");
        prepare_database(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
        std::fs::write(&path, b"existing database").unwrap();
        prepare_database(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"existing database");
        assert!(prepare_database(dir.path()).is_err());
        std::fs::write(dir.path().join("other.db-wal"), b"old").unwrap();
        let missing = dir.path().join("other.db");
        assert!(prepare_database(&missing).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn relay_files_do_not_move_the_database_with_the_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("data/relay");
        let custom = dir.path().join("custom.pem");
        let db = dir.path().join("airhand.db");
        std::fs::write(&db, b"other database").unwrap();
        let paths = relay_files(&root, [Some(custom.clone()), None, None]).unwrap();
        assert_eq!(
            paths,
            [
                custom.clone(),
                root.join("key.pem"),
                root.join("airhand.db")
            ]
        );
        let explicit = relay_files(&root, [Some(custom), None, Some(db.clone())]).unwrap();
        assert_eq!(explicit[2], db);
        assert!(!root.exists());
    }

    #[test]
    fn relay_rejects_shared_console_data_and_colliding_file_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(relay_files(root, [None, None, Some(root.join("key.pem"))]).is_err());
        std::fs::write(root.join("controller-key.txt"), b"web").unwrap();
        assert!(relay_files(root, [None, None, None]).is_err());
    }

    #[test]
    fn explicit_relay_bindings_are_respected() {
        let socket = bind_relay("127.0.0.1:0", 4433).unwrap();
        assert_eq!(socket.local_addr().unwrap().ip(), Ipv4Addr::LOCALHOST);
        assert!(bind_relay("not an address", 0).is_err());
        let socket = bind_relay("", 0).unwrap();
        assert!(socket.local_addr().unwrap().ip().is_unspecified());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("50MiB").unwrap(), Some(50 << 20));
        assert_eq!(parse_size(" 512 kb ").unwrap(), Some(512 << 10));
        assert_eq!(parse_size("2G").unwrap(), Some(2 << 30));
        assert_eq!(parse_size("1048576").unwrap(), Some(1 << 20));
        assert_eq!(parse_size("0").unwrap(), Some(0));
        assert_eq!(parse_size("Unlimited").unwrap(), None);
        assert!(parse_size("lots").is_err());
        assert!(parse_size("5 parsecs").is_err());
        assert!(parse_size("99999999999999999999").is_err());
        assert_eq!(format_size(50 << 20), "50.0 MiB");
        assert_eq!(format_size(12), "12 B");
    }
}
