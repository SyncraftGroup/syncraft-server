use std::path::PathBuf;

use path_clean::PathClean;
use serde::{Deserialize, Deserializer, Serialize};

use syncraft_protocol::{Loader, SyncMode, VersionInfo};

use crate::log_debug;
use crate::log_warn;
use crate::{paths::SyncraftPaths, yggdrasil::YggdrasilConfig};

fn deserialize_clean_path<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
where
    D: Deserializer<'de>,
{
    let path = PathBuf::deserialize(deserializer)?;
    Ok(path.clean())
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SyncObject {
    #[serde(deserialize_with = "deserialize_clean_path")]
    pub source: PathBuf,
    #[serde(deserialize_with = "deserialize_clean_path")]
    pub target: PathBuf,
    #[serde(default)]
    pub mode: SyncMode,
    /// Directory filters. Only used when `source` is a directory.
    #[serde(default)]
    pub dir_filters: FiltersConfig,
    /// Explicitly treat `target` as a directory when `source` is a single file.
    ///
    /// By default this is guessed from the server-side path, which is ambiguous
    /// for names without an extension; set it when the guess is wrong.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_is_dir: Option<bool>,
}

/// Directory filters applied while walking one `sync[].source` directory.
///
/// Precedence, from strongest to weakest:
/// 1. `preserve` — always publish the file.
/// 2. `ignore` — never publish the file.
/// 3. `mod_filter` — hide mods that cannot run on the client.
///
/// Entries in `ignore` and `preserve` are paths **relative to the sync
/// source directory**, and are also matched against the file's full name.
/// A plain entry is an exact match; an entry prefixed with `regex:` (or `re:`)
/// is a regular expression searched in both strings. An entry such as
/// `foo.jar` matches every `foo.jar` at any depth, while `a/foo.jar` selects
/// one of several duplicates.
///
/// A plain entry also matches a directory and everything beneath it, so
/// `ignore = ["server-only"]` ignores that directory while
/// `preserve = ["server-only/keep.jar"]` keeps one file from it. The trailing
/// slash is optional. For example:
///
/// ```toml
/// [[sync]]
/// source = "mods/"
/// target = "mods/"
///
/// [sync.dir_filters]
/// mod_filter = true
/// ignore = ["server-only", "regex:^.*-server\\.jar$"]
/// preserve = ["server-only/keep.jar", "regex:.*-client\\.jar$"]
/// ```
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
pub struct FiltersConfig {
    /// Analyze mod JARs locally and hide the ones that cannot be loaded on a
    /// client (for example, server-only mods).
    #[serde(default)]
    pub mod_filter: bool,
    /// Client paths or full file names to exclude from sync.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    /// Client paths or full file names to always sync, overriding `ignore`
    /// and `mod_filter`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserve: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct TlsConfig {
    /// PEM certificate chain.
    pub cert: PathBuf,
    /// PEM private key.
    pub key: PathBuf,
}

/// Optional client theme package.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct ThemeConfig {
    /// A theme directory (containing `theme.json`) or a `.zip` of one.
    /// Relative paths are resolved against the Minecraft server directory.
    #[serde(deserialize_with = "deserialize_clean_path")]
    pub path: PathBuf,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct NetworkConfig {
    pub host: String,
    pub port: u16,
    /// Public URL of the information port, without a path, e.g.
    /// `https://mc.example.com:25566`. Used to derive the Yggdrasil base URL
    /// as `public_url + "/yggdrasil"`; can be overridden by
    /// `[yggdrasil].base_url`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub public_url: String,
    /// Optional HTTPS listener. Plain HTTP remains the default: most private
    /// servers are on a LAN or behind a TLS-terminating proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsConfig>,
    /// Sign the manifest with the server key. Recommended when serving HTTP.
    #[serde(default)]
    pub sign_manifest: bool,
    /// Optional same-port Minecraft proxy. When absent, the listener only
    /// serves HTTP/HTTPS and the Minecraft server keeps its own public port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minecraft: Option<MinecraftProxyConfig>,
    /// Peers allowed to prepend a PROXY protocol header (v1/v2). Keep this to
    /// the local frpc/tunnel address; anyone else could forge a player IP.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_proxies: Vec<String>,
}

/// Forward Minecraft TCP connections arriving on the syncraft port to a local
/// Minecraft server. HTTP on the same port is still handled by axum.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct MinecraftProxyConfig {
    /// Backend host. Bind the Minecraft server to loopback so it is only
    /// reachable through the gateway.
    #[serde(default = "default_minecraft_host")]
    pub host: String,
    #[serde(default = "default_minecraft_port")]
    pub port: u16,
    /// Re-emit a PROXY protocol header to the Minecraft backend. The backend
    /// must support it (Paper/Purpur/Velocity, or a patched server).
    #[serde(default)]
    pub proxy_protocol: bool,
    /// Record the client-declared login name and source address in
    /// `syncraft/data/player_sessions.jsonl`.
    #[serde(default = "default_record_players")]
    pub record_players: bool,
}

fn default_minecraft_host() -> String {
    "127.0.0.1".into()
}

fn default_minecraft_port() -> u16 {
    25565
}

fn default_record_players() -> bool {
    true
}

