//! Optional local Minecraft process supervision.
//!
//! The daemon owns the Java process, keeps a line-buffered log, and exposes
//! start/stop/send/attach operations through the existing Unix-socket IPC.
//! Minecraft is never run through a HTTP control port: all control stays local
//! and is protected by the `0600` daemon socket.

use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{Mutex, RwLock, broadcast, mpsc},
};

use crate::{
    authlib,
    config::{ProcessConfig, ProcessScript, ScriptTrigger},
    daemon::Shutdown,
    paths::SyncraftPaths,
};
use console_info::{Localized, msgs};

const LOG_RING: usize = 2_000;
const STOP_POLL: Duration = Duration::from_millis(100);
const KILL_WAIT: Duration = Duration::from_secs(5);
const SCRIPT_READY_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    #[default]
    Stopped,
    Starting,
    Running,
    Stopping,
    Crashed,
}

impl ProcessState {
    pub fn label(self) -> Localized {
        match self {
            Self::Stopped => msgs! { En: "stopped", Zh: "已停止" },
            Self::Starting => msgs! { En: "starting", Zh: "启动中" },
            Self::Running => msgs! { En: "running", Zh: "运行中" },
            Self::Stopping => msgs! { En: "stopping", Zh: "停止中" },
            Self::Crashed => msgs! { En: "crashed", Zh: "已崩溃" },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessStatus {
    pub state: ProcessState,
    pub pid: Option<u32>,
    pub started_at: Option<String>,
    pub restarts: u32,
    pub last_exit: Option<i32>,
    pub log_path: String,
}

impl Default for ProcessStatus {
    fn default() -> Self {
        Self {
            state: ProcessState::Stopped,
            pid: None,
            started_at: None,
            restarts: 0,
            last_exit: None,
            log_path: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogLine {
    pub source: String,
    pub line: String,
}

pub struct LogBuffer {
    ring: Mutex<VecDeque<LogLine>>,
    tx: broadcast::Sender<LogLine>,
    file: Mutex<Option<tokio::fs::File>>,
    path: PathBuf,
}

impl LogBuffer {
    fn new(path: PathBuf) -> Self {
        let (tx, _) = broadcast::channel(1024);
        Self {
            ring: Mutex::new(VecDeque::with_capacity(LOG_RING)),
            tx,
            file: Mutex::new(None),
            path,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LogLine> {
        self.tx.subscribe()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn tail(&self, count: usize) -> Vec<LogLine> {
        let ring = self.ring.lock().await;
        let start = ring.len().saturating_sub(count);
        ring.iter().skip(start).cloned().collect()
    }

    async fn push(&self, source: &str, line: String) {
        let entry = LogLine {
            source: source.into(),
            line,
        };

        {
            let mut ring = self.ring.lock().await;
            if ring.len() >= LOG_RING {
                ring.pop_front();
            }
            ring.push_back(entry.clone());
        }

        let _ = self.tx.send(entry.clone());

        let mut file = self.file.lock().await;
        if file.is_none() {
            if let Some(parent) = self.path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            *file = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .await
                .ok();
        }
        if let Some(file) = file.as_mut() {
            let mut encoded = entry.line;
            encoded.push('\n');
            let _ = file.write_all(encoded.as_bytes()).await;
        }
    }
}

struct Inner {
    state: ProcessState,
    pid: Option<u32>,
    started_at: Option<String>,
    stdin: Option<mpsc::UnboundedSender<String>>,
    stopping: bool,
    no_authlib: bool,
    restarts: u32,
    last_exit: Option<i32>,
}

pub struct ProcessSupervisor {
    paths: SyncraftPaths,
    config: RwLock<ProcessConfig>,
    server_id: String,
    authlib_base_url: String,
    socket_path: PathBuf,
    logs: Arc<LogBuffer>,
    inner: Mutex<Inner>,
    shutdown: Arc<Shutdown>,
    exit_tx: mpsc::UnboundedSender<()>,
}

fn script_timeout_error(name: &str, pattern: Option<&str>) -> String {
    match pattern {
        Some(pattern) => msgs! {
            En: format!("Script `{name}` timed out waiting for `{pattern}`."),
            Zh: format!("脚本 `{name}` 等待 `{pattern}` 超时。")
        }
        .to_string(),
        None => msgs! {
            En: format!("Script `{name}` timed out."),
            Zh: format!("脚本 `{name}` 执行超时。")
        }
        .to_string(),
    }
}

impl ProcessSupervisor {
    pub fn new(
        paths: SyncraftPaths,
        config: ProcessConfig,
        server_id: String,
        authlib_base_url: String,
        socket_path: PathBuf,
        shutdown: Arc<Shutdown>,
    ) -> Arc<Self> {
        let log_path = paths.data().join("minecraft.log");
        let (exit_tx, exit_rx) = mpsc::unbounded_channel();
        let this = Arc::new(Self {
            paths,
            config: RwLock::new(config),
            server_id,
            authlib_base_url,
            socket_path,
            logs: Arc::new(LogBuffer::new(log_path)),
            inner: Mutex::new(Inner {
                state: ProcessState::Stopped,
                pid: None,
                started_at: None,
                stdin: None,
                stopping: false,
                no_authlib: false,
                restarts: 0,
                last_exit: None,
            }),
            shutdown,
            exit_tx,
        });

        let restart = Arc::clone(&this);
        tokio::spawn(async move {
            restart.restart_loop(exit_rx).await;
        });

        this
    }

    /// Replace the process configuration. New values apply the next time the
    /// process is started or restarted; a currently running child is left
    /// untouched.
    pub async fn update_config(&self, config: ProcessConfig) {
        *self.config.write().await = config;
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LogLine> {
        self.logs.subscribe()
    }

    pub async fn tail(&self, count: usize) -> Vec<LogLine> {
        self.logs.tail(count).await
    }

    pub async fn status(&self) -> ProcessStatus {
        let inner = self.inner.lock().await;
        ProcessStatus {
            state: inner.state,
            pid: inner.pid,
            started_at: inner.started_at.clone(),
            restarts: inner.restarts,
            last_exit: inner.last_exit,
            log_path: self.logs.path().display().to_string(),
        }
    }

    pub async fn start(self: &Arc<Self>, no_authlib: bool) -> Result<ProcessStatus, String> {
        {
            let mut inner = self.inner.lock().await;
            if matches!(
                inner.state,
                ProcessState::Running | ProcessState::Starting | ProcessState::Stopping
            ) {
                return Ok(ProcessStatus {
                    state: inner.state,
                    pid: inner.pid,
                    started_at: inner.started_at.clone(),
                    restarts: inner.restarts,
                    last_exit: inner.last_exit,
                    log_path: self.logs.path().display().to_string(),
                });
            }
            inner.state = ProcessState::Starting;
            inner.stopping = false;
            inner.no_authlib = no_authlib;
            inner.last_exit = None;
        }

        let spec = match self.command_spec(!no_authlib).await {
            Ok(spec) => spec,
            Err(error) => {
                let mut inner = self.inner.lock().await;
                inner.state = ProcessState::Stopped;
                drop(inner);
                self.logs.push("syncraft", error.clone()).await;
                return Err(error);
            }
        };

        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .current_dir(&spec.working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .envs(&spec.env);

        #[cfg(unix)]
        command.process_group(0);

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let mut inner = self.inner.lock().await;
                inner.state = ProcessState::Stopped;
                drop(inner);
                let message = msgs! {
                    En: format!("Failed to start Minecraft process: {error}"),
                    Zh: format!("启动 Minecraft 进程失败：{error}")
                }
                .to_string();
                self.logs.push("syncraft", message.clone()).await;
                return Err(message);
            }
        };

        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdin = child.stdin.take();
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<String>();

        {
            let mut inner = self.inner.lock().await;
            inner.state = ProcessState::Running;
            inner.pid = pid;
            inner.started_at = Some(Utc::now().to_rfc3339());
            inner.stdin = Some(stdin_tx.clone());
        }

        self.logs
            .push(
                "syncraft",
                format!(
                    "started {} (pid {})",
                    spec.program,
                    pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
                ),
            )
            .await;

        if let Some(stdin) = stdin {
            let logs = Arc::clone(&self.logs);
            tokio::spawn(async move {
                let mut stdin = stdin;
                let mut rx = stdin_rx;
                while let Some(line) = rx.recv().await {
                    if stdin.write_all(line.as_bytes()).await.is_err()
                        || stdin.write_all(b"\n").await.is_err()
                        || stdin.flush().await.is_err()
                    {
                        break;
                    }
                }
                drop(logs);
            });
        }

        if let Some(stdout) = stdout {
            let logs = Arc::clone(&self.logs);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    logs.push("stdout", line).await;
                }
            });
        }

        if let Some(stderr) = stderr {
            let logs = Arc::clone(&self.logs);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    logs.push("stderr", line).await;
                }
            });
        }

        let this = Arc::clone(self);
        tokio::spawn(async move {
            let status = child.wait().await;
            let exit = status.ok().and_then(|status| status.code());
            let current = {
                let mut inner = this.inner.lock().await;
                if inner.pid != pid {
                    false
                } else {
                    let was_stopping = inner.stopping;
                    let clean_exit = exit == Some(0);
                    inner.state = if was_stopping || clean_exit {
                        ProcessState::Stopped
                    } else {
                        ProcessState::Crashed
                    };
                    inner.pid = None;
                    inner.stdin = None;
                    inner.last_exit = exit;
                    if !was_stopping && !clean_exit {
                        inner.restarts = inner.restarts.saturating_add(1);
                    }
                    true
                }
            };
            if !current {
                return;
            }
            this.logs
                .push(
                    "syncraft",
                    format!(
                        "process exited{}",
                        exit.map(|code| format!(" with code {code}"))
                            .unwrap_or_default()
                    ),
                )
                .await;
            let _ = this.exit_tx.send(());
        });

        let this = Arc::clone(self);
        tokio::spawn(async move {
            Self::watch_ready(this).await;
        });

        Ok(self.status().await)
    }

    pub async fn stop(self: &Arc<Self>, force: bool) -> Result<ProcessStatus, String> {
        let (running, pid) = {
            let inner = self.inner.lock().await;
            (
                matches!(inner.state, ProcessState::Running | ProcessState::Starting),
                inner.pid,
            )
        };
        if !running {
            return Ok(self.status().await);
        }

        if !force {
            self.run_scripts(ScriptTrigger::OnStop).await;
        }

        {
            let mut inner = self.inner.lock().await;
            inner.stopping = true;
            inner.state = ProcessState::Stopping;
        }

        if !force {
            let _ = self.send("stop".into()).await;
        } else if let Some(pid) = pid {
            signal_group(pid, libc::SIGTERM);
        }

        let stop_timeout = self.config.read().await.stop_timeout_secs.max(1);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(stop_timeout);
        loop {
            if !matches!(
                self.inner.lock().await.state,
                ProcessState::Running | ProcessState::Starting | ProcessState::Stopping
            ) {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(STOP_POLL).await;
        }

        let still_running = matches!(
            self.inner.lock().await.state,
            ProcessState::Running | ProcessState::Starting | ProcessState::Stopping
        );
        if still_running && let Some(pid) = pid {
            self.logs
                .push(
                    "syncraft",
                    msgs! {
                        En: format!("Killing process group {pid}."),
                        Zh: format!("正在终止进程组 {pid}。")
                    }
                    .to_string(),
                )
                .await;
            signal_group(pid, libc::SIGTERM);
            let deadline = tokio::time::Instant::now() + KILL_WAIT;
            while tokio::time::Instant::now() < deadline {
                if !matches!(
                    self.inner.lock().await.state,
                    ProcessState::Running | ProcessState::Starting | ProcessState::Stopping
                ) {
                    break;
                }
                tokio::time::sleep(STOP_POLL).await;
            }
            if matches!(
                self.inner.lock().await.state,
                ProcessState::Running | ProcessState::Starting | ProcessState::Stopping
            ) {
                signal_group(pid, libc::SIGKILL);
            }
        }

        {
            let mut inner = self.inner.lock().await;
            inner.stopping = false;
            if matches!(
                inner.state,
                ProcessState::Running | ProcessState::Starting | ProcessState::Stopping
            ) {
                inner.state = ProcessState::Stopped;
                inner.pid = None;
                inner.stdin = None;
            }
        }
        Ok(self.status().await)
    }

    pub async fn restart(self: &Arc<Self>, no_authlib: bool) -> Result<ProcessStatus, String> {
        let _ = self.stop(false).await;
        self.start(no_authlib).await
    }

    pub async fn send(&self, line: String) -> Result<(), String> {
        let stdin = self.inner.lock().await.stdin.clone();
        let Some(stdin) = stdin else {
            return Err(msgs! {
                En: "Server is not running.",
                Zh: "服务器当前未运行。"
            }
            .to_string());
        };
        stdin.send(line).map_err(|_| {
            msgs! {
                En: "Server stdin is closed.",
                Zh: "服务器 stdin 已关闭。"
            }
            .to_string()
        })
    }

    pub async fn send_and_wait(
        &self,
        line: String,
        wait_for: Option<String>,
        timeout_secs: u64,
    ) -> Result<Vec<LogLine>, String> {
        let mut rx = self.logs.subscribe();
        self.send(line).await?;
        let Some(pattern) = wait_for else {
            return Ok(Vec::new());
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs.max(1));
        let mut output = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(msgs! {
                    En: format!("Timed out waiting for `{pattern}`."),
                    Zh: format!("等待 `{pattern}` 超时。")
                }
                .to_string());
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(line)) => {
                    output.push(line.clone());
                    if line.line.contains(&pattern) {
                        return Ok(output);
                    }
                }
                Ok(Err(_)) | Err(_) => {
                    return Err(msgs! {
                        En: format!("Timed out waiting for `{pattern}`."),
                        Zh: format!("等待 `{pattern}` 超时。")
                    }
                    .to_string());
                }
            }
        }
    }

    pub async fn run_named_script(&self, name: &str) -> Result<(), String> {
        let script = self
            .config
            .read()
            .await
            .scripts
            .iter()
            .find(|script| script.name == name)
            .cloned();
        if let Some(script) = script {
            return self.run_script(&script).await;
        }

        let path = self.find_script(name)?;
        // A bare file has no `[process.script]` entry to configure waiting.
        // Keep `.mcfunction` streaming as before and run Python scripts in the
        // background, since they may be long-running.
        let script = ProcessScript {
            name: name.to_string(),
            trigger: ScriptTrigger::Manual,
            file: Some(name.to_string()),
            commands: Vec::new(),
            wait_for: None,
            timeout_secs: 30,
            wait: path.extension().and_then(|ext| ext.to_str()) != Some("py"),
        };
        self.run_script_file(&path, &script).await
    }

    async fn restart_loop(self: Arc<Self>, mut exit_rx: mpsc::UnboundedReceiver<()>) {
        while exit_rx.recv().await.is_some() {
            let config = self.config.read().await.clone();
            let (should_restart, no_authlib) = {
                let inner = self.inner.lock().await;
                (
                    config.auto_restart
                        && !inner.stopping
                        && inner.state == ProcessState::Crashed
                        && !self.shutdown.is_signalled(),
                    inner.no_authlib,
                )
            };
            if !should_restart {
                continue;
            }

            tokio::time::sleep(Duration::from_secs(config.restart_delay_secs)).await;
            if !self.shutdown.is_signalled() {
                let _ = self.start(no_authlib).await;
            }
        }
    }

    async fn watch_ready(this: Arc<Self>) {
        let ready_pattern = this.config.read().await.ready_pattern.clone();
        let recent = this.logs.tail(200).await;
        if recent.iter().any(|line| line.line.contains(&ready_pattern)) {
            this.run_scripts(ScriptTrigger::OnStart).await;
            return;
        }

        let mut rx = this.logs.subscribe();
        let mut seen = String::new();
        let deadline = tokio::time::Instant::now() + SCRIPT_READY_TIMEOUT;
        loop {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(line)) => {
                    seen.push_str(&line.line);
                    seen.push('\n');
                    if line.line.contains(&ready_pattern) || seen.contains(&ready_pattern) {
                        this.run_scripts(ScriptTrigger::OnStart).await;
                        break;
                    }
                }
                _ => break,
            }
        }
    }

    async fn run_scripts(&self, trigger: ScriptTrigger) {
        let scripts: Vec<ProcessScript> = self
            .config
            .read()
            .await
            .scripts
            .iter()
            .filter(|script| script.trigger == trigger)
            .cloned()
            .collect();
        for script in scripts {
            if let Err(error) = self.run_script(&script).await {
                self.logs
                    .push(
                        "syncraft",
                        format!("script `{}` failed: {error}", script.name),
                    )
                    .await;
            }
        }
    }

    async fn run_script(&self, script: &ProcessScript) -> Result<(), String> {
        if let Some(file) = &script.file {
            let path = self.find_script(file)?;
            return self.run_script_file(&path, script).await;
        }

        for command in &script.commands {
            self.send_script_command(command.clone(), script).await?;
        }
        Ok(())
    }

    /// Send one command, optionally waiting for `wait_for` with `timeout_secs`.
    async fn send_script_command(
        &self,
        command: String,
        script: &ProcessScript,
    ) -> Result<(), String> {
        if script.wait && script.wait_for.is_some() {
            self.send_and_wait(command, script.wait_for.clone(), script.timeout_secs)
                .await?;
        } else {
            self.send(command).await?;
        }
        Ok(())
    }

    /// Wait until `pattern` appears in the server log, or the timeout expires.
    async fn wait_for_log(
        &self,
        mut rx: broadcast::Receiver<LogLine>,
        pattern: &str,
        timeout_secs: u64,
        script_name: &str,
    ) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs.max(1));
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(script_timeout_error(script_name, Some(pattern)));
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(line)) => {
                    if line.line.contains(pattern) {
                        return Ok(());
                    }
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err(msgs! {
                        En: "Server log closed while waiting for the script.",
                        Zh: "等待脚本时服务器日志已关闭。"
                    }
                    .to_string());
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Err(_) => return Err(script_timeout_error(script_name, Some(pattern))),
            }
        }
    }

    fn find_script(&self, name: &str) -> Result<PathBuf, String> {
        let dir = self.paths.scripts_dir();
        for candidate in [
            dir.join(name),
            dir.join(format!("{name}.mcfunction")),
            dir.join(format!("{name}.py")),
        ] {
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        Err(msgs! {
            En: format!("Script `{name}` not found in {}.", dir.display()),
            Zh: format!("在 {} 中找不到脚本 `{name}`。", dir.display())
        }
        .to_string())
    }

    async fn run_script_file(&self, path: &Path, script: &ProcessScript) -> Result<(), String> {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("mcfunction") => {
                let content = tokio::fs::read_to_string(path).await.map_err(|error| {
                    msgs! {
                        En: format!("Cannot read {}: {error}", path.display()),
                        Zh: format!("无法读取 {}：{error}", path.display())
                    }
                    .to_string()
                })?;
                // Subscribe before sending so an early marker is not missed.
                let pattern = if script.wait {
                    script.wait_for.clone()
                } else {
                    None
                };
                let rx = pattern.as_ref().map(|_| self.logs.subscribe());
                for line in content.lines() {
                    let command = line.trim();
                    if command.is_empty() || command.starts_with('#') {
                        continue;
                    }
                    self.send(command.to_string()).await?;
                }
                if let (Some(pattern), Some(rx)) = (pattern, rx) {
                    self.wait_for_log(rx, &pattern, script.timeout_secs, &script.name)
                        .await?;
                }
                Ok(())
            }
            Some("py") => {
                let python = std::env::var("SYNCRAFT_PYTHON").unwrap_or_else(|_| "python3".into());
                let mut command = Command::new(python);
                command
                    .arg(path)
                    .current_dir(self.paths.root())
                    .env("SYNCRAFT_SERVER_ID", &self.server_id)
                    .env("SYNCRAFT_SERVER_PATH", self.paths.root())
                    .env("SYNCRAFT_SOCKET", &self.socket_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut child = command.spawn().map_err(|error| {
                    msgs! {
                        En: format!("Cannot run Python script: {error}"),
                        Zh: format!("无法运行 Python 脚本：{error}")
                    }
                    .to_string()
                })?;
                let pid = child.id().unwrap_or(0);
                let mut rx = self.logs.subscribe();
                let stdout_task = child.stdout.take().map(|stdout| {
                    let logs = Arc::clone(&self.logs);
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(stdout).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            logs.push("script", line).await;
                        }
                    })
                });
                let stderr_task = child.stderr.take().map(|stderr| {
                    let logs = Arc::clone(&self.logs);
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(stderr).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            logs.push("script", line).await;
                        }
                    })
                });

                // Long-running file scripts can skip waiting and keep running
                // in the background while the daemon returns immediately.
                if !script.wait {
                    let logs = Arc::clone(&self.logs);
                    let name = script.name.clone();
                    tokio::spawn(async move {
                        let result = child.wait().await;
                        // Do not let an inherited pipe keep the reaper alive.
                        let _ = tokio::time::timeout(Duration::from_secs(1), async move {
                            if let Some(task) = stdout_task {
                                let _ = task.await;
                            }
                            if let Some(task) = stderr_task {
                                let _ = task.await;
                            }
                        })
                        .await;
                        match result {
                            Ok(status) if status.success() => {
                                logs.push(
                                    "script",
                                    format!("`{name}` finished in background (pid {pid})."),
                                )
                                .await;
                            }
                            Ok(status) => {
                                logs.push(
                                    "script",
                                    format!(
                                        "`{name}` exited in background with code {} (pid {pid}).",
                                        status.code().unwrap_or(-1)
                                    ),
                                )
                                .await;
                            }
                            Err(error) => {
                                logs.push(
                                    "script",
                                    format!("`{name}` background wait failed: {error}"),
                                )
                                .await;
                            }
                        }
                    });
                    return Ok(());
                }

                let deadline =
                    tokio::time::Instant::now() + Duration::from_secs(script.timeout_secs.max(1));
                let (exit_tx, mut exit_rx) = mpsc::unbounded_channel();
                tokio::spawn(async move {
                    let result = child.wait().await;
                    // Give the line readers a moment to flush trailing output
                    // before the final `wait_for` check.
                    let _ = tokio::time::timeout(Duration::from_millis(200), async move {
                        if let Some(task) = stdout_task {
                            let _ = task.await;
                        }
                        if let Some(task) = stderr_task {
                            let _ = task.await;
                        }
                    })
                    .await;
                    let _ = exit_tx.send(result);
                });

                let pattern = script.wait_for.clone();
                loop {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(script_timeout_error(&script.name, pattern.as_deref()));
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(remaining) => {
                            return Err(script_timeout_error(&script.name, pattern.as_deref()));
                        }
                        exit = exit_rx.recv() => {
                            if let Some(pattern) = &pattern {
                                // The process may print the final marker just
                                // before exiting; consume those buffered lines.
                                while let Ok(line) = rx.try_recv() {
                                    if line.line.contains(pattern) {
                                        return Ok(());
                                    }
                                }
                                return Err(msgs! {
                                    En: format!(
                                        "Python script `{}` exited before `{pattern}` appeared.",
                                        script.name
                                    ),
                                    Zh: format!(
                                        "Python 脚本 `{}` 在出现 `{pattern}` 前退出。",
                                        script.name
                                    )
                                }
                                .to_string());
                            }
                            return match exit {
                                Some(Ok(status)) if status.success() => Ok(()),
                                Some(Ok(status)) => Err(msgs! {
                                    En: format!(
                                        "Python script exited with code {}.",
                                        status.code().unwrap_or(-1)
                                    ),
                                    Zh: format!(
                                        "Python 脚本退出，代码 {}。",
                                        status.code().unwrap_or(-1)
                                    )
                                }
                                .to_string()),
                                Some(Err(error)) => Err(msgs! {
                                    En: format!("Python script failed: {error}"),
                                    Zh: format!("Python 脚本执行失败：{error}")
                                }
                                .to_string()),
                                None => Err(msgs! {
                                    En: "Python script exited unexpectedly.",
                                    Zh: "Python 脚本意外退出。"
                                }
                                .to_string()),
                            };
                        }
                        received = rx.recv() => {
                            if let Ok(line) = received {
                                if let Some(pattern) = &pattern {
                                    if line.line.contains(pattern) {
                                        return Ok(());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => Err(msgs! {
                En: format!("Unsupported script type: {}.", path.display()),
                Zh: format!("不支持的脚本类型：{}。", path.display())
            }
            .to_string()),
        }
    }

    async fn command_spec(&self, authlib: bool) -> Result<CommandSpec, String> {
        let config = self.config.read().await.clone();
        let mut spec = resolve_command(&config, &self.paths)?;

        if authlib && config.authlib {
            let jar = authlib::ensure_jar(&self.paths).await.map_err(|error| {
                msgs! {
                    En: format!("Cannot install authlib-injector: {error}"),
                    Zh: format!("无法安装 authlib-injector：{error}")
                }
                .to_string()
            })?;
            if authlib::online_mode(&self.paths) == Some(false) {
                console_info::Ui::get().warn(&msgs! {
                    En: format!(
                        "[{}] authlib-injector is enabled but server.properties has online-mode=false",
                        self.server_id
                    ),
                    Zh: format!(
                        "[{}] 已启用 authlib-injector，但 server.properties 中 online-mode=false",
                        self.server_id
                    )
                });
            }
            let agent = authlib::agent_arg(&jar, &self.authlib_base_url);
            if spec.is_java {
                spec.args.insert(0, agent);
            } else if !spec
                .script_path
                .as_deref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .is_some_and(|content| content.contains("authlib-injector"))
            {
                let existing = spec
                    .env
                    .get("JAVA_TOOL_OPTIONS")
                    .cloned()
                    .unwrap_or_default();
                let value = if existing.trim().is_empty() {
                    agent
                } else {
                    format!("{} {}", existing.trim(), agent)
                };
                spec.env.insert("JAVA_TOOL_OPTIONS".into(), value);
            }
        }

        Ok(spec)
    }
}

#[derive(Debug)]
struct CommandSpec {
    program: String,
    args: Vec<String>,
    working_dir: PathBuf,
    env: BTreeMap<String, String>,
    is_java: bool,
    script_path: Option<PathBuf>,
}

fn resolve_command(config: &ProcessConfig, paths: &SyncraftPaths) -> Result<CommandSpec, String> {
    let root = paths.root();
    let working_dir = match &config.working_dir {
        Some(path) if path.is_absolute() => path.clone(),
        Some(path) => root.join(path),
        None => root.clone(),
    };
    if !working_dir.is_dir() {
        return Err(msgs! {
            En: format!(
                "Working directory does not exist: {}.",
                working_dir.display()
            ),
            Zh: format!("工作目录不存在：{}。", working_dir.display())
        }
        .to_string());
    }

    let command = if let Some(command) = &config.command {
        command.clone()
    } else {
        ["run.sh", "start.sh"]
            .iter()
            .map(|name| root.join(name))
            .find(|path| path.is_file())
            .map(|path| path.display().to_string())
            .ok_or_else(|| {
                msgs! {
                    En: "No [process].command and no run.sh/start.sh found.",
                    Zh: "没有配置 [process].command，也没有找到 run.sh/start.sh。"
                }
                .to_string()
            })?
    };

    let command_path = {
        let path = Path::new(&command);
        if path.is_absolute() || command.contains('/') || command.ends_with(".sh") {
            Some(if path.is_absolute() {
                path.to_path_buf()
            } else {
                root.join(path)
            })
        } else {
            None
        }
    };

    let is_shell_script = command_path
        .as_ref()
        .and_then(|path| path.extension())
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("sh"));

    let (program, mut args, script_path, is_java) = if is_shell_script {
        let path = command_path.clone().unwrap();
        (
            "sh".to_string(),
            vec![path.display().to_string()],
            Some(path),
            false,
        )
    } else if let Some(path) = command_path {
        if !path.exists() {
            return Err(msgs! {
                En: format!("Command not found: {}.", path.display()),
                Zh: format!("找不到命令：{}。", path.display())
            }
            .to_string());
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let is_java = name.to_ascii_lowercase().contains("java");
        (path.display().to_string(), Vec::new(), None, is_java)
    } else {
        let name = Path::new(&command)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&command)
            .to_ascii_lowercase();
        let is_java = name.contains("java");
        (command.clone(), Vec::new(), None, is_java)
    };

    args.extend(config.args.iter().cloned());
    let env = config.env.clone();

    Ok(CommandSpec {
        program,
        args,
        working_dir,
        env,
        is_java,
        script_path,
    })
}

#[cfg(unix)]
fn signal_group(pid: u32, signal: libc::c_int) {
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}

#[cfg(not(unix))]
fn signal_group(_pid: u32, _signal: i32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_command_prefers_configured_command() {
        let root = std::env::temp_dir().join("syncraft_process_command_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        let paths = SyncraftPaths::new(root.clone());
        let config = ProcessConfig {
            command: Some("java".into()),
            args: vec!["-version".into()],
            ..Default::default()
        };
        let spec = resolve_command(&config, &paths).unwrap();
        assert_eq!(spec.program, "java");
        assert_eq!(spec.args, ["-version"]);
        assert!(spec.is_java);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn command_injects_authlib_into_java_args() {
        let root = std::env::temp_dir().join("syncraft_process_authlib_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("authlib-injector.jar"), b"PK\x03\x04fake").unwrap();
        let paths = SyncraftPaths::new(root.clone());
        let config = ProcessConfig {
            command: Some("java".into()),
            args: vec!["-jar".into(), "server.jar".into()],
            authlib: true,
            ..Default::default()
        };
        let supervisor = ProcessSupervisor::new(
            paths,
            config,
            "test".into(),
            "https://mc.example.com/yggdrasil".into(),
            root.join("daemon.sock"),
            Arc::new(Shutdown::new()),
        );
        let spec = supervisor.command_spec(true).await.unwrap();
        assert_eq!(spec.program, "java");
        let expected = format!(
            "-javaagent:{}=https://mc.example.com/yggdrasil",
            root.join("authlib-injector.jar").display()
        );
        assert_eq!(
            spec.args.first().map(String::as_str),
            Some(expected.as_str())
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn supervisor_starts_sends_and_stops_a_process() {
        let root = std::env::temp_dir().join("syncraft_process_supervisor_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("run.sh"),
            "#!/bin/sh\n\
             echo 'Done (0.1s)! For help, type help'\n\
             while IFS= read -r line; do\n\
               echo \"echo:$line\"\n\
               [ \"$line\" = \"stop\" ] && exit 0\n\
             done\n",
        )
        .unwrap();

        let paths = SyncraftPaths::new(root.clone());
        let config = ProcessConfig {
            authlib: false,
            auto_restart: false,
            stop_timeout_secs: 5,
            ..Default::default()
        };
        let shutdown = Arc::new(Shutdown::new());
        let supervisor = ProcessSupervisor::new(
            paths,
            config,
            "test".into(),
            "http://localhost/yggdrasil".into(),
            root.join("daemon.sock"),
            shutdown,
        );

        let status = supervisor.start(false).await.unwrap();
        assert_eq!(status.state, ProcessState::Running);

        let lines = supervisor
            .send_and_wait("hello".into(), Some("echo:hello".into()), 5)
            .await
            .unwrap();
        assert!(lines.iter().any(|line| line.line.contains("echo:hello")));

        let status = supervisor.stop(false).await.unwrap();
        assert_eq!(status.state, ProcessState::Stopped);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn resolve_command_detects_run_script() {
        let root = std::env::temp_dir().join("syncraft_process_script_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        let paths = SyncraftPaths::new(root.clone());
        let spec = resolve_command(&ProcessConfig::default(), &paths).unwrap();
        assert_eq!(spec.program, "sh");
        assert!(spec.script_path.is_some());
        assert!(!spec.is_java);
        let _ = std::fs::remove_dir_all(root);
    }
}
