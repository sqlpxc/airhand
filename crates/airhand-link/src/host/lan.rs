//! 局域网被控端监听器与会话的生命周期。

use std::sync::Arc;
use std::time::Duration;

use airhand_proto::handshake::MAX_MSG;
use airhand_proto::lan::{LanConnect, LanReject, LanReply};
use airhand_proto::session::ByeReason;
use airhand_proto::signal::Peer;
use airhand_proto::{LAN_PAIRING_CODE, LAN_VERSION};
use anyhow::{Result, anyhow, ensure};
use quinn::Connection;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, warn};

use super::{HostCmd, Incoming};
use crate::lan::{BOOTSTRAP_TIMEOUT, Listener, MAX_CONNECT};
use crate::lanes::{Router, Via};
use crate::wire::{read_msg, write_msg};

const LAN_HANDSHAKES: usize = 16;
const LAN_SESSIONS: usize = 64;
const LAN_CLOSE_GRACE: Duration = Duration::from_secs(1);
/// 局域网监听器分配的会话 ID 从此编号的下一个值开始。
pub const LAN_SESSION_ID_BASE: u64 = 1 << 40;

/// 在已经绑定的局域网监听器上接受控制端。`session` 可复用与 [`super::run`] 相同的回调。
/// 关闭命令通道或丢掉此 future 时，监听和会话随之停止。
/// [`HostCmd::KickAll`] 通知当前会话发送 Bye；局域网配对码由调用方管理。
pub async fn run_lan<S, F>(
    listener: Listener,
    name: &str,
    os: &str,
    session: S,
    mut cmds: mpsc::UnboundedReceiver<HostCmd>,
) where
    S: Fn(Incoming) -> F + Send + Sync + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let mut tasks = JoinSet::new();
    let handshakes = Arc::new(Semaphore::new(LAN_HANDSHAKES));
    let sessions = Arc::new(Semaphore::new(LAN_SESSIONS));
    let (kick, _) = watch::channel(ByeReason::Kicked);
    let mut next_id = LAN_SESSION_ID_BASE;
    let session = Arc::new(session);
    let host_name: String = name.chars().take(64).collect();
    let host_os: String = os.chars().take(64).collect();
    loop {
        tokio::select! {
            incoming = listener.0.accept() => {
                let Some(incoming) = incoming else { break };
                let Ok(handshake) = handshakes.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                next_id += 1;
                let session_id = next_id;
                let host_name = host_name.clone();
                let host_os = host_os.clone();
                let session = session.clone();
                let sessions = sessions.clone();
                let kick = kick.subscribe();
                tasks.spawn(async move {
                    let boot = tokio::time::timeout(
                        BOOTSTRAP_TIMEOUT,
                        bootstrap(incoming, session_id, host_name, host_os, sessions),
                    ).await;
                    drop(handshake);
                    let (connection, init, _permit) = match boot {
                        Ok(Ok(Some(accepted))) => accepted,
                        Ok(Ok(None)) => return,
                        Ok(Err(error)) => {
                            debug!(session_id, "LAN bootstrap failed: {error:#}");
                            return;
                        }
                        Err(_) => {
                            debug!(session_id, "LAN bootstrap timed out");
                            return;
                        }
                    };
                    let conn = &connection.0;
                    let (router, _router) = Router::start_with_via(conn, Via::Direct);
                    let run = session(Incoming {
                        conn: conn.clone(),
                        router,
                        session_id,
                        init,
                        code: LAN_PAIRING_CODE,
                        // 名称由加密的握手介绍提供（见 Admitted）；引导消息只提供地址。
                        peer: Peer { name: String::new(), ip: conn.remote_address().ip().to_canonical() },
                        kick,
                        direct: None,
                        file_limit: None,
                        lan: true,
                    });
                    tokio::pin!(run);
                    tokio::select! {
                        () = &mut run => {
                            // 给会话最后发出的拒绝或 Bye 留出送达时间。
                            let _ = tokio::time::timeout(LAN_CLOSE_GRACE, conn.closed()).await;
                        }
                        _ = conn.closed() => {
                            let _ = tokio::time::timeout(LAN_CLOSE_GRACE, run).await;
                        }
                    }
                });
            }
            result = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = result {
                    warn!(%error, "LAN session task failed");
                }
            }
            cmd = cmds.recv() => match cmd {
                Some(HostCmd::KickAll) => { kick.send_replace(ByeReason::Kicked); }
                Some(HostCmd::NewCode) => {}
                None => break,
            }
        }
    }
    listener
        .0
        .close(quinn::VarInt::from_u32(0), b"LAN listener stopped");
}

async fn bootstrap(
    incoming: quinn::Incoming,
    session_id: u64,
    host_name: String,
    host_os: String,
    sessions: Arc<Semaphore>,
) -> Result<Option<(LanHostConnection, Vec<u8>, OwnedSemaphorePermit)>> {
    let connection = LanHostConnection(incoming.await?);
    let (mut send, mut recv) = connection.0.accept_bi().await?;
    let LanConnect { version, init } = read_msg(&mut recv, MAX_CONNECT, &mut Vec::new())
        .await?
        .ok_or_else(|| anyhow!("missing LAN connect message"))?;
    ensure!(init.len() <= MAX_MSG, "LAN handshake init is too large");
    let permit = if version != LAN_VERSION {
        Err(LanReject::Incompatible { host: LAN_VERSION })
    } else {
        sessions
            .try_acquire_owned()
            .map_err(|_| LanReject::HostBusy)
    };
    let reply = match &permit {
        Ok(_) => LanReply::Accepted {
            session_id,
            host_name,
            host_os,
        },
        Err(reason) => LanReply::Rejected { reason: *reason },
    };
    write_msg(&mut send, &reply).await?;
    send.finish()?;
    if let Ok(permit) = permit {
        return Ok(Some((connection, init, permit)));
    }
    // 等回复被确认后才关闭，否则对端可能只收到 CONNECTION_CLOSE。
    let _ = send.stopped().await;
    Ok(None)
}

struct LanHostConnection(Connection);

impl Drop for LanHostConnection {
    fn drop(&mut self) {
        crate::lan::close(&self.0);
    }
}