impl Default for MinecraftProxyConfig {
    fn default() -> Self {
        Self {
            host: default_minecraft_host(),
            port: default_minecraft_port(),
            proxy_protocol: false,
            record_players: default_record_players(),
        }
    }
}

/// Tunables for how the server stores and serves versions.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct ServerSettings {
    /// How many manifest snapshots to keep on disk. `0` keeps all of them.
    #[serde(default = "default_snapshot_retention")]
    pub snapshot_retention: usize,
    /// Suggested parallel downloads for clients (1..=16).
    #[serde(default = "default_download_concurrency")]
    pub download_concurrency: u8,
}

fn default_snapshot_retention() -> usize {
    32
}

fn default_download_concurrency() -> u8 {
    4
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            snapshot_retention: default_snapshot_retention(),
            download_concurrency: default_download_concurrency(),
        }
    }
}

/// Optional local Minecraft process managed by the daemon.
///
/// This table is deliberately separate from `[server]` (manifest settings) and
/// from `[network]`: it controls only the Java process, not the HTTP service.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct ProcessConfig {
    /// Java executable or launch script. When omitted, `run.sh` / `start.sh`
    /// in the server root is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Relative to the Minecraft server root. Defaults to the root itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<PathBuf>,
    /// Start this server when the daemon starts.
    #[serde(default)]
    pub autostart: bool,
    /// Restart after an unexpected exit.
    #[serde(default)]
    pub auto_restart: bool,
    #[serde(default = "default_restart_delay")]
    pub restart_delay_secs: u64,
    #[serde(default = "default_stop_timeout")]
    pub stop_timeout_secs: u64,
    /// Inject authlib-injector automatically. `server run --no-authlib` can
    /// override this for one launch.
    #[serde(default = "default_authlib")]
    pub authlib: bool,
    /// Line that means the server is ready for on_start scripts.
    #[serde(default = "default_ready_pattern")]
    pub ready_pattern: String,
    /// Optional environment overrides for the child process.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    /// Inline command scripts. File scripts live in `syncraft/scripts/`.
    /// Accept both `[[process.scripts]]` and the shorter
    /// `[[process.script]]` spelling.
    #[serde(default, alias = "script", skip_serializing_if = "Vec::is_empty")]
    pub scripts: Vec<ProcessScript>,
}

fn default_restart_delay() -> u64 {
    5
}

fn default_stop_timeout() -> u64 {
    30
}

fn default_authlib() -> bool {
    true
}

fn default_ready_pattern() -> String {
    "Done (".into()
}

