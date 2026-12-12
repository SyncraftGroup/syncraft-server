//! `syncraft server` — register and manage Minecraft server roots.

use std::{
    io::{IsTerminal, Write as _},
    path::PathBuf,
    process::Command as StdCommand,
};

use console_info::{Ui, msgs};
use serde_json::json;
use tabled::builder::Builder;
use tabled::settings::Style;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::config::Config;
use crate::daemon::ipc::{IpcRequest, IpcResponse, is_daemon_alive, send_request};
use crate::daemon::process::{ProcessState, ProcessStatus};
use crate::daemon::registry::{Registry, RegistryError, ServerEntry};
use crate::error::Error;
use crate::log_warn;
use crate::message::{MessageKey, translate};
use crate::paths::{GlobalPaths, SyncraftPaths};

pub enum ServerAction {
    Add {
        path: PathBuf,
    },
    Remove {
        key: String,
    },
    List,
    Run {
        server: Option<String>,
        foreground: bool,
        raw: bool,
        no_authlib: bool,
    },
    Stop {
        server: Option<String>,
        force: bool,
    },
    Restart {
        server: Option<String>,
        no_authlib: bool,
    },
    Status {
        server: Option<String>,
    },
    Console {
        server: Option<String>,
    },
    Exec {
        server: Option<String>,
        wait_for: Option<String>,
        timeout: u64,
        command: String,
    },
    Logs {
        server: Option<String>,
        lines: usize,
        follow: bool,
    },
    Script {
        server: Option<String>,
        name: Option<String>,
        list: bool,
    },
    Goto {
        server: Option<String>,
        print: bool,
    },
}

pub fn run(global: &GlobalPaths, action: ServerAction) -> Result<(), Error> {
    let mut registry = match Registry::load(global) {
        Ok(registry) => registry,
        Err(e) => {
            registry_error(&e);
            return Ok(());
        }
    };

    match action {
        ServerAction::Add { path } => match registry.add(&path) {
            Ok(entry) => {
                let name = Config::load(&SyncraftPaths::new(entry.path.clone()))
                    .map(|config| config.info.name)
                    .unwrap_or_else(|| entry.id.clone());
                if !save(global, &registry) {
                    return Ok(());
                }
                notify_daemon(global);
                Ui::get().ok(&translate(&MessageKey::ServerAdded {
                    id: entry.id,
                    name,
                    path: entry.path.display().to_string(),
                }));
            }
            Err(e) => registry_error(&e),
        },
        ServerAction::Remove { key } => match registry.remove(&key) {
            Some(removed) => {
                if !save(global, &registry) {
                    return Ok(());
                }
                notify_daemon(global);
                Ui::get().ok(&translate(&MessageKey::ServerRemoved { id: removed.id }));
            }
            None => {
                Ui::get().error(&translate(&MessageKey::ServerNotFound {
                    id: key.to_string(),
                }));
            }
        },
        ServerAction::List => {
            if let Err(e) = list(global, &registry) {
                Ui::get().error(&translate(&MessageKey::Failed {
                    reason: e.to_string(),
                }));
            }
        }
        ServerAction::Run {
            server,
            foreground,
            raw,
            no_authlib,
        } => {
            if let Err(e) = run_server(
                global,
                &registry,
                server.as_deref(),
                foreground,
                raw,
                no_authlib,
            ) {
                Ui::get().error(&e.to_string());
            }
        }
        ServerAction::Stop { server, force } => {
            if let Err(e) = stop_server(global, &registry, server.as_deref(), force) {
                Ui::get().error(&e.to_string());
            }
        }
        ServerAction::Restart { server, no_authlib } => {
            if let Err(e) = restart_server(global, &registry, server.as_deref(), no_authlib) {
                Ui::get().error(&e.to_string());
            }
        }
        ServerAction::Status { server } => {
            if let Err(e) = server_status(global, &registry, server.as_deref()) {
                Ui::get().error(&e.to_string());
            }
        }
        ServerAction::Console { server } => {
            if let Err(e) = attach_server(global, &registry, server.as_deref(), false, false, true)
            {
                Ui::get().error(&e.to_string());
            }
        }
        ServerAction::Exec {
            server,
            wait_for,
            timeout,
            command,
        } => {
            if let Err(e) = exec_server(
                global,
                &registry,
                server.as_deref(),
                command,
                wait_for,
                timeout,
            ) {
                Ui::get().error(&e.to_string());
            }
        }
        ServerAction::Logs {
            server,
            lines,
            follow,
        } => {
            if let Err(e) = server_logs(global, &registry, server.as_deref(), lines, follow) {
                Ui::get().error(&e.to_string());
            }
        }
        ServerAction::Script { server, name, list } => {
            if let Err(e) =
                server_script(global, &registry, server.as_deref(), name.as_deref(), list)
            {
                Ui::get().error(&e.to_string());
            }
        }
        ServerAction::Goto { server, print } => {
            if let Err(e) = server_goto(&registry, server.as_deref(), print) {
                Ui::get().error(&e.to_string());
            }
        }
    }

    Ok(())
}

