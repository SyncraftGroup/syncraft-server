use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use console_info::Ui;
use git2::{Delta, Oid, Repository, Sort};
use syncraft_protocol::UpdateInfo;
use toml_edit::{Array, DocumentMut, Item, Table, Value};

use crate::daemon::ipc::{IpcRequest, IpcResponse, is_daemon_alive, send_request};
use crate::filter::FileFilters;
use crate::mod_sync::{self, AnalysisCache, JarCandidate};
use crate::{
    config::Config,
    error::Error,
    log_debug,
    paths::{GlobalPaths, SyncraftPaths},
};
use crate::{log_error, log_warn};

use crate::message::{MessageKey, translate};

pub enum GitAction {
    Init,
    Status,
    Publish,
}

pub fn run(paths: SyncraftPaths, action: Option<GitAction>) -> Result<(), Error> {
    let action = action.unwrap_or(GitAction::Status);

    let config = if let Some(config) = Config::load(&paths) {
        config
    } else {
        Ui::get().error(&translate(&MessageKey::Uninitialized));
        return Ok(());
    };
    match action {
        GitAction::Init => {
            init_repo(&paths, &config)?;
        }
        GitAction::Status => {
            let repository = if let Ok(repo) = GitRepository::open(&paths.root()) {
                repo
            } else {
                Ui::get().error(&translate(&MessageKey::Uninitialized));
                return Ok(());
            };
            generate_gitignore(&paths, &config)?;
            let changes = repository.status()?;
            Ui::get().echo(&translate(&MessageKey::Changes(changes)));
        }
        GitAction::Publish => {
            let global = GlobalPaths::discover();
            let registry = crate::daemon::registry::Registry::load(&global)?;
            if registry.find_path(&paths.root()).is_none() {
                Ui::get().error(&translate(&MessageKey::ServerNotRegistered));
                return Ok(());
            }
            // Pre-check: daemon must be alive before going through the
            // editor / confirm / commit flow.
            if !is_daemon_alive(&global.socket_path(), &global.pid_file()) {
                Ui::get().error(&translate(&MessageKey::DaemonNotRunningPublish));
                return Ok(());
            }

            let repository = if let Ok(repo) = GitRepository::open(&paths.root()) {
                repo
            } else {
                Ui::get().error(&translate(&MessageKey::Uninitialized));
                return Ok(());
            };

            // Resolve ambiguous mod-type decisions before checking for changes:
            // uncertain mods are withheld from the manifest, so the review
            // itself may be the only pending change.
            let config = if review_low_confidence_mods(&config, &paths)? {
                Config::load(&paths).unwrap_or(config)
            } else {
                config
            };
            generate_gitignore(&paths, &config)?;
            let changes = repository.status()?;
            if changes.is_empty() {
                Ui::get().warn(&translate(&MessageKey::PublishAbortedEmptyUpdate));
                return Ok(());
            }

            let msg = CommitMsg::new(&paths);
            msg.create_default(&changes)?;

            let editor = get_editor();
            let edit_status = if let Ok(status) = msg.edit(&editor) {
                status
            } else {
                Ui::get().error(&translate(&MessageKey::FailedToLaunchEditor(editor)));
                return Ok(());
            };

            if !edit_status.success() {
                Ui::get().error(&translate(&MessageKey::EditorExitedUnexpectedly(
                    editor,
                    edit_status,
                )));
                return Ok(());
            }

            let msg_str = if let Some(msg_str) = msg.read()? {
                msg_str
            } else {
                // An empty message aborts the publish.
                Ui::get().warn(&translate(&MessageKey::PublishAbortedEmptyMessage));
                return Ok(());
            };

            let ui = Ui::get();
            ui.info(&translate(&MessageKey::Text(msg_str.clone())));
            ui.echo(&translate(&MessageKey::Changes(changes)));

            if !ui.confirm(&translate(&MessageKey::PublishConfirm))? {
                ui.warn(&translate(&MessageKey::PublishCancelled));
                return Ok(());
            }

            let oid = repository.commit(msg_str)?;

            publish_request(oid, &paths, &global)?;
        }
    }
    Ok(())
}

