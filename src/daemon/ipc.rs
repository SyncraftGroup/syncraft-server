//! IPC over Unix domain sockets using newline-delimited JSON.
//!
//! The socket is global (`$XDG_DATA_HOME/syncraft/daemon.sock`): the daemon
//! manages every registered server, so commands identify the target server by
//! its management id.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::daemon::Daemon;
use crate::log_debug;
use crate::log_error;
use crate::log_info;
use console_info::msgs;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::error::Error;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum IpcRequest {
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "status")]
    Status,
    /// Re-read the registry and add/remove tenants.
    #[serde(rename = "reload")]
    Reload,
    /// Rebuild one server's manifest after `git publish`.
    #[serde(rename = "update")]
    Update {
        /// Server id.
        id: String,
    },
    #[serde(rename = "server_start")]
    ServerStart {
        id: String,
        #[serde(default)]
        no_authlib: bool,
    },
    #[serde(rename = "server_stop")]
    ServerStop {
        id: String,
        #[serde(default)]
        force: bool,
    },
    #[serde(rename = "server_restart")]
    ServerRestart {
        id: String,
        #[serde(default)]
        no_authlib: bool,
    },
    #[serde(rename = "server_send")]
    ServerSend {
        id: String,
        line: String,
        #[serde(default)]
        wait_for: Option<String>,
        #[serde(default = "default_timeout")]
        timeout_secs: u64,
    },
    #[serde(rename = "server_logs")]
    ServerLogs {
        id: String,
        #[serde(default = "default_log_lines")]
        lines: usize,
    },
    #[serde(rename = "server_script")]
    ServerScript { id: String, name: String },
    #[serde(rename = "attach")]
    Attach {
        id: String,
        #[serde(default)]
        start: bool,
        #[serde(default)]
        no_authlib: bool,
    },
}

fn default_timeout() -> u64 {
    30
}