fn unexpected_response(response: &IpcResponse) -> Error {
    Error::Daemon(
        msgs! {
            En: format!("Unexpected daemon response: {response:?}"),
            Zh: format!("守护进程返回了意外的响应：{response:?}")
        }
        .to_string(),
    )
}

fn runtime() -> Result<tokio::runtime::Runtime, Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            Error::Daemon(
                msgs! {
                    En: format!("Failed to create runtime: {e}"),
                    Zh: format!("创建运行时失败：{e}")
                }
                .to_string(),
            )
        })
}

fn resolve_entry(
    _global: &GlobalPaths,
    registry: &Registry,
    key: Option<&str>,
) -> Result<ServerEntry, Error> {
    if let Some(key) = key {
        return registry.find(key).cloned().ok_or_else(|| {
            Error::Daemon(
                translate(&MessageKey::ServerNotFound {
                    id: key.to_string(),
                })
                .to_string(),
            )
        });
    }

    let cwd = std::env::current_dir()?.canonicalize()?;
    if let Some(entry) = registry.find_path(&cwd) {
        return Ok(entry.clone());
    }

    match registry.servers.as_slice() {
        [entry] => Ok(entry.clone()),
        [] => Err(Error::Daemon(
            translate(&MessageKey::ServerNotRegistered).to_string(),
        )),
        _ => Err(Error::Daemon(format!(
            "{}",
            msgs! {
                En: format!(
                    "Multiple servers are registered; specify one: {}.",
                    registry
                        .servers
                        .iter()
                        .map(|entry| entry.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                Zh: format!(
                    "已注册多个服务器；请指定其中一个：{}。",
                    registry
                        .servers
                        .iter()
                        .map(|entry| entry.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        ))),
    }
}

fn resolve_path(registry: &Registry, key: Option<&str>) -> Result<PathBuf, Error> {
    if let Some(key) = key {
        return registry
            .find(key)
            .map(|entry| entry.path.clone())
            .ok_or_else(|| {
                Error::Daemon(
                    translate(&MessageKey::ServerNotFound {
                        id: key.to_string(),
                    })
                    .to_string(),
                )
            });
    }

    let cwd = std::env::current_dir()?.canonicalize()?;
    if registry.find_path(&cwd).is_some() || SyncraftPaths::new(cwd.clone()).config_path().is_file()
    {
        return Ok(cwd);
    }

    match registry.servers.as_slice() {
        [entry] => Ok(entry.path.clone()),
        [] => Err(Error::Daemon(
            translate(&MessageKey::ServerNotRegistered).to_string(),
        )),
        _ => Err(Error::Daemon(format!(
            "{}",
            msgs! {
                En: format!(
                    "Multiple servers are registered; specify one: {}.",
                    registry
                        .servers
                        .iter()
                        .map(|entry| entry.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                Zh: format!(
                    "已注册多个服务器；请指定其中一个：{}。",
                    registry
                        .servers
                        .iter()
                        .map(|entry| entry.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        ))),
    }
}

fn daemon_alive(global: &GlobalPaths) -> bool {
    is_daemon_alive(&global.socket_path(), &global.pid_file())
}

fn require_daemon(global: &GlobalPaths) -> Result<(), Error> {
    if daemon_alive(global) {
        Ok(())
    } else {
        Err(Error::Daemon(
            translate(&MessageKey::DaemonNotRunning).to_string(),
        ))
    }
}

fn process_label(status: &ProcessStatus) -> String {
    let label = status.state.label().to_string();
    match status.state {
        ProcessState::Running => format!(
            "{label}{}",
            status
                .pid
                .map(|pid| format!(" ({pid})"))
                .unwrap_or_default()
        ),
        _ => label,
    }
}

fn print_process(status: &ProcessStatus) {
    let state = process_label(status);
    if status.state == ProcessState::Running {
        Ui::get().ok(&msgs! {
            En: format!("Server is {state}."),
            Zh: format!("服务器状态：{state}。")
        }
        .to_string());
    } else {
        Ui::get().info(
            &msgs! {
                En: format!("Server is {state}."),
                Zh: format!("服务器状态：{state}。")
            }
            .to_string(),
        );
    }
}

fn run_server(
    global: &GlobalPaths,
    registry: &Registry,
    key: Option<&str>,
    foreground: bool,
    raw: bool,
    no_authlib: bool,
) -> Result<(), Error> {
    if raw {
        return run_raw(registry, key);
    }

    let entry = resolve_entry(global, registry, key)?;
    require_daemon(global)?;

    if foreground {
        return attach_server(global, registry, Some(&entry.id), true, no_authlib, true);
    }

    let rt = runtime()?;
    rt.block_on(async {
        match send_request(
            &global.socket_path(),
            &IpcRequest::ServerStart {
                id: entry.id.clone(),
                no_authlib,
            },
        )
        .await?
        {
            IpcResponse::Process { status } => print_process(&status),
            IpcResponse::Error { message } => return Err(Error::Daemon(message)),
            other => return Err(unexpected_response(&other)),
        }
        Ok(())
    })
}

fn stop_server(
    global: &GlobalPaths,
    registry: &Registry,
    key: Option<&str>,
    force: bool,
) -> Result<(), Error> {
    let entry = resolve_entry(global, registry, key)?;
    require_daemon(global)?;
    let rt = runtime()?;
    rt.block_on(async {
        match send_request(
            &global.socket_path(),
            &IpcRequest::ServerStop {
                id: entry.id.clone(),
                force,
            },
        )
        .await?
        {
            IpcResponse::Process { status } => print_process(&status),
            IpcResponse::Error { message } => return Err(Error::Daemon(message)),
            other => return Err(unexpected_response(&other)),
        }
        Ok(())
    })
}

fn restart_server(
    global: &GlobalPaths,
    registry: &Registry,
    key: Option<&str>,
    no_authlib: bool,
) -> Result<(), Error> {
    let entry = resolve_entry(global, registry, key)?;
    require_daemon(global)?;
    let rt = runtime()?;
    rt.block_on(async {
        match send_request(
            &global.socket_path(),
            &IpcRequest::ServerRestart {
                id: entry.id.clone(),
                no_authlib,
            },
        )
        .await?
        {
            IpcResponse::Process { status } => print_process(&status),
            IpcResponse::Error { message } => return Err(Error::Daemon(message)),
            other => return Err(unexpected_response(&other)),
        }
        Ok(())
    })
}

fn server_status(
    global: &GlobalPaths,
    registry: &Registry,
    key: Option<&str>,
) -> Result<(), Error> {
    let entry = key
        .map(|key| resolve_entry(global, registry, Some(key)))
        .transpose()?;
    require_daemon(global)?;
    let rt = runtime()?;
    rt.block_on(async {
        match send_request(&global.socket_path(), &IpcRequest::Status).await? {
            IpcResponse::Status { servers, .. } => {
                if let Some(entry) = entry {
                    let Some(status) = servers.iter().find(|status| status.id == entry.id) else {
                        return Err(Error::Daemon(
                            msgs! {
                                En: format!(
                                    "Server id `{}` is not registered with the daemon.",
                                    entry.id
                                ),
                                Zh: format!("服务器 id `{}` 未注册到守护进程。", entry.id)
                            }
                            .to_string(),
                        ));
                    };
                    Ui::get().echo(&format!(
                        "{}\t{}\t{}\t{}",
                        status.id,
                        status.name,
                        status.address,
                        status
                            .process
                            .as_ref()
                            .map(process_label)
                            .unwrap_or_else(|| process_label(&ProcessStatus::default()))
                    ));
                } else {
                    for status in servers {
                        Ui::get().echo(&format!(
                            "{}\t{}\t{}\t{}",
                            status.id,
                            status.name,
                            status.address,
                            status
                                .process
                                .as_ref()
                                .map(process_label)
                                .unwrap_or_else(|| process_label(&ProcessStatus::default()))
                        ));
                    }
                }
                Ok(())
            }
            IpcResponse::Error { message } => Err(Error::Daemon(message)),
            other => Err(unexpected_response(&other)),
        }
    })
}

struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    fn enable() -> Option<Self> {
        crossterm::terminal::enable_raw_mode()
            .ok()
            .map(|_| Self { active: true })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
}

/// A local prompt that stays on the last terminal line.
///
/// Server output first clears the prompt line, prints the log line, then
/// redraws `> ` plus whatever the user has typed so far. Input is read in raw
/// mode so a log line arriving mid-command does not erase the command.
struct ConsolePrompt {
    enabled: bool,
    input: Vec<u8>,
    escape: bool,
}

impl ConsolePrompt {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            input: Vec::new(),
            escape: false,
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.input).into_owned()
    }

    fn clear(&self) {
        if self.enabled {
            print!("\r\x1b[2K");
            let _ = std::io::stdout().flush();
        }
    }

    fn show(&self) {
        if self.enabled {
            print!("\r\x1b[2K> {}", self.text());
            let _ = std::io::stdout().flush();
        }
    }

    fn log(&mut self, source: &str, line: &str) {
        if self.enabled {
            self.clear();
            println!("{line}");
            self.show();
        } else if source == "stderr" {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }

    fn backspace(&mut self) {
        self.input.pop();
        while self
            .input
            .last()
            .is_some_and(|byte| byte & 0b1100_0000 == 0b1000_0000)
        {
            self.input.pop();
        }
        self.show();
    }

    fn push(&mut self, bytes: &[u8]) -> Vec<PromptEvent> {
        let mut events = Vec::new();
        for byte in bytes {
            if self.escape {
                if (0x40..=0x7e).contains(byte) {
                    self.escape = false;
                }
                continue;
            }
            match *byte {
                0x03 | 0x04 => {
                    events.push(PromptEvent::Detach);
                    break;
                }
                0x1b => self.escape = true,
                0x7f | 0x08 => self.backspace(),
                b'\r' | b'\n' => {
                    events.push(PromptEvent::Submit(self.take_line()));
                    print!("\r\n");
                    let _ = std::io::stdout().flush();
                    self.show();
                }
                byte if byte >= 0x20 => {
                    self.input.push(byte);
                    self.show();
                }
                _ => {}
            }
        }
        events
    }

    fn take_line(&mut self) -> String {
        let line = self.text();
        self.input.clear();
        line
    }
}

enum PromptEvent {
    Submit(String),
    Detach,
}

impl Drop for ConsolePrompt {
    fn drop(&mut self) {
        if self.enabled {
            self.clear();
            print!("\r\n");
            let _ = std::io::stdout().flush();
        }
    }
}

async fn send_console_input(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    line: &str,
) -> Result<(), Error> {
    let payload = json!({ "line": line });
    let mut encoded = serde_json::to_vec(&payload)?;
    encoded.push(b'\n');
    writer.write_all(&encoded).await.map_err(|e| {
        Error::Daemon(
            msgs! {
                En: format!("Console write failed: {e}"),
                Zh: format!("写入控制台失败：{e}")
            }
            .to_string(),
        )
    })
}

fn attach_server(
    global: &GlobalPaths,
    registry: &Registry,
    key: Option<&str>,
    start: bool,
    no_authlib: bool,
    read_stdin: bool,
) -> Result<(), Error> {
    let entry = resolve_entry(global, registry, key)?;
    require_daemon(global)?;
    let rt = runtime()?;
    rt.block_on(async move {
        let stream = UnixStream::connect(global.socket_path())
            .await
            .map_err(|e| {
                Error::Daemon(
                    msgs! {
                        En: format!("Cannot connect to daemon: {e}"),
                        Zh: format!("无法连接守护进程：{e}")
                    }
                    .to_string(),
                )
            })?;
        let (reader, mut writer) = stream.into_split();
        let request = serde_json::to_vec(&IpcRequest::Attach {
            id: entry.id,
            start,
            no_authlib,
        })?;
        writer.write_all(&request).await.map_err(|e| {
            Error::Daemon(
                msgs! {
                    En: format!("Cannot send attach request: {e}"),
                    Zh: format!("发送附着请求失败：{e}")
                }
                .to_string(),
            )
        })?;
        writer.write_all(b"\n").await.map_err(|e| {
            Error::Daemon(
                msgs! {
                    En: format!("Cannot send attach request: {e}"),
                    Zh: format!("发送附着请求失败：{e}")
                }
                .to_string(),
            )
        })?;

        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await.map_err(|e| {
            Error::Daemon(
                msgs! {
                    En: format!("Cannot read attach response: {e}"),
                    Zh: format!("读取附着响应失败：{e}")
                }
                .to_string(),
            )
        })?;
        match serde_json::from_str::<IpcResponse>(&line)? {
            IpcResponse::Attach { status, .. } => print_process(&status),
            IpcResponse::Error { message } => return Err(Error::Daemon(message)),
            other => return Err(unexpected_response(&other)),
        }

        let raw_mode =
            if read_stdin && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                RawModeGuard::enable()
            } else {
                None
            };
        let interactive = raw_mode.is_some();
        let mut prompt = ConsolePrompt::new(interactive);
        if interactive {
            prompt.show();
        }

        let mut stdin = tokio::io::stdin();
        let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
        let mut stdin_open = read_stdin;
        let mut raw = [0u8; 256];
        loop {
            let mut buf = String::new();
            tokio::select! {
                read = reader.read_line(&mut buf) => {
                    match read {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            match serde_json::from_str::<IpcResponse>(&buf) {
                                Ok(IpcResponse::ConsoleLine { source, line }) => {
                                    prompt.log(&source, &line);
                                }
                                Ok(IpcResponse::Process { status }) => {
                                    prompt.log(
                                        "syncraft",
                                        &msgs! {
                                            En: format!("Server is {}.", process_label(&status)),
                                            Zh: format!("服务器状态：{}。", process_label(&status))
                                        }
                                        .to_string(),
                                    );
                                }
                                Ok(IpcResponse::Error { message }) => {
                                    prompt.log("syncraft", &message);
                                    break;
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    prompt.log(
                                        "syncraft",
                                        &msgs! {
                                            En: format!("Invalid console message: {error}"),
                                            Zh: format!("无效的控制台消息：{error}")
                                        }
                                        .to_string(),
                                    );
                                    break;
                                }
                            }
                        }
                    }
                }
                read = stdin.read(&mut raw), if stdin_open && interactive => {
                    match read {
                        Ok(0) | Err(_) => stdin_open = false,
                        Ok(read) => {
                            let events = prompt.push(&raw[..read]);
                            let mut detach = false;
                            for event in events {
                                match event {
                                    PromptEvent::Detach => {
                                        detach = true;
                                        break;
                                    }
                                    PromptEvent::Submit(line) => {
                                        if !line.trim().is_empty() {
                                            send_console_input(&mut writer, &line).await?;
                                        }
                                    }
                                }
                            }
                            if detach {
                                break;
                            }
                        }
                    }
                }
                input = stdin_lines.next_line(), if stdin_open && !interactive => {
                    match input {
                        Ok(Some(input)) => {
                            send_console_input(&mut writer, &input).await?;
                        }
                        Ok(None) | Err(_) => stdin_open = false,
                    }
                }
            }
        }
        Ok(())
    })
}

fn exec_server(
    global: &GlobalPaths,
    registry: &Registry,
    key: Option<&str>,
    command: String,
    wait_for: Option<String>,
    timeout: u64,
) -> Result<(), Error> {
    let entry = resolve_entry(global, registry, key)?;
    require_daemon(global)?;
    let rt = runtime()?;
    rt.block_on(async {
        match send_request(
            &global.socket_path(),
            &IpcRequest::ServerSend {
                id: entry.id,
                line: command,
                wait_for,
                timeout_secs: timeout,
            },
        )
        .await?
        {
            IpcResponse::Logs { lines } => {
                for line in lines {
                    println!("{}", line.line);
                }
                Ok(())
            }
            IpcResponse::Error { message } => Err(Error::Daemon(message)),
            other => Err(unexpected_response(&other)),
        }
    })
}

fn server_logs(
    global: &GlobalPaths,
    registry: &Registry,
    key: Option<&str>,
    lines: usize,
    follow: bool,
) -> Result<(), Error> {
    if follow {
        return attach_server(global, registry, key, false, false, false);
    }
    let entry = resolve_entry(global, registry, key)?;
    require_daemon(global)?;
    let rt = runtime()?;
    rt.block_on(async {
        match send_request(
            &global.socket_path(),
            &IpcRequest::ServerLogs {
                id: entry.id,
                lines,
            },
        )
        .await?
        {
            IpcResponse::Logs { lines } => {
                for line in lines {
                    println!("{}", line.line);
                }
                Ok(())
            }
            IpcResponse::Error { message } => Err(Error::Daemon(message)),
            other => Err(unexpected_response(&other)),
        }
    })
}

fn server_script(
    global: &GlobalPaths,
    registry: &Registry,
    key: Option<&str>,
    name: Option<&str>,
    list: bool,
) -> Result<(), Error> {
    let path = resolve_path(registry, key)?;
    let paths = SyncraftPaths::new(path.clone());
    let config = Config::load(&paths);

    if list {
        let mut names = Vec::new();
        if let Some(config) = &config
            && let Some(process) = &config.process
        {
            names.extend(process.scripts.iter().map(|script| script.name.clone()));
        }
        if let Ok(entries) = std::fs::read_dir(paths.scripts_dir()) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with(".mcfunction") || name.ends_with(".py") {
                    names.push(name);
                }
            }
        }
        names.sort();
        names.dedup();
        if names.is_empty() {
            Ui::get().info(
                &msgs! {
                    En: "No scripts found.",
                    Zh: "没有找到脚本。"
                }
                .to_string(),
            );
        } else {
            for name in names {
                println!("{name}");
            }
        }
        return Ok(());
    }

    let Some(name) = name else {
        return Err(Error::Daemon(
            msgs! {
                En: "Script name is required.",
                Zh: "需要提供脚本名称。"
            }
            .to_string(),
        ));
    };

    let file = {
        let direct = paths.scripts_dir().join(name);
        if direct.is_file() {
            Some(direct)
        } else {
            [".mcfunction", ".py"]
                .iter()
                .map(|ext| paths.scripts_dir().join(format!("{name}{ext}")))
                .find(|path| path.is_file())
        }
    };

    let configured = config
        .as_ref()
        .and_then(|config| config.process.as_ref())
        .is_some_and(|process| {
            process
                .scripts
                .iter()
                .any(|script| script.name.as_str() == name)
        });

    // Configured scripts always run through the daemon so `wait_for`,
    // `timeout_secs` and `wait` are honored. Only ad-hoc `.py` files run
    // directly from the CLI.
    if !configured
        && file
            .as_ref()
            .and_then(|path| path.extension())
            .and_then(|ext| ext.to_str())
            == Some("py")
    {
        require_daemon(global)?;
        let server_id = registry
            .find_path(&path)
            .map(|entry| entry.id.clone())
            .unwrap_or_else(|| {
                config
                    .as_ref()
                    .map(|config| config.info.id.clone())
                    .unwrap_or_else(|| "server".into())
            });
        let mut command =
            StdCommand::new(std::env::var("SYNCRAFT_PYTHON").unwrap_or_else(|_| "python3".into()));
        command
            .arg(file.unwrap())
            .current_dir(paths.root())
            .env("SYNCRAFT_SOCKET", global.socket_path())
            .env("SYNCRAFT_SERVER_ID", server_id)
            .env("SYNCRAFT_SERVER_PATH", paths.root());
        if let Ok(python_path) = std::env::var("SYNCRAFT_PYTHONPATH") {
            command.env("PYTHONPATH", python_path);
        }
        let status = command.status().map_err(|e| {
            Error::Daemon(
                msgs! {
                    En: format!("Cannot run Python: {e}"),
                    Zh: format!("无法运行 Python：{e}")
                }
                .to_string(),
            )
        })?;
        if !status.success() {
            return Err(Error::Daemon(format!(
                "{}",
                msgs! {
                    En: format!("Python script exited with code {}.", status.code().unwrap_or(-1)),
                    Zh: format!("Python 脚本退出，代码 {}。", status.code().unwrap_or(-1))
                }
            )));
        }
        return Ok(());
    }

    require_daemon(global)?;
    let entry = resolve_entry(global, registry, key)?;
    let rt = runtime()?;
    rt.block_on(async {
        match send_request(
            &global.socket_path(),
            &IpcRequest::ServerScript {
                id: entry.id,
                name: name.to_string(),
            },
        )
        .await?
        {
            IpcResponse::Ok => Ok(()),
            IpcResponse::Error { message } => Err(Error::Daemon(message)),
            other => Err(unexpected_response(&other)),
        }
    })
}

fn server_goto(registry: &Registry, key: Option<&str>, print: bool) -> Result<(), Error> {
    let path = resolve_path(registry, key)?;
    if print || !std::io::stdout().is_terminal() {
        println!("{}", path.display());
        return Ok(());
    }

    std::env::set_current_dir(&path)?;
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".into());
    let status = StdCommand::new(shell).status().map_err(|e| {
        Error::Daemon(
            msgs! {
                En: format!("Cannot start shell: {e}"),
                Zh: format!("无法启动 shell：{e}")
            }
            .to_string(),
        )
    })?;
    if !status.success() {
        return Err(Error::Daemon(format!(
            "{}",
            msgs! {
                En: format!("Shell exited with code {}.", status.code().unwrap_or(-1)),
                Zh: format!("Shell 退出，代码 {}。", status.code().unwrap_or(-1))
            }
        )));
    }
    Ok(())
}

fn run_raw(registry: &Registry, key: Option<&str>) -> Result<(), Error> {
    let root = resolve_path(registry, key)?;
    let paths = SyncraftPaths::new(root.clone());
    let config = Config::load(&paths).ok_or_else(|| {
        Error::Daemon(
            msgs! {
                En: format!("Cannot load {}.", paths.config_path().display()),
                Zh: format!("无法加载 {}。", paths.config_path().display())
            }
            .to_string(),
        )
    })?;
    let process = config.process.clone().unwrap_or_default();

    let command = match process.command {
        Some(command) => command,
        None => ["run.sh", "start.sh"]
            .iter()
            .map(|name| root.join(name))
            .find(|path| path.is_file())
            .map(|path| path.display().to_string())
            .ok_or_else(|| {
                Error::Daemon(
                    msgs! {
                        En: "No [process].command and no run.sh/start.sh found.",
                        Zh: "没有配置 [process].command，也没有找到 run.sh/start.sh。"
                    }
                    .to_string(),
                )
            })?,
    };
    let working_dir = process
        .working_dir
        .as_ref()
        .map(|path| {
            if path.is_absolute() {
                path.clone()
            } else {
                root.join(path)
            }
        })
        .unwrap_or_else(|| root.clone());

    let mut command_builder = if command.ends_with(".sh") {
        let mut builder = StdCommand::new("sh");
        builder.arg(root.join(&command));
        builder
    } else {
        StdCommand::new(command)
    };
    command_builder
        .args(process.args)
        .current_dir(working_dir)
        .envs(process.env);
    let status = command_builder.status().map_err(|e| {
        Error::Daemon(
            msgs! {
                En: format!("Cannot start server: {e}"),
                Zh: format!("无法启动服务器：{e}")
            }
            .to_string(),
        )
    })?;
    if !status.success() {
        return Err(Error::Daemon(format!(
            "{}",
            msgs! {
                En: format!("Server exited with code {}.", status.code().unwrap_or(-1)),
                Zh: format!("服务器退出，代码 {}。", status.code().unwrap_or(-1))
            }
        )));
    }
    Ok(())
}

fn save(global: &GlobalPaths, registry: &Registry) -> bool {
    match registry.save(global) {
        Ok(()) => true,
        Err(e) => {
            registry_error(&e);
            false
        }
    }
}

fn registry_error(error: &RegistryError) {
    let message = match error {
        RegistryError::NotInitialized(path) => translate(&MessageKey::ServerNotInitialized {
            path: path.display().to_string(),
        }),
        RegistryError::EmptyId => translate(&MessageKey::ServerIdEmpty),
        RegistryError::DuplicatePath { path, id } => {
            translate(&MessageKey::ServerAlreadyRegistered {
                path: path.display().to_string(),
                id: id.clone(),
            })
        }
        RegistryError::DuplicateId { id, path } => translate(&MessageKey::ServerIdTaken {
            id: id.clone(),
            path: path.display().to_string(),
        }),
        RegistryError::InvalidPath { path, reason } => translate(&MessageKey::ServerInvalidPath {
            path: path.display().to_string(),
            reason: reason.clone(),
        }),
        RegistryError::Io(_) | RegistryError::TomlDe(_) | RegistryError::TomlSer(_) => {
            translate(&MessageKey::ServerRegistryError {
                reason: error.to_string(),
            })
        }
    };
    Ui::get().error(&message);
}

/// Ask a running daemon to reload its registry. Silently skipped when the
/// daemon is not running — the change applies on next start anyway.
fn notify_daemon(global: &GlobalPaths) {
    if !is_daemon_alive(&global.socket_path(), &global.pid_file()) {
        return;
    }

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            log_warn!(
                "{}",
                msgs! {
                    En: format!("Failed to create runtime for daemon reload: {e}"),
                    Zh: format!("创建守护进程重载运行时失败：{e}")
                }
            );
            return;
        }
    };

    match rt.block_on(send_request(&global.socket_path(), &IpcRequest::Reload)) {
        Ok(IpcResponse::Ok) => {}
        Ok(IpcResponse::Error { message }) => {
            log_warn!(
                "{}",
                msgs! {
                    En: format!("Daemon rejected registry reload: {message}"),
                    Zh: format!("守护进程拒绝了注册表重载：{message}")
                }
            );
        }
        Err(e) => log_warn!(
            "{}",
            msgs! {
                En: format!("Failed to reload daemon: {e}"),
                Zh: format!("重载守护进程失败：{e}")
            }
        ),
        _ => {}
    }
}

fn list(global: &GlobalPaths, registry: &Registry) -> Result<(), Error> {
    if registry.servers.is_empty() {
        Ui::get().echo(&translate(&MessageKey::ServerListEmpty));
        return Ok(());
    }

    let statuses = if is_daemon_alive(&global.socket_path(), &global.pid_file()) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| {
                Error::Daemon(
                    msgs! {
                        En: format!("Failed to create runtime: {e}"),
                        Zh: format!("创建运行时失败：{e}")
                    }
                    .to_string(),
                )
            })?;
        match rt.block_on(send_request(&global.socket_path(), &IpcRequest::Status)) {
            Ok(IpcResponse::Status { servers, .. }) => servers,
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };

    let mut builder = Builder::new();
    builder.push_record([
        translate(&MessageKey::ServerColumnId),
        translate(&MessageKey::ServerColumnName),
        translate(&MessageKey::ServerColumnPath),
        translate(&MessageKey::ServerColumnAddress),
        translate(&MessageKey::ServerColumnProcess),
    ]);

    for entry in &registry.servers {
        let status = statuses.iter().find(|status| status.id == entry.id);
        let address = status
            .map(|status| status.address.clone())
            .unwrap_or_else(|| "-".into());
        let process = status
            .and_then(|status| status.process.as_ref())
            .map(|process| process_label(process))
            .unwrap_or_else(|| process_label(&ProcessStatus::default()));
        let path = entry.path.display().to_string();
        let name = status
            .map(|status| status.name.clone())
            .or_else(|| {
                Config::load(&SyncraftPaths::new(entry.path.clone())).map(|config| config.info.name)
            })
            .unwrap_or_else(|| "-".into());
        builder.push_record([entry.id.clone(), name, path, address, process]);
    }

    let mut table = builder.build();
    table.with(Style::modern());
    Ui::get().echo(&table.to_string());
    Ok(())
}