/// Ask the operator about mods whose mod-type result is not trustworthy.
///
/// Only `sync[].dir_filters.mod_filter = true` entries participate, and files
/// with an explicit `ignore`/`preserve` rule are left alone. When the chosen
/// action differs from the base mod-type recommendation, the corresponding
/// rule is written back to `syncraft.toml`.
fn review_low_confidence_mods(config: &Config, paths: &SyncraftPaths) -> Result<bool, Error> {
    if !config
        .sync
        .iter()
        .any(|object| object.dir_filters.mod_filter)
    {
        return Ok(false);
    }

    let (candidates, hashes) = collect_mod_candidates(config, paths)?;
    if candidates.is_empty() {
        return Ok(false);
    }

    let mut cache = AnalysisCache::load(paths);
    let outcomes = mod_sync::decide_jars(&mut cache, &candidates)?;

    let reviewable = candidates
        .iter()
        .zip(&outcomes)
        .filter(|(candidate, outcome)| candidate.auto && outcome.review.is_some())
        .count();
    if reviewable > 2 {
        Ui::get().step(&translate(&MessageKey::ModFilterMayTakeAWhile));
    }

    let mut final_sync: Vec<bool> = outcomes.iter().map(|outcome| outcome.sync).collect();
    let mut overrides = Vec::new();
    for (index, (candidate, outcome)) in candidates.iter().zip(&outcomes).enumerate() {
        if !candidate.auto {
            continue;
        }
        let Some(reason) = outcome.review else {
            continue;
        };

        let info = outcome.info.as_ref();
        let display = candidate
            .path
            .strip_prefix(paths.root())
            .unwrap_or(&candidate.path);
        Ui::get().warn(&translate(&MessageKey::ReviewMod {
            path: display.display().to_string(),
            modid: info
                .and_then(|info| info.modid.clone())
                .unwrap_or_else(|| "-".to_string()),
            confidence: info
                .map(|info| mod_sync::confidence_label(info.client_env.confidence))
                .unwrap_or("unknown"),
            recommendation: mod_sync::recommendation_label(outcome.recommendation),
            reason: reason.label(),
        }));

        let sync_label = translate(&MessageKey::SelectOptionSync);
        let ignore_label = translate(&MessageKey::SelectOptionIgnore);
        let selected = Ui::get().select(
            &translate(&MessageKey::SelectModSync {
                path: display.display().to_string(),
            }),
            vec![sync_label.clone(), ignore_label.clone()],
        )?;
        let wants_sync = selected == sync_label;
        final_sync[index] = wants_sync;
        // Reviewed decisions are always made explicit: the daemon withholds
        // uncertain mods until a preserve/ignore rule resolves them.
        overrides.push(FilterOverride {
            sync_index: candidate.sync_index,
            relative: filter_path_string(&candidate.relative),
            sync_to_client: wants_sync,
        });
    }

    cache.retain(&hashes);
    cache.save(paths)?;

    let changed = !overrides.is_empty();
    if changed {
        write_filter_overrides(paths, &overrides)?;

        let config_display = paths.config_path().display().to_string();
        for update in &overrides {
            let source = config
                .sync
                .get(update.sync_index)
                .map(|object| object.source.display().to_string())
                .unwrap_or_default();
            Ui::get().info(&translate(&MessageKey::FilterOverrideWritten {
                config: config_display.clone(),
                sync: update.sync_index + 1,
                source,
                field: if update.sync_to_client {
                    "preserve"
                } else {
                    "ignore"
                },
                entry: update.relative.clone(),
            }));
        }
    }

    let mut sync_mods = Vec::new();
    let mut skip_mods = Vec::new();
    let mut seen_paths = HashSet::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let path = candidate
            .path
            .strip_prefix(paths.root())
            .unwrap_or(&candidate.path)
            .display()
            .to_string();
        if !seen_paths.insert(path.clone()) {
            continue;
        }
        let modid = outcomes[index]
            .info
            .as_ref()
            .and_then(|info| info.modid.clone())
            .unwrap_or_else(|| "-".to_string());
        let entry = (modid, path);
        if final_sync[index] {
            sync_mods.push(entry);
        } else {
            skip_mods.push(entry);
        }
    }
    sync_mods.sort();
    skip_mods.sort();
    if !sync_mods.is_empty() || !skip_mods.is_empty() {
        Ui::get().echo(&translate(&MessageKey::ModFilterSummary {
            sync: sync_mods,
            skip: skip_mods,
        }));
    }

    Ok(changed)
}

