//! Unix-socket server for `styr` (CLI and hook helper).

use crate::daemon::Daemon;
use crate::daemon::{task::ClosedTaskPage, team::ClaimActor};
use anyhow::{Context, Result, bail, ensure};
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use styr_core::ipc::{MAX_FRAME_BYTES, Request, Response};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

/// macOS limits `sun_path` to 104 bytes including the NUL.
const MAX_SOCKET_PATH: usize = 103;

/// styrd's socket, once bound (a night's jail keeps agent-written code off it).
pub(crate) static SOCKET: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

pub(crate) fn human_task(
    daemon: &Arc<Daemon>,
    req: Request,
    peer_pid: Option<u32>,
) -> Result<Response> {
    let launch = match &req {
        Request::HumanTaskClaim { launch_id, .. }
        | Request::HumanTaskUnclaim { launch_id, .. }
        | Request::HumanTaskReturn { launch_id, .. }
        | Request::HumanTaskHandoff { launch_id, .. } => launch_id.as_deref(),
        _ => None,
    };
    let caller = daemon.local_caller(peer_pid, launch);
    if launch.is_some() {
        caller.launch()?;
    }
    ensure!(
        caller.is_owner(),
        "only the machine owner may view the task queue, claim, release, hand off or return tasks; run this from your own terminal"
    );
    let actor = ClaimActor::LocalOwner;
    let result = match req {
        Request::HumanTaskQueue { closed } => {
            ensure!(
                closed.is_none_or(|limit| limit <= 100),
                "closed_limit must be between 0 and 100"
            );
            let page = closed.map(|limit| ClosedTaskPage {
                limit,
                before: None,
            });
            let (tasks, next_closed_before) = daemon.task_queue_page(None, true, page)?;
            return Ok(Response::HumanTaskQueue {
                tasks,
                next_closed_before,
            });
        }
        Request::HumanTaskClaim { id, .. } => daemon
            .claim_task(actor, id)
            .map(|claim| Response::HumanTaskClaim { claim }),
        Request::HumanTaskUnclaim { id, .. } => daemon
            .unclaim_task(actor, id)
            .map(|cleared| Response::HumanTaskUnclaimed { cleared }),
        Request::HumanTaskReturn { id, reason, .. } => {
            let task = daemon.return_task(&id, &reason, actor)?;
            return Ok(Response::HumanTask {
                task,
                answers_path: None,
            });
        }
        Request::HumanTaskHandoff { id, to, note, .. } => daemon
            .hand_off_task(actor, id, to, note)
            .map(|claim| Response::HumanTaskClaim { claim }),
        _ => bail!("unexpected human task request"),
    };
    result.map_err(|error| anyhow::Error::msg(error.1))
}

pub fn bind(socket: &Path) -> Result<UnixListener> {
    if socket.as_os_str().len() > MAX_SOCKET_PATH {
        bail!(
            "socket path too long ({} bytes): {}",
            socket.as_os_str().len(),
            socket.display()
        );
    }
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    // The caller holds the instance lock, so an existing socket file is stale.
    match std::fs::remove_file(socket) {
        Ok(()) => tracing::info!("removed stale socket {}", socket.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("removing stale socket"),
    }
    let listener =
        UnixListener::bind(socket).with_context(|| format!("binding {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    let _ = SOCKET.set(
        socket
            .canonicalize()
            .unwrap_or_else(|_| socket.to_path_buf()),
    );
    Ok(listener)
}

pub async fn serve(
    daemon: Arc<Daemon>,
    listener: UnixListener,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    tokio::pin!(shutdown);
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                // A hook dropped by daemon shutdown did not answer in the terminal.
                daemon.broker.stop();
                connections.shutdown().await;
                return Ok(());
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let d = daemon.clone();
                    connections.spawn(async move {
                        if let Err(e) = connection(d, stream).await {
                            tracing::debug!("ipc connection: {e:#}");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            },
        }
    }
}

async fn connection(daemon: Arc<Daemon>, stream: UnixStream) -> Result<()> {
    // Tokio uses LOCAL_PEEREPID on macOS and SO_PEERCRED on Linux.
    let peer_pid = stream
        .peer_cred()
        .ok()
        .and_then(|cred| cred.pid())
        .and_then(|pid| u32::try_from(pid).ok());
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read.take(MAX_FRAME_BYTES as u64));
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let response = match serde_json::from_str::<Request>(&line) {
        Ok(req) => {
            // A hook may wait here for minutes (permission from the phone). If its
            // process goes away meanwhile (EOF), drop the request: that cancels the
            // wait and records the request as answered in the terminal.
            let handle = daemon.handle_from_peer(req, peer_pid);
            tokio::pin!(handle);
            let mut probe = [0u8; 1];
            tokio::select! {
                r = &mut handle => r,
                _ = reader.read(&mut probe) => {
                    tracing::debug!("ipc client went away before its answer");
                    return Ok(());
                }
            }
        }
        Err(e) => Response::Error {
            message: format!("bad request: {e}"),
        },
    };
    let mut out = serde_json::to_vec(&response)?;
    out.push(b'\n');
    write.write_all(&out).await?;
    if matches!(response, Response::DaemonRestarting { .. }) {
        // Only now: the shutdown drops connections, and the caller waits for this one.
        daemon.self_restart.begin();
    }
    write.shutdown().await?;
    Ok(())
}