impl Default for ProcessConfig {
    fn default() -> Self {
        Self {
            command: None,
            args: Vec::new(),
            working_dir: None,
            autostart: false,
            auto_restart: false,
            restart_delay_secs: default_restart_delay(),
            stop_timeout_secs: default_stop_timeout(),
            authlib: default_authlib(),
            ready_pattern: default_ready_pattern(),
            env: Default::default(),
            scripts: Vec::new(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScriptTrigger {
    Manual,
    OnStart,
    OnStop,
    OnCrash,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct ProcessScript {
    pub name: String,
    #[serde(default = "default_script_trigger")]
    pub trigger: ScriptTrigger,
    /// Optional `.mcfunction` or `.py` file under `syncraft/scripts/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for: Option<String>,
    #[serde(default = "default_script_timeout")]
    pub timeout_secs: u64,
    /// Wait for the script to finish. Set to `false` to return immediately and
    /// let a long-running file script continue in the background.
    #[serde(default = "default_script_wait")]
    pub wait: bool,
}

fn default_script_trigger() -> ScriptTrigger {
    ScriptTrigger::Manual
}

fn default_script_timeout() -> u64 {
    30
}

fn default_script_wait() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Config {
    pub info: VersionInfo,
    pub network: NetworkConfig,
    #[serde(default)]
    pub server: ServerSettings,
    #[serde(default)]
    pub sync: Vec<SyncObject>,
    /// Client paths that must not exist. Unlike `sync[].mode = "forbidden"`,
    /// these do not require a matching file on the server.
    #[serde(default)]
    pub forbid: Vec<PathBuf>,
    /// Optional client theme package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<ThemeConfig>,
    /// Optional local Minecraft process managed by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<ProcessConfig>,
    pub yggdrasil: YggdrasilConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            info: VersionInfo {
                name: "<name>".into(),
                id: "syncraft".into(),
                vanilla_version: "0.00.0".into(),
                loader: Loader::Vanilla,
            },
            network: NetworkConfig {
                host: "127.0.0.1".into(),
                port: 3000,
                public_url: String::new(),
                tls: None,
                sign_manifest: false,
                minecraft: None,
                trusted_proxies: Vec::new(),
            },
            server: ServerSettings::default(),
            sync: Vec::new(),
            forbid: Vec::new(),
            theme: None,
            process: None,
            yggdrasil: YggdrasilConfig::default(),
        }
    }
}

impl Config {
    /// Suggested client download concurrency, clamped to a sane range.
    pub fn download_concurrency(&self) -> u8 {
        self.server.download_concurrency.clamp(1, 16)
    }

    /// Public URL of the yggdrasil endpoint, as seen by clients and
    /// authlib-injector.
    ///
    /// Resolution order: `[yggdrasil].base_url` (when set), then
    /// `[network].public_url + "/yggdrasil"`, then the bind address with the
    /// effective TLS scheme. The legacy placeholder from older templates is
    /// treated as unset so existing files keep working.
    pub fn yggdrasil_base_url(&self) -> String {
        let configured = self.yggdrasil.base_url.trim().trim_end_matches('/');
        if !configured.is_empty() {
            return configured.to_string();
        }

        let public = self.network.public_url.trim().trim_end_matches('/');
        if !public.is_empty() {
            return format!("{public}/yggdrasil");
        }

        // Prefer the scheme the daemon actually serves.
        let scheme = if self.network.tls.is_some() {
            "https"
        } else {
            "http"
        };
        format!(
            "{scheme}://{}:{}/yggdrasil",
            self.network.host.trim(),
            self.network.port
        )
    }

    pub fn load(paths: &SyncraftPaths) -> Option<Self> {
        if !paths.workspace().exists() {
            log_debug!("Workspace not found at {}", paths.workspace().display());
            return None;
        }

        let config_path = paths.config_path();
        let config_str = match std::fs::read_to_string(&config_path) {
            Ok(s) => s,
            Err(e) => {
                log_warn!("Failed to read config at {}: {e}", config_path.display());
                return None;
            }
        };
        let config: Config = match toml::from_str(&config_str) {
            Ok(c) => c,
            Err(e) => {
                log_warn!("Failed to parse config at {}: {e}", config_path.display());
                return None;
            }
        };

        log_debug!(
            "Config loaded: {} (MC {})",
            config.info.name,
            config.info.vanilla_version
        );

        Some(config)
    }
}

impl Config {
    /// Render a commented starter configuration.
    ///
    /// Core values are active; optional sections are present as fully
    /// commented examples so an operator can enable them without consulting
    /// another document. The result is valid TOML both as generated and after
    /// uncommenting the examples.
    pub fn example_toml(&self) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        writeln!(
            out,
            "# Syncraft server configuration.\n\
             # Generated by `syncraft init`; edit freely and restart the daemon.\n\
             # Optional sections and fields are commented out. Uncomment what you need."
        )
        .unwrap();
        writeln!(out).unwrap();

        if !self.forbid.is_empty() {
            writeln!(
                out,
                "# Optional: client paths that must not exist on clients.\nforbid = {}",
                toml_array(self.forbid.iter().map(|path| path.display().to_string()))
            )
            .unwrap();
        }
        writeln!(out).unwrap();

        writeln!(out, "[info]").unwrap();
        writeln!(
            out,
            "# Display name, used in logs and UI. Safe to change at any time."
        )
        .unwrap();
        writeln!(out, "name = {}", toml_string(&self.info.name)).unwrap();
        writeln!(
            out,
            "# Stable management id used by `syncraft server ...` and scripts."
        )
        .unwrap();
        writeln!(out, "id = {}", toml_string(&self.info.id)).unwrap();
        writeln!(
            out,
            "vanilla_version = {}",
            toml_string(&self.info.vanilla_version)
        )
        .unwrap();
        match &self.info.loader {
            Loader::Vanilla => {
                writeln!(out, "loader = \"Vanilla\"").unwrap();
                writeln!(
                    out,
                    "# Fabric example:\n\
                     # [info.loader.Fabric]\n\
                     # loader_version = \"0.16.10\""
                )
                .unwrap();
            }
            Loader::Fabric { loader_version } => {
                writeln!(out, "[info.loader.Fabric]").unwrap();
                writeln!(out, "loader_version = {}", toml_string(loader_version)).unwrap();
            }
            Loader::Forge { loader_version } => {
                writeln!(out, "[info.loader.Forge]").unwrap();
                writeln!(out, "loader_version = {}", toml_string(loader_version)).unwrap();
            }
            Loader::NeoForge { loader_version } => {
                writeln!(out, "[info.loader.NeoForge]").unwrap();
                writeln!(out, "loader_version = {}", toml_string(loader_version)).unwrap();
            }
        }
        writeln!(out).unwrap();

        writeln!(out, "[network]").unwrap();
        writeln!(out, "host = {}", toml_string(&self.network.host)).unwrap();
        writeln!(out, "port = {}", self.network.port).unwrap();
        let public_url = if self.network.public_url.is_empty() {
            &format!("https://{}:{}", &self.network.host, self.network.port)
        } else {
            &self.network.public_url
        };
        writeln!(out, "public_url = {}", toml_string(public_url)).unwrap();
        writeln!(
            out,
            "# Sign the manifest with the server key. Recommended for plain HTTP.\n\
             sign_manifest = {}",
            self.network.sign_manifest
        )
        .unwrap();
        if !self.network.trusted_proxies.is_empty() {
            writeln!(
                out,
                "trusted_proxies = {}",
                toml_array(self.network.trusted_proxies.iter().cloned())
            )
            .unwrap();
        }
        writeln!(out).unwrap();

        match &self.network.tls {
            Some(tls) => {
                writeln!(out, "[network.tls]").unwrap();
                writeln!(
                    out,
                    "cert = {}",
                    toml_string(&tls.cert.display().to_string())
                )
                .unwrap();
                writeln!(out, "key = {}", toml_string(&tls.key.display().to_string())).unwrap();
            }
            None => {
                writeln!(
                    out,
                    "# Optional HTTPS listener. If a reverse proxy terminates TLS, leave this disabled.\n\
                     # [network.tls]\n\
                     # cert = \"certs/fullchain.pem\"\n\
                     # key = \"certs/privkey.pem\""
                )
                .unwrap();
            }
        }
        writeln!(out).unwrap();

        match &self.network.minecraft {
            Some(minecraft) => {
                writeln!(out, "[network.minecraft]").unwrap();
                writeln!(out, "# Local Minecraft backend.").unwrap();
                writeln!(out, "host = {}", toml_string(&minecraft.host)).unwrap();
                writeln!(out, "port = {}", minecraft.port).unwrap();
                writeln!(out, "proxy_protocol = {}", minecraft.proxy_protocol).unwrap();
                writeln!(out, "record_players = {}", minecraft.record_players).unwrap();
            }
            None => {
                writeln!(
                    out,
                    "# Optional: serve HTTP and Minecraft on the same port and forward\n\
                     # Minecraft to a local server. Only Java Edition TCP is proxied.\n\
                     # [network.minecraft]\n\
                     # host = \"127.0.0.1\"\n\
                     # port = 25565\n\
                     # proxy_protocol = false\n\
                     # record_players = true"
                )
                .unwrap();
            }
        }
        writeln!(out).unwrap();

        writeln!(out, "[server]").unwrap();
        writeln!(
            out,
            "snapshot_retention = {}",
            self.server.snapshot_retention
        )
        .unwrap();
        writeln!(
            out,
            "download_concurrency = {}",
            self.server.download_concurrency
        )
        .unwrap();
        writeln!(out).unwrap();

        match &self.process {
            Some(process) => render_process(&mut out, process),
            None => {
                writeln!(
                    out,
                    "# Optional: let the daemon manage the Minecraft process.\n\
                     # [process]\n\
                     # command = \"java\"\n\
                     # args = [\"-Xmx4G\", \"-jar\", \"server.jar\", \"nogui\"]\n\
                     # working_dir = \".\"\n\
                     # autostart = false\n\
                     # auto_restart = true\n\
                     # restart_delay_secs = 5\n\
                     # stop_timeout_secs = 30\n\
                     # authlib = true\n\
                     # ready_pattern = \"Done (\"\n\
                     #\n\
                     # [process.env]\n\
                     # JAVA_HOME = \"/usr/lib/jvm/java-21-openjdk\"\n\
                     #\n\
                     # [[process.script]]\n\
                     # name = \"backup\"\n\
                     # trigger = \"manual\"\n\
                     # file = \"backup.mcfunction\"\n\
                     # wait_for = \"Saved the game\"\n\
                     # timeout_secs = 60\n\
                     # wait = true"
                )
                .unwrap();
            }
        }
        writeln!(out).unwrap();

        if let Some(theme) = &self.theme {
            writeln!(out, "[theme]").unwrap();
            writeln!(
                out,
                "path = {}",
                toml_string(&theme.path.display().to_string())
            )
            .unwrap();
        }
        writeln!(out).unwrap();

        if self.sync.is_empty() {
            writeln!(
                out,
                "# Files and directories to synchronize. Add one [[sync]] block per entry.\n\
                 # [[sync]]\n\
                 # source = \"mods/\"\n\
                 # target = \"mods/\"\n\
                 # mode = \"minimal\"\n\
                 #\n\
                 # [sync.dir_filters]\n\
                 # Only used when `source` is a directory.\n\
                 # Analyze mod JARs locally and hide the ones that cannot run on a client.\n\
                 # mod_filter = true\n\
                 # Paths are relative to `source`, overriding `mod_filter`.\n\
                 # ignore = [\"server-only\", \"regex:^.*-server\\\\.jar$\"]\n\
                 # Always sync these files, overriding `ignore` and `mod_filter`.\n\
                 # preserve = [\"server-only/keep.jar\", \"regex:.*-client\\\\.jar$\"]"
            )
            .unwrap();
        } else {
            for sync in &self.sync {
                writeln!(out, "[[sync]]").unwrap();
                writeln!(
                    out,
                    "source = {}",
                    toml_string(&sync.source.display().to_string())
                )
                .unwrap();
                writeln!(
                    out,
                    "target = {}",
                    toml_string(&sync.target.display().to_string())
                )
                .unwrap();
                writeln!(out, "mode = {}", toml_string(sync_mode_name(sync.mode))).unwrap();
                if let Some(target_is_dir) = sync.target_is_dir {
                    writeln!(out, "target_is_dir = {target_is_dir}").unwrap();
                }
                writeln!(out).unwrap();
                render_sync_dir_filters(&mut out, &sync.dir_filters);
                writeln!(out).unwrap();
            }
        }
        writeln!(out).unwrap();

        writeln!(out, "[yggdrasil]").unwrap();
        if let Some(server_name) = &self.yggdrasil.server_name {
            writeln!(out, "server_name = {}", toml_string(server_name)).unwrap();
        } else {
            writeln!(
                out,
                "# server_name = \"My Server\"\n\
                 # Public URL used by clients and authlib-injector. Include a non-default port if applicable."
            )
            .unwrap();
        }
        if !self.yggdrasil.base_url.trim().is_empty() {
            writeln!(out, "base_url = {}", toml_string(&self.yggdrasil.base_url)).unwrap();
        }
        writeln!(
            out,
            "skin_domains = {}",
            toml_array(self.yggdrasil.skin_domains.iter().cloned())
        )
        .unwrap();
        writeln!(
            out,
            "identity_falsification = {}",
            self.yggdrasil.identity_falsification
        )
        .unwrap();
        writeln!(out, "skin_fallback = {}", self.yggdrasil.skin_fallback).unwrap();
        writeln!(out).unwrap();

        match &self.yggdrasil.email {
            Some(email) => {
                writeln!(out, "[yggdrasil.email]").unwrap();
                writeln!(out, "smtp_host = {}", toml_string(&email.smtp_host)).unwrap();
                writeln!(out, "smtp_port = {}", email.smtp_port).unwrap();
                writeln!(out, "username = {}", toml_string(&email.username)).unwrap();
                writeln!(out, "password = {}", toml_string(&email.password)).unwrap();
                writeln!(out, "from_name = {}", toml_string(&email.from_name)).unwrap();
            }
            None => {
                writeln!(
                    out,
                    "# Optional SMTP settings for registration email verification.\n\
                     # [yggdrasil.email]\n\
                     # smtp_host = \"smtp.example.com\"\n\
                     # smtp_port = 587\n\
                     # username = \"noreply@example.com\"\n\
                     # password = \"your_password\"\n\
                     # from_name = \"Syncraft\""
                )
                .unwrap();
            }
        }

        out
    }
}

fn toml_string(value: &str) -> String {
    toml::Value::String(value.to_string()).to_string()
}

fn toml_array(values: impl IntoIterator<Item = String>) -> String {
    toml::Value::Array(values.into_iter().map(toml::Value::String).collect()).to_string()
}

fn sync_mode_name(mode: SyncMode) -> &'static str {
    match mode {
        SyncMode::IfMissing => "ifmissing",
        SyncMode::Minimal => "minimal",
        SyncMode::Strict => "strict",
        SyncMode::Forbidden => "forbidden",
    }
}

fn script_trigger_name(trigger: &ScriptTrigger) -> &'static str {
    match trigger {
        ScriptTrigger::Manual => "manual",
        ScriptTrigger::OnStart => "on_start",
        ScriptTrigger::OnStop => "on_stop",
        ScriptTrigger::OnCrash => "on_crash",
    }
}