fn collect_mod_candidates(
    config: &Config,
    paths: &SyncraftPaths,
) -> Result<(Vec<JarCandidate>, HashSet<String>), Error> {
    let mut candidates = Vec::new();
    let mut hashes = HashSet::new();

    for (sync_index, object) in config.sync.iter().enumerate() {
        let source = paths.resolve(&object.source);
        if source.is_file() {
            if !is_jar_path(&source) {
                continue;
            }
            let hash = mod_sync::hash_file(&source)?;
            hashes.insert(hash.clone());
            candidates.push(JarCandidate {
                sync_index,
                relative: source.file_name().map(PathBuf::from).unwrap_or_default(),
                path: source,
                hash,
                auto: false,
                explicit_preserve: false,
                explicit_ignore: false,
            });
        } else if source.is_dir() {
            let filters = FileFilters::new(&object.dir_filters);
            let mut jars = Vec::new();
            collect_jars(&source, &source, &mut jars)?;
            for (path, relative) in jars {
                let preserve = filters.preserve(&relative);
                let ignore = filters.ignore(&relative);
                let hash = mod_sync::hash_file(&path)?;
                hashes.insert(hash.clone());
                candidates.push(JarCandidate {
                    sync_index,
                    relative,
                    path,
                    hash,
                    auto: object.dir_filters.mod_filter && !preserve && !ignore,
                    explicit_preserve: preserve,
                    explicit_ignore: ignore,
                });
            }
        }
    }

    Ok((candidates, hashes))
}

struct FilterOverride {
    sync_index: usize,
    /// Path relative to the sync source directory, with `/` separators.
    relative: String,
    /// `true` writes `preserve`, `false` writes `ignore`.
    sync_to_client: bool,
}

fn collect_jars(
    root: &Path,
    directory: &Path,
    output: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), Error> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_jars(root, &path, output)?;
        } else if is_jar_path(&path) {
            let relative = path
                .strip_prefix(root)
                .map_err(|error| Error::Server(error.to_string()))?
                .to_path_buf();
            output.push((path, relative));
        }
    }
    Ok(())
}

fn is_jar_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("jar"))
}

fn filter_path_string(path: &Path) -> String {
    let value = path.to_string_lossy().replace('\\', "/");
    value.strip_prefix("./").unwrap_or(&value).to_string()
}

fn write_filter_overrides(
    paths: &SyncraftPaths,
    overrides: &[FilterOverride],
) -> Result<(), Error> {
    let config_path = paths.config_path();
    let text = fs::read_to_string(&config_path)?;
    let mut document: DocumentMut = text.parse()?;

    {
        let sync = document
            .get_mut("sync")
            .and_then(Item::as_array_of_tables_mut)
            .ok_or_else(|| Error::Server("config has no [[sync]] array".to_string()))?;

        for update in overrides {
            let table = sync.get_mut(update.sync_index).ok_or_else(|| {
                Error::Server(format!("config has no sync[{}]", update.sync_index))
            })?;
            let filters_item = table
                .entry("dir_filters")
                .or_insert(Item::Table(Table::new()));
            let filters = filters_item
                .as_table_like_mut()
                .ok_or_else(|| Error::Server("sync.dir_filters is not a TOML table".to_string()))?;

            let field = if update.sync_to_client {
                "preserve"
            } else {
                "ignore"
            };
            let array_item = filters
                .entry(field)
                .or_insert(Item::Value(Value::Array(Array::new())));
            let array = array_item.as_array_mut().ok_or_else(|| {
                Error::Server(format!("sync.dir_filters.{field} is not a TOML array"))
            })?;
            if !array
                .iter()
                .any(|value| value.as_str() == Some(update.relative.as_str()))
            {
                array.push(update.relative.clone());
            }
        }
    }

    fs::write(config_path, document.to_string())?;
    Ok(())
}