fn default_log_lines() -> usize {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerStatus {
    /// Stable management id.
    pub id: String,
    /// Display name from the server's current config.
    pub name: String,
    pub path: String,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<crate::daemon::process::ProcessStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum IpcResponse {
    #[serde(rename = "pong")]
    Pong,
    #[serde(rename = "ok")]
    Ok,
    #[serde(rename = "status")]
    Status {
        pid: u32,
        uptime_secs: u64,
        servers: Vec<ServerStatus>,
    },
    #[serde(rename = "process")]
    Process {
        status: crate::daemon::process::ProcessStatus,
    },
    #[serde(rename = "logs")]
    Logs {
        lines: Vec<crate::daemon::process::LogLine>,
    },
    #[serde(rename = "attach")]
    Attach {
        id: String,
        status: crate::daemon::process::ProcessStatus,
    },
    #[serde(rename = "console_line")]
    ConsoleLine { source: String, line: String },
    #[serde(rename = "error")]
    Error { message: String },
}

/// Connect to the daemon's IPC socket, send a request, and return the response.
pub async fn send_request(socket_path: &Path, request: &IpcRequest) -> Result<IpcResponse, Error> {
    let stream = UnixStream::connect(socket_path).await.map_err(|e| {
        Error::Daemon(format!(
            "Failed to connect to daemon at {}: {}",
            socket_path.display(),
            e
        ))
    })?;

    let (reader, mut writer) = stream.into_split();

    let mut json = serde_json::to_string(request)
        .map_err(|e| Error::Daemon(format!("Failed to serialize IPC request: {}", e)))?;
    json.push('\n');
    writer
        .write_all(json.as_bytes())
        .await
        .map_err(|e| Error::Daemon(format!("Failed to send IPC request: {}", e)))?;
    writer
        .shutdown()
        .await
        .map_err(|e| Error::Daemon(format!("Failed to shutdown write side: {}", e)))?;

    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    buf_reader
        .read_line(&mut line)
        .await
        .map_err(|e| Error::Daemon(format!("Failed to read IPC response: {}", e)))?;

    if line.is_empty() {
        return Err(Error::Daemon("Empty IPC response from daemon".into()));
    }

    let response: IpcResponse = serde_json::from_str(&line)
        .map_err(|e| Error::Daemon(format!("Failed to parse IPC response: {}", e)))?;
    Ok(response)
}

/// Check whether the daemon is alive and responsive.
///
/// First checks the PID file, then sends a Ping over the IPC socket.
/// Returns `true` only if both checks pass.
pub fn is_daemon_alive(socket_path: &Path, pid_file: &Path) -> bool {
    if !pid_file_alive(pid_file) {
        return false;
    }

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => return false,
    };

    rt.block_on(async {
        matches!(
            send_request(socket_path, &IpcRequest::Ping).await,
            Ok(IpcResponse::Pong)
        )
    })
}

/// Return `true` if the PID file references a live process.
fn pid_file_alive(pid_file: &Path) -> bool {
    match fs::read_to_string(pid_file) {
        Ok(s) => match s.trim().parse::<i32>() {
            Ok(pid) => super::manager::process_exists(pid),
            Err(_) => false,
        },
        Err(_) => false,
    }
}

async fn send_response(writer: &mut (impl AsyncWriteExt + Unpin), response: &IpcResponse) {
    let mut json = match serde_json::to_string(response) {
        Ok(j) => j,
        Err(e) => {
            format!(
                r#"{{"type":"error","message":"Failed to serialize response: {}"}}"#,
                e
            )
        }
    };
    json.push('\n');
    let _ = writer.write_all(json.as_bytes()).await;
}

impl Daemon {
    pub(crate) async fn run_ipc(self: Arc<Self>) -> Result<(), Error> {
        let socket_path = self.global.socket_path();
        let shutdown = self.shutdown.clone();

        if socket_path.exists() {
            std::fs::remove_file(&socket_path).map_err(|e| {
                Error::Daemon(format!(
                    "Failed to remove stale socket {}: {}",
                    socket_path.display(),
                    e
                ))
            })?;
        }

        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            Error::Daemon(format!(
                "Failed to bind IPC socket at {}: {}",
                socket_path.display(),
                e
            ))
        })?;
        // The control socket accepts `stop` / `update` / `reload`; keep it private.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
        }
        log_info!("IPC server listening on {}", socket_path.display());

        let start_time = Instant::now();
        let pid = std::process::id();

        loop {
            tokio::select! {
                accept_result = listener.accept() => {
                    match accept_result {
                        Ok((stream, _addr)) => {
                            log_debug!("IPC connection accepted");
                            let this = Arc::clone(&self);
                            tokio::spawn(async move {
                                this.handle_connection(stream, pid, start_time).await;
                            });
                        }
                        Err(e) => {
                            log_error!("IPC accept error: {}", e);
                        }
                    }
                }
                _ = shutdown.wait() => {
                    log_info!("IPC server shutting down");
                    break;
                }
            }
        }

        let _ = std::fs::remove_file(&socket_path);

        Ok(())
    }

    async fn handle_connection(self: Arc<Self>, stream: UnixStream, pid: u32, start_time: Instant)
    where
        Self: Sync,
    {
        let (reader, mut writer) = stream.into_split();
        let mut buf_reader = BufReader::new(reader);
        let mut line = String::new();

        if buf_reader.read_line(&mut line).await.is_err() {
            return;
        }

        let request: IpcRequest = match serde_json::from_str(&line) {
            Ok(req) => req,
            Err(e) => {
                send_response(
                    &mut writer,
                    &IpcResponse::Error {
                        message: msgs! {
                            En: format!("Invalid request: {e}"),
                            Zh: format!("无效请求：{e}")
                        }
                        .to_string(),
                    },
                )
                .await;
                return;
            }
        };

        let response = match request {
            IpcRequest::Ping => IpcResponse::Pong,
            IpcRequest::Stop => {
                self.shutdown.trigger();
                IpcResponse::Ok
            }
            IpcRequest::Reload => match self.reload().await {
                Ok(()) => IpcResponse::Ok,
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            },
            IpcRequest::Update { id } => match self.update_server(&id).await {
                Ok(()) => IpcResponse::Ok,
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            },
            IpcRequest::Status => {
                let uptime_secs = start_time.elapsed().as_secs();
                IpcResponse::Status {
                    pid,
                    uptime_secs,
                    servers: self.status_entries().await,
                }
            }
            IpcRequest::ServerStart { id, no_authlib } => {
                match self.start_process(&id, no_authlib).await {
                    Ok(status) => IpcResponse::Process { status },
                    Err(e) => IpcResponse::Error {
                        message: e.to_string(),
                    },
                }
            }
            IpcRequest::ServerStop { id, force } => match self.stop_process(&id, force).await {
                Ok(status) => IpcResponse::Process { status },
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            },
            IpcRequest::ServerRestart { id, no_authlib } => {
                match self.restart_process(&id, no_authlib).await {
                    Ok(status) => IpcResponse::Process { status },
                    Err(e) => IpcResponse::Error {
                        message: e.to_string(),
                    },
                }
            }
            IpcRequest::ServerSend {
                id,
                line,
                wait_for,
                timeout_secs,
            } => match self
                .send_to_process(&id, line, wait_for, timeout_secs)
                .await
            {
                Ok(lines) => IpcResponse::Logs { lines },
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            },
            IpcRequest::ServerLogs { id, lines } => match self.process_logs(&id, lines).await {
                Ok(lines) => IpcResponse::Logs { lines },
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            },
            IpcRequest::ServerScript { id, name } => {
                match self.run_process_script(&id, &name).await {
                    Ok(()) => IpcResponse::Ok,
                    Err(e) => IpcResponse::Error {
                        message: e.to_string(),
                    },
                }
            }
            IpcRequest::Attach {
                id,
                start,
                no_authlib,
            } => {
                self.handle_attach(id, start, no_authlib, buf_reader, writer)
                    .await;
                return;
            }
        };

        send_response(&mut writer, &response).await;
    }

    async fn handle_attach(
        self: Arc<Self>,
        id: String,
        start: bool,
        no_authlib: bool,
        reader: BufReader<tokio::net::unix::OwnedReadHalf>,
        mut writer: tokio::net::unix::OwnedWriteHalf,
    ) {
        let process = match self.process_for(&id).await {
            Some(process) => process,
            None => {
                send_response(
                    &mut writer,
                    &IpcResponse::Error {
                        message: msgs! {
                            En: format!("Unknown server id: {id}."),
                            Zh: format!("未知服务器 id：{id}。")
                        }
                        .to_string(),
                    },
                )
                .await;
                return;
            }
        };

        if start && let Err(error) = process.start(no_authlib).await {
            send_response(&mut writer, &IpcResponse::Error { message: error }).await;
            return;
        }

        let status = process.status().await;
        send_response(
            &mut writer,
            &IpcResponse::Attach {
                id: id.clone(),
                status: status.clone(),
            },
        )
        .await;

        for line in process.tail(200).await {
            send_response(
                &mut writer,
                &IpcResponse::ConsoleLine {
                    source: line.source,
                    line: line.line,
                },
            )
            .await;
        }

        if !start
            && matches!(
                status.state,
                crate::daemon::process::ProcessState::Stopped
                    | crate::daemon::process::ProcessState::Crashed
            )
        {
            return;
        }

        log_debug!("attach: server id `{id}` state {:?}", status.state);
        let mut lines = reader.lines();
        let mut log_rx = process.subscribe();
        let shutdown = Arc::clone(&self.shutdown);
        let mut status_tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                line = log_rx.recv() => {
                    match line {
                        Ok(line) => {
                            send_response(
                                &mut writer,
                                &IpcResponse::ConsoleLine {
                                    source: line.source,
                                    line: line.line,
                                },
                            )
                            .await;
                        }
                        Err(error) => {
                            log_debug!("attach: log channel closed: {error}");
                            break;
                        }
                    }
                }
                line = lines.next_line() => {
                    match line {
                        Ok(Some(line)) => {
                            let Ok(input) = serde_json::from_str::<AttachInput>(&line) else {
                                continue;
                            };
                            if !input.line.trim().is_empty()
                                && let Err(error) = process.send(input.line).await
                            {
                                send_response(
                                    &mut writer,
                                    &IpcResponse::ConsoleLine {
                                        source: "syncraft".into(),
                                        line: msgs! {
                                            En: format!("Send failed: {error}"),
                                            Zh: format!("发送失败：{error}")
                                        }
                                        .to_string(),
                                    },
                                )
                                .await;
                            }
                        }
                        Ok(None) | Err(_) => {
                            log_debug!("attach: client input closed");
                            break;
                        }
                    }
                }
                _ = status_tick.tick() => {
                    let status = process.status().await;
                    if matches!(
                        status.state,
                        crate::daemon::process::ProcessState::Stopped
                            | crate::daemon::process::ProcessState::Crashed
                    ) {
                        log_debug!("attach: process is {:?}", status.state);
                        break;
                    }
                }
                _ = shutdown.wait() => {
                    log_debug!("attach: daemon shutdown");
                    break;
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct AttachInput {
    line: String,
}