fn render_sync_dir_filters(out: &mut String, filters: &FiltersConfig) {
    use std::fmt::Write as _;

    writeln!(out, "[sync.dir_filters]").unwrap();
    writeln!(
        out,
        "# Only used when `source` is a directory.\n\
         # Analyze mod JARs locally and hide the ones that cannot run on a client.\n\
         mod_filter = {}",
        filters.mod_filter
    )
    .unwrap();
    if filters.ignore.is_empty() {
        writeln!(
            out,
            "# Paths relative to `source` to exclude from sync. Plain entries also match directories.\n\
             # Prefix an entry with `regex:` to use a regular expression.\n\
             # ignore = [\"server-only\", \"regex:^.*-server\\\\.jar$\"]"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "ignore = {}",
            toml_array(filters.ignore.iter().cloned())
        )
        .unwrap();
    }
    if filters.preserve.is_empty() {
        writeln!(
            out,
            "# Always sync these files, overriding `ignore` and `mod_filter`.\n\
             # preserve = [\"server-only/keep.jar\", \"regex:.*-client\\\\.jar$\"]"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "preserve = {}",
            toml_array(filters.preserve.iter().cloned())
        )
        .unwrap();
    }
}

fn render_process(out: &mut String, process: &ProcessConfig) {
    use std::fmt::Write as _;

    writeln!(out, "[process]").unwrap();
    writeln!(
        out,
        "# Java executable or launch script (run.sh/start.sh when omitted)."
    )
    .unwrap();
    if let Some(command) = &process.command {
        writeln!(out, "command = {}", toml_string(command)).unwrap();
    } else {
        writeln!(out, "# command = \"java\"").unwrap();
    }
    writeln!(out, "args = {}", toml_array(process.args.iter().cloned())).unwrap();
    if let Some(working_dir) = &process.working_dir {
        writeln!(
            out,
            "working_dir = {}",
            toml_string(&working_dir.display().to_string())
        )
        .unwrap();
    } else {
        writeln!(out, "# working_dir = \".\"").unwrap();
    }
    writeln!(out, "autostart = {}", process.autostart).unwrap();
    writeln!(out, "auto_restart = {}", process.auto_restart).unwrap();
    writeln!(out, "restart_delay_secs = {}", process.restart_delay_secs).unwrap();
    writeln!(out, "stop_timeout_secs = {}", process.stop_timeout_secs).unwrap();
    writeln!(out, "authlib = {}", process.authlib).unwrap();
    writeln!(
        out,
        "ready_pattern = {}",
        toml_string(&process.ready_pattern)
    )
    .unwrap();

    if process.env.is_empty() {
        writeln!(
            out,
            "# [process.env]\n# JAVA_HOME = \"/usr/lib/jvm/java-21-openjdk\""
        )
        .unwrap();
    } else {
        writeln!(out, "[process.env]").unwrap();
        for (key, value) in &process.env {
            writeln!(out, "{} = {}", key, toml_string(value)).unwrap();
        }
    }

    if process.scripts.is_empty() {
        writeln!(
            out,
            "# [[process.script]]\n\
             # name = \"backup\"\n\
             # trigger = \"manual\"\n\
             # file = \"backup.mcfunction\"\n\
             # wait_for = \"Saved the game\"\n\
             # timeout_secs = 60\n\
             # wait = true"
        )
        .unwrap();
    } else {
        for script in &process.scripts {
            writeln!(out, "[[process.script]]").unwrap();
            writeln!(out, "name = {}", toml_string(&script.name)).unwrap();
            writeln!(
                out,
                "trigger = {}",
                toml_string(script_trigger_name(&script.trigger))
            )
            .unwrap();
            if let Some(file) = &script.file {
                writeln!(out, "file = {}", toml_string(file)).unwrap();
            }
            if !script.commands.is_empty() {
                writeln!(
                    out,
                    "commands = {}",
                    toml_array(script.commands.iter().cloned())
                )
                .unwrap();
            }
            if let Some(wait_for) = &script.wait_for {
                writeln!(out, "wait_for = {}", toml_string(wait_for)).unwrap();
            }
            writeln!(out, "timeout_secs = {}", script.timeout_secs).unwrap();
            if !script.wait {
                writeln!(out, "wait = false").unwrap();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn config_default_values() {
        let config = Config::default();
        assert_eq!(config.info.name, "<name>");
        assert_eq!(config.info.vanilla_version, "0.00.0");
        assert!(config.sync.is_empty());
    }

    #[test]
    fn yggdrasil_base_url_prefers_configured_value() {
        let mut config = Config::default();
        config.yggdrasil.base_url = "https://mc.example.com/yggdrasil/".into();
        assert_eq!(
            config.yggdrasil_base_url(),
            "https://mc.example.com/yggdrasil"
        );
    }

    #[test]
    fn yggdrasil_base_url_falls_back_to_bind_address() {
        let config = Config::default();
        assert_eq!(
            config.yggdrasil_base_url(),
            "http://127.0.0.1:3000/yggdrasil"
        );
    }

    #[test]
    fn yggdrasil_base_url_derives_from_public_url() {
        let mut config = Config::default();
        config.network.public_url = "https://mc.example.com:25566/".into();
        assert_eq!(
            config.yggdrasil_base_url(),
            "https://mc.example.com:25566/yggdrasil"
        );
    }

    #[test]
    fn yggdrasil_base_url_override_beats_public_url() {
        let mut config = Config::default();
        config.network.public_url = "https://mc.example.com:25566".into();
        config.yggdrasil.base_url = "https://auth.example.com/yggdrasil".into();
        assert_eq!(
            config.yggdrasil_base_url(),
            "https://auth.example.com/yggdrasil"
        );
    }

    #[test]
    fn parses_documented_config() {
        // Mirrors `syncraft-docs/syncraft/quick-start/config-file.md`; keeps the
        // documentation and the deserializer in sync.
        let config: Config = toml::from_str(
            r#"
forbid = ["mods/old-client-only-mod.jar"]

[info]
name = "MyServer"
id = "myserver"
vanilla_version = "1.21.1"

[info.loader.Fabric]
loader_version = "0.16.10"

[network]
host = "127.0.0.1"
port = 3000
sign_manifest = true

[network.tls]
cert = "certs/fullchain.pem"
key = "certs/privkey.pem"

[server]
snapshot_retention = 8
download_concurrency = 2

[theme]
path = "theme"

[[sync]]
source = "mods/"
target = "mods/"
mode = "minimal"

[sync.dir_filters]
mod_filter = true
ignore = ["server-only.jar", "regex:^.*-server\\.jar$"]
preserve = ["server-only/keep.jar"]

[yggdrasil]
base_url = "https://mc.example.com/yggdrasil"
skin_domains = ["example.com"]
identity_falsification = false
"#,
        )
        .unwrap();

        assert!(config.network.sign_manifest);
        assert_eq!(
            config.network.tls.as_ref().map(|tls| tls.cert.as_path()),
            Some(std::path::Path::new("certs/fullchain.pem"))
        );
        assert_eq!(config.server.snapshot_retention, 8);
        assert_eq!(config.download_concurrency(), 2);
        assert_eq!(
            config.theme.as_ref().map(|theme| theme.path.as_path()),
            Some(std::path::Path::new("theme"))
        );
        assert_eq!(config.forbid.len(), 1);
        assert_eq!(config.sync.len(), 1);
        assert!(config.sync[0].dir_filters.mod_filter);
        assert_eq!(config.sync[0].dir_filters.ignore.len(), 2);
        assert_eq!(
            config.sync[0].dir_filters.preserve,
            vec!["server-only/keep.jar"]
        );
        assert_eq!(config.info.id, "myserver");
        assert_eq!(
            config.yggdrasil_base_url(),
            "https://mc.example.com/yggdrasil"
        );
    }

    #[test]
    fn download_concurrency_is_clamped() {
        let mut config = Config::default();
        config.server.download_concurrency = 99;
        assert_eq!(config.download_concurrency(), 16);
        config.server.download_concurrency = 0;
        assert_eq!(config.download_concurrency(), 1);
    }

    #[test]
    fn example_toml_is_valid_and_contains_commented_options() {
        let mut config = Config::default();
        config.info.name = "My Server".into();
        config.info.id = "my-server".into();
        config.info.vanilla_version = "1.21.1".into();
        config.info.loader = Loader::Fabric {
            loader_version: "0.16.10".into(),
        };
        config.yggdrasil.base_url = "https://mc.example.com/yggdrasil".into();
        config.yggdrasil.skin_domains = vec!["mc.example.com".into()];

        let text = config.example_toml();
        assert!(text.contains("# [network.minecraft]"));
        assert!(text.contains("# [process]"));
        assert!(text.contains("# [[sync]]"));
        assert!(text.contains("[sync.dir_filters]"));
        assert!(text.contains("name = \"My Server\""));
        assert!(text.contains("[info.loader.Fabric]"));

        let parsed: Config = toml::from_str(&text).expect("generated template must parse");
        assert_eq!(parsed.info.name, "My Server");
        assert_eq!(parsed.info.id, "my-server");
        assert_eq!(
            parsed.yggdrasil.base_url,
            "https://mc.example.com/yggdrasil"
        );
        assert_eq!(parsed.yggdrasil.skin_domains, vec!["mc.example.com"]);
        assert!(parsed.process.is_none());
        assert!(parsed.sync.is_empty());
    }

    #[test]
    fn example_toml_renders_active_optional_sections() {
        let mut config = Config::default();
        config.info.loader = Loader::NeoForge {
            loader_version: "21.1.235".into(),
        };
        config.network.tls = Some(TlsConfig {
            cert: "certs/fullchain.pem".into(),
            key: "certs/privkey.pem".into(),
        });
        config.network.minecraft = Some(MinecraftProxyConfig {
            host: "127.0.0.1".into(),
            port: 25565,
            proxy_protocol: true,
            record_players: false,
        });
        config.process = Some(ProcessConfig {
            command: Some("java".into()),
            args: vec!["-jar".into(), "server.jar".into()],
            authlib: true,
            scripts: vec![ProcessScript {
                name: "backup".into(),
                trigger: ScriptTrigger::Manual,
                file: Some("backup.mcfunction".into()),
                commands: Vec::new(),
                wait_for: Some("Saved the game".into()),
                timeout_secs: 60,
                wait: false,
            }],
            ..Default::default()
        });
        config.sync = vec![SyncObject {
            source: "mods/".into(),
            target: "mods/".into(),
            mode: SyncMode::Minimal,
            dir_filters: FiltersConfig {
                mod_filter: true,
                ignore: vec!["server-only.jar".into()],
                preserve: vec!["server-only/keep.jar".into()],
            },
            target_is_dir: None,
        }];

        let text = config.example_toml();
        let parsed: Config = toml::from_str(&text).expect("generated template must parse");
        assert!(parsed.network.tls.is_some());
        assert_eq!(
            parsed.network.minecraft.as_ref().map(|value| value.port),
            Some(25565)
        );
        assert_eq!(parsed.sync.len(), 1);
        assert!(parsed.sync[0].dir_filters.mod_filter);
        assert_eq!(parsed.sync[0].dir_filters.ignore, vec!["server-only.jar"]);
        assert_eq!(
            parsed.sync[0].dir_filters.preserve,
            vec!["server-only/keep.jar"]
        );
        assert_eq!(
            parsed.process.as_ref().map(|value| value.authlib),
            Some(true)
        );
        assert_eq!(
            parsed
                .process
                .as_ref()
                .and_then(|value| value.scripts.first())
                .and_then(|script| script.file.as_deref()),
            Some("backup.mcfunction")
        );
        assert_eq!(
            parsed
                .process
                .as_ref()
                .and_then(|value| value.scripts.first())
                .map(|script| script.wait),
            Some(false)
        );
    }

    #[test]
    fn minecraft_proxy_is_optional_and_defaults_are_safe() {
        let without: Config = toml::from_str(
            r#"
[info]
name = "Test"
id = "test"
vanilla_version = "1.21.1"
loader = "Vanilla"

[network]
host = "127.0.0.1"
port = 3000

[[sync]]
source = "mods/"
target = "mods/"

[yggdrasil]
base_url = "https://mc.example.com/yggdrasil"
skin_domains = []
identity_falsification = false
"#,
        )
        .unwrap();
        assert!(without.network.minecraft.is_none());
        assert!(without.network.trusted_proxies.is_empty());

        let config: Config = toml::from_str(
            r#"
[info]
name = "Test"
id = "test"
vanilla_version = "1.21.1"
loader = "Vanilla"

[network]
host = "0.0.0.0"
port = 3000
trusted_proxies = ["127.0.0.1"]

[network.minecraft]
port = 25565
proxy_protocol = true

[[sync]]
source = "mods/"
target = "mods/"

[yggdrasil]
base_url = "https://mc.example.com/yggdrasil"
skin_domains = ["mc.example.com"]
identity_falsification = false
"#,
        )
        .unwrap();

        let minecraft = config.network.minecraft.expect("proxy config");
        assert_eq!(minecraft.host, "127.0.0.1");
        assert_eq!(minecraft.port, 25565);
        assert!(minecraft.proxy_protocol);
        assert!(minecraft.record_players);
        assert_eq!(config.network.trusted_proxies, vec!["127.0.0.1"]);
    }

    #[test]
    fn process_config_is_optional_and_parses_scripts() {
        let config: Config = toml::from_str(
            r#"
[info]
name = "Test"
id = "test"
vanilla_version = "1.21.1"
loader = "Vanilla"

[network]
host = "127.0.0.1"
port = 3000

[process]
command = "java"
args = ["-Xmx4G", "-jar", "server.jar", "nogui"]
autostart = true
auto_restart = true
authlib = true
ready_pattern = "Done ("

[[process.script]]
name = "backup"
trigger = "manual"
file = "backup.mcfunction"
wait_for = "Saved the game"
timeout_secs = 60

[[sync]]
source = "mods/"
target = "mods/"

[yggdrasil]
base_url = "https://mc.example.com/yggdrasil"
skin_domains = ["mc.example.com"]
identity_falsification = false
"#,
        )
        .unwrap();

        let process = config.process.expect("process config");
        assert_eq!(process.command.as_deref(), Some("java"));
        assert!(process.autostart);
        assert!(process.auto_restart);
        assert_eq!(process.scripts.len(), 1);
        assert_eq!(
            process.scripts[0].file.as_deref(),
            Some("backup.mcfunction")
        );
        assert_eq!(process.scripts[0].trigger, ScriptTrigger::Manual);
        assert!(process.scripts[0].wait);
    }

    #[test]
    fn sync_mode_names() {
        let parse = |mode: &str| -> Result<SyncObject, toml::de::Error> {
            toml::from_str(&format!(
                "source = \"mods\"\ntarget = \"mods\"\nmode = \"{mode}\"\n"
            ))
        };

        assert_eq!(parse("ifmissing").unwrap().mode, SyncMode::IfMissing);
        assert_eq!(
            toml::Value::try_from(SyncMode::IfMissing).unwrap().as_str(),
            Some("ifmissing")
        );
        assert_eq!(parse("minimal").unwrap().mode, SyncMode::Minimal);
        assert_eq!(parse("strict").unwrap().mode, SyncMode::Strict);
        assert_eq!(parse("forbidden").unwrap().mode, SyncMode::Forbidden);

        // `default` is not accepted; use `ifmissing`.
        assert!(parse("default").is_err());

        // Omitting `mode` keeps the documented default.
        let object: SyncObject = toml::from_str("source = \"mods\"\ntarget = \"mods\"").unwrap();
        assert_eq!(object.mode, SyncMode::Strict);
    }

    #[tokio::test]
    async fn config_load_no_workspace_returns_none() {
        let paths = SyncraftPaths::new(PathBuf::from("/tmp/no-such-dir-12345"));
        let config = Config::load(&paths);
        assert!(config.is_none());
    }

    #[tokio::test]
    async fn config_load_valid_file() {
        let tmp = std::env::temp_dir().join("syncraft_test_config");
        let _ = fs::create_dir_all(tmp.join("syncraft"));
        let paths = SyncraftPaths::new(tmp.clone());

        let toml_content = r#"
[info]
name = "TestServer"
id = "testserver"
vanilla_version = "1.20.1"
loader = "Vanilla"

[network]
host = "127.0.0.1"
port = 3000

[[sync]]
source = "mods"
target = "mods"

[yggdrasil]
base_url = "http://localhost/yggdrasil"
skin_domains = ["example.com"]
identity_falsification = false
"#;
        fs::write(paths.config_path(), toml_content).unwrap();

        let config = Config::load(&paths).unwrap();
        assert_eq!(config.info.name, "TestServer");
        assert_eq!(config.info.id, "testserver");
        assert_eq!(config.info.vanilla_version, "1.20.1");
        assert_eq!(config.sync.len(), 1);
        assert_eq!(config.yggdrasil.base_url, "http://localhost/yggdrasil");
        assert_eq!(config.yggdrasil.skin_domains, vec!["example.com"]);

        // Cleanup
        let _ = fs::remove_dir_all(tmp.join("syncraft"));
        let _ = fs::remove_file(tmp.join("syncraft.toml"));
    }

    #[tokio::test]
    async fn config_load_invalid_toml() {
        let tmp = std::env::temp_dir().join("syncraft_test_invalid");
        let _ = fs::create_dir_all(tmp.join("syncraft"));
        let paths = SyncraftPaths::new(tmp.clone());

        fs::write(paths.config_path(), "not valid toml {{{").unwrap();

        let config = Config::load(&paths);
        assert!(config.is_none());

        // Cleanup
        let _ = fs::remove_dir_all(tmp.join("syncraft"));
        let _ = fs::remove_file(tmp.join("syncraft.toml"));
    }

    #[tokio::test]
    async fn check_ser() {
        let config = Config {
            sync: vec![SyncObject {
                source: "test".into(),
                target: "test".into(),
                mode: SyncMode::IfMissing,
                dir_filters: Default::default(),
                target_is_dir: None,
            }],
            ..Default::default()
        };
        let config_str = toml::to_string_pretty(&config).unwrap();
        println!("{}", config_str)
    }
}