fn publish_request(oid: Oid, paths: &SyncraftPaths, global: &GlobalPaths) -> Result<(), Error> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Daemon(format!("Failed to create runtime: {}", e)))?;

    let id = Config::load(paths)
        .map(|config| config.info.id)
        .unwrap_or_else(|| paths.root().display().to_string());
    match rt.block_on(send_request(
        &global.socket_path(),
        &IpcRequest::Update { id: id.clone() },
    )) {
        Ok(IpcResponse::Ok) => {
            let hash = oid.to_string();
            Ui::get().ok(&translate(&MessageKey::Published(hash)));
        }
        Ok(IpcResponse::Error { message }) => {
            log_error!("Daemon reported error: {}", message);
            Ui::get().error(&translate(&MessageKey::Failed { reason: message }));
        }
        Err(e) => {
            let reason = e.to_string();
            log_warn!("Failed to contact daemon: {}", reason);
            Ui::get().error(&translate(&MessageKey::DaemonIpcError { reason }));
            if let Ok(pid_str) = fs::read_to_string(global.pid_file()) {
                Ui::get().warn(&translate(&MessageKey::DaemonStalePid {
                    pid: pid_str.trim().to_string(),
                    pid_file: global.pid_file().display().to_string(),
                }));
            }
        }
        _ => {
            log_warn!("Unexpected IPC response from daemon");
        }
    }
    Ok(())
}

#[derive(Debug)]
pub enum Change {
    Added(PathBuf),
    Modified(PathBuf),
    Deleted(PathBuf),
    Renamed { from: PathBuf, to: PathBuf },
    Ignored,
}

pub struct GitRepository {
    inner: Repository,
}

impl GitRepository {
    fn init(path: &Path) -> Result<Self, Error> {
        Ok(Self {
            inner: Repository::init(path)?,
        })
    }

    pub fn open(path: &Path) -> Result<Self, Error> {
        Ok(Self {
            inner: Repository::open(path)?,
        })
    }

    fn commit(&self, msg: String) -> Result<Oid, Error> {
        let mut index = self.inner.index()?;
        index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)?;
        index.write()?;

        let tree_id = index.write_tree()?;
        let tree = self.inner.find_tree(tree_id)?;

        let sig = git2::Signature::now("syncraft", "syncraft@local")?;

        let parent = self
            .inner
            .head()
            .ok()
            .and_then(|h| h.target())
            .and_then(|id| self.inner.find_commit(id).ok());

        let oid = match parent {
            Some(parent) => self
                .inner
                .commit(Some("HEAD"), &sig, &sig, &msg, &tree, &[&parent])?,
            None => self
                .inner
                .commit(Some("HEAD"), &sig, &sig, &msg, &tree, &[])?,
        };
        Ok(oid)
    }

    pub fn status(&self) -> Result<Vec<Change>, Error> {
        let head = self.inner.head()?.peel_to_tree()?;
        let diff = self.inner.diff_tree_to_workdir_with_index(
            Some(&head),
            Some(git2::DiffOptions::new().include_untracked(true)),
        )?;

        let err = || git2::Error::from_str("Invalid delta info");

        let mut changes = Vec::new();
        for delta in diff.deltas() {
            let status = delta.status();
            let change = match &status {
                Delta::Added | Delta::Untracked => Ok(Change::Added(PathBuf::from(
                    delta.new_file().path().ok_or_else(err)?,
                ))),
                Delta::Modified => Ok(Change::Modified(PathBuf::from(
                    delta.new_file().path().ok_or_else(err)?,
                ))),
                Delta::Deleted => Ok(Change::Deleted(PathBuf::from(
                    delta.old_file().path().ok_or_else(err)?,
                ))),
                Delta::Renamed => Ok(Change::Renamed {
                    from: PathBuf::from(delta.old_file().path().ok_or_else(err)?),
                    to: PathBuf::from(delta.new_file().path().ok_or_else(err)?),
                }),
                Delta::Ignored | Delta::Unmodified => Ok(Change::Ignored),
                _ => Err(Error::Git(git2::Error::from_str("Unexpected delta type"))),
            }?;
            changes.push(change);
        }
        Ok(changes)
    }

    pub fn latest_hash(&self) -> Result<Oid, Error> {
        self.inner
            .head()?
            .target()
            .ok_or_else(|| Error::Git(git2::Error::from_str("Failed to get latest hash")))
    }

    /// Commits between HEAD and `since` (exclusive), newest first.
    ///
    /// Returns `Ok(None)` when `since` is not part of this history, so callers
    /// can answer 404 instead of dumping every commit in the repository.
    pub fn commits_after(&self, since: &str) -> Result<Option<Vec<UpdateInfo>>, git2::Error> {
        const MAX_COMMITS: usize = 100;

        let since = git2::Oid::from_str(since.trim())
            .map_err(|_| git2::Error::from_str("invalid commit hash"))?;

        let mut walk = self.inner.revwalk()?;
        walk.push_head()?;
        walk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME)?;

        let mut messages = Vec::new();
        let mut found = false;

        for oid in walk {
            let oid = oid?;
            if oid == since {
                found = true;
                break;
            }
            if messages.len() >= MAX_COMMITS {
                break;
            }
            let commit = self.inner.find_commit(oid)?;
            messages.push(UpdateInfo {
                message: commit.summary().ok().flatten().unwrap_or("").to_string(),
                hash: oid.to_string(),
            });
        }

        Ok(found.then_some(messages))
    }
}

fn init_repo(paths: &SyncraftPaths, config: &Config) -> Result<(), Error> {
    let repo = GitRepository::init(&paths.root())?;
    generate_gitignore(paths, config)?;
    repo.commit("Initialize workspace".into())?;
    log_debug!("Git repository initialised");
    Ok(())
}

/// Generate and write a .gitignore file from `sync` in config.
fn generate_gitignore(paths: &SyncraftPaths, config: &Config) -> Result<(), Error> {
    let mut gitignore = default_gitignore();
    for object in &config.sync {
        mark_in_gitignore(&mut gitignore, &object.source);
        if object.source.is_dir() {
            gitignore.push(format!("!{}/**", object.source.to_string_lossy()));
        }
    }
    std::fs::write(paths.gitignore(), gitignore.join("\n"))?;
    Ok(())
}

fn default_gitignore() -> Vec<String> {
    vec![
        "*".to_string(),
        "!.gitignore".to_string(),
        "!syncraft.toml".to_string(),
    ]
}

/// Recursively add `!path` entries so git tracks the given path.
fn mark_in_gitignore(gitignore: &mut Vec<String>, path: &Path) {
    if let Some(parent) = path.parent()
        && parent != Path::new("")
        && !gitignore.contains(&format!("!{}", parent.to_string_lossy()))
    {
        mark_in_gitignore(gitignore, parent);
    }
    if path.is_dir() {
        gitignore.push(format!("!{}/", path.to_string_lossy()));
    } else {
        gitignore.push(format!("!{}", path.to_string_lossy()));
    }
}

pub struct CommitMsg {
    file_path: PathBuf,
}

const DEFAULT_EDITOR: &str = "vi";
fn get_editor() -> String {
    std::env::var("SYNCRAFT_EDITOR").unwrap_or_else(|_| DEFAULT_EDITOR.to_string())
}

impl CommitMsg {
    fn new(paths: &SyncraftPaths) -> Self {
        Self {
            file_path: paths.commit_msg(),
        }
    }

    fn create_default(&self, changes: &Vec<Change>) -> Result<(), Error> {
        let mut f = fs::File::create(&self.file_path)?;
        writeln!(f, "# Server update message.")?;
        writeln!(f, "# ")?;
        writeln!(f, "# Changes to be committed:")?;
        for change in changes {
            match &change {
                Change::Added(path) => {
                    writeln!(f, "#   {:>8}: {}", "new file", path.to_string_lossy())?
                }
                Change::Deleted(path) => {
                    writeln!(f, "#   {:>8}: {}", "deleted", path.to_string_lossy())?
                }
                Change::Modified(path) => {
                    writeln!(f, "#   {:>8}: {}", "modified", path.to_string_lossy())?
                }
                Change::Renamed { from, to } => writeln!(
                    f,
                    "#   {:>8}: {} -> {}",
                    "renamed",
                    from.to_string_lossy(),
                    to.to_string_lossy()
                )?,
                Change::Ignored => (),
            };
        }
        writeln!(f, "# ")?;
        writeln!(f, "# Please enter your update message under.")?;
        writeln!(f, "# ")?;
        writeln!(f, "# Lines starting with `#` will be ignored.")?;
        writeln!(f, "# An empty message aborts the operation.")?;
        writeln!(f, "# ")?;

        Ok(())
    }

    fn edit(&self, editor: &str) -> Result<ExitStatus, Error> {
        let status = Command::new(editor).arg(&self.file_path).status()?;
        Ok(status)
    }

    fn read(&self) -> Result<Option<String>, Error> {
        let msg_lines: Vec<String> = fs::read_to_string(&self.file_path)?
            .lines()
            .filter_map(|line| {
                if line.starts_with("#") {
                    None
                } else {
                    Some(line.to_string())
                }
            })
            .collect();

        let msg = msg_lines.join("\n").trim().to_string();

        if msg.is_empty() {
            Ok(None)
        } else {
            Ok(Some(msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_repo(name: &str) -> (PathBuf, GitRepository) {
        let root = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let repo = GitRepository::init(&root).unwrap();
        (root, repo)
    }

    #[test]
    fn filter_overrides_are_written_back_without_dropping_comments() {
        let root = std::env::temp_dir().join("syncraft_test_filter_override");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = SyncraftPaths::new(root.clone());
        paths.create_dirs().unwrap();

        let original = r#"# keep this comment
[info]
name = "Test"
id = "test"
vanilla_version = "1.21.1"
loader = "Vanilla"

[network]
host = "127.0.0.1"
port = 3000

# first sync
[[sync]]
source = "mods/"
target = "mods/"
mode = "minimal"

[sync.dir_filters]
# existing rule
ignore = ["old.jar"]

# second sync
[[sync]]
source = "extra/"
target = "extra/"
mode = "minimal"

[yggdrasil]
base_url = "http://localhost/yggdrasil"
skin_domains = []
identity_falsification = false
"#;
        std::fs::write(paths.config_path(), original).unwrap();

        write_filter_overrides(
            &paths,
            &[
                FilterOverride {
                    sync_index: 0,
                    relative: "server-only/keep.jar".into(),
                    sync_to_client: true,
                },
                FilterOverride {
                    sync_index: 1,
                    relative: "drop.jar".into(),
                    sync_to_client: false,
                },
            ],
        )
        .unwrap();

        let text = std::fs::read_to_string(paths.config_path()).unwrap();
        assert!(text.contains("# keep this comment"));
        assert!(text.contains("# first sync"));
        assert!(text.contains("[sync.dir_filters]"));

        let config: Config = toml::from_str(&text).unwrap();
        assert!(text.contains("# existing rule"));
        assert_eq!(config.sync[0].dir_filters.ignore, vec!["old.jar"]);
        assert_eq!(
            config.sync[0].dir_filters.preserve,
            vec!["server-only/keep.jar"]
        );
        assert_eq!(config.sync[1].dir_filters.ignore, vec!["drop.jar"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn commits_after_only_walks_the_requested_range() {
        let (root, repo) = temp_repo("syncraft_test_commits_after");
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        let first = repo.commit("first".into()).unwrap();
        std::fs::write(root.join("b.txt"), b"b").unwrap();
        let second = repo.commit("second".into()).unwrap();

        let updates = repo.commits_after(&first.to_string()).unwrap().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].hash, second.to_string());
        assert_eq!(updates[0].message, "second");

        // Nothing after HEAD.
        assert_eq!(
            repo.commits_after(&second.to_string())
                .unwrap()
                .unwrap()
                .len(),
            0
        );

        // Unknown but well-formed commit → None instead of the whole history.
        assert!(repo.commits_after(&"0".repeat(40)).unwrap().is_none());
        // Malformed hash → error (the HTTP layer answers 404/500).
        assert!(repo.commits_after("not-a-hash").is_err());

        let _ = std::fs::remove_dir_all(root);
    }
}
