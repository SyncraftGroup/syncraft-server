use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};

use crate::{
    config::Config,
    error::Error,
    filter::FileFilters,
    log_debug, log_info, log_warn,
    mod_sync::{self, AnalysisCache, JarCandidate},
    paths::SyncraftPaths,
};
use blake3::Hash;
use futures::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use syncraft_protocol::{FileState, SyncFile, SyncMode};

/// Manifest entries, keyed by the path the file has on the **client**.
/// A sorted map keeps the manifest (and therefore its content hash) stable.
pub type FileMap = BTreeMap<PathBuf, SyncFile>;

/// Download lookup: content hash → every file on this server that provides it.
///
/// There can be several (identical content at different paths); the download
/// handler tries them in order so one deleted copy does not break the others.
pub type HashSourceMap = HashMap<Hash, Vec<PathBuf>>;

struct DirFilterContext {
    filters: Arc<FileFilters>,
    /// File path relative to the sync source directory.
    relative: PathBuf,
}

pub struct FileMeta {
    source: PathBuf,
    target: PathBuf,
    mode: SyncMode,
    /// Filters are only enabled when the sync source is a directory.
    filter: Option<DirFilterContext>,
}

pub fn expand_dir(
    source: &Path,
    target: &Path,
    mode: SyncMode,
    filters: Arc<FileFilters>,
    relative_prefix: &Path,
) -> Result<Vec<FileMeta>, Error> {
    let mut files = Vec::new();

    for entry in source.read_dir()? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        // Do not follow symlinks: they can point outside the workspace and
        // create cycles.
        if file_type.is_symlink() {
            log_debug!("Skipping symlink {}", path.display());
            continue;
        }
        let name = path
            .file_name()
            .ok_or_else(|| Error::Server(format!("Path has no file name: {}", path.display())))?;
        let filter_relative = relative_prefix.join(name);
        if file_type.is_file() {
            let relative = path
                .strip_prefix(source)
                .map_err(|e| Error::Server(e.to_string()))?
                .to_path_buf();
            files.push(FileMeta {
                source: path,
                target: target.join(relative),
                mode,
                filter: Some(DirFilterContext {
                    filters: filters.clone(),
                    relative: filter_relative,
                }),
            });
        } else if file_type.is_dir() {
            let relative = path
                .strip_prefix(source)
                .map_err(|e| Error::Server(e.to_string()))?
                .to_path_buf();
            files.extend(expand_dir(
                &path,
                &target.join(relative),
                mode,
                filters.clone(),
                &filter_relative,
            )?);
        }
    }
    Ok(files)
}

/// Whether `path` is a plain relative client path (`a/b/c`, no `..`, no root).
pub fn is_safe_client_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

fn modified_ns(metadata: &std::fs::Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

/// Hash cache: avoids re-reading unchanged files on every daemon start.
///
/// Keyed by absolute path and invalidated by size or modification time.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct HashCache {
    #[serde(default)]
    entries: HashMap<PathBuf, HashCacheEntry>,
    #[serde(skip)]
    dirty: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct HashCacheEntry {
    size: u64,
    modified_ns: u128,
    /// Hex-encoded blake3 hash.
    hash: String,
}

impl HashCache {
    pub fn load(paths: &SyncraftPaths) -> Self {
        let content = std::fs::read_to_string(paths.hash_cache()).unwrap_or_default();
        serde_json::from_str(&content).unwrap_or_default()
    }

    pub fn save(&mut self, paths: &SyncraftPaths) -> Result<(), Error> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(parent) = paths.hash_cache().parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(paths.hash_cache(), serde_json::to_string(&self)?)?;
        self.dirty = false;
        Ok(())
    }

    fn lookup(&self, path: &Path, size: u64, modified: u128) -> Option<FileState> {
        let entry = self.entries.get(path)?;
        if entry.size != size || entry.modified_ns != modified {
            return None;
        }
        Some(FileState {
            size,
            hash: entry.hash.parse::<blake3::Hash>().ok()?,
        })
    }

    fn remember(&mut self, path: &Path, size: u64, modified: u128, hash: Hash) {
        self.entries.insert(
            path.to_path_buf(),
            HashCacheEntry {
                size,
                modified_ns: modified,
                hash: hash.to_hex().to_string(),
            },
        );
        self.dirty = true;
    }

    /// Drop entries for files that are no longer part of the sync set.
    fn retain_paths(&mut self, keep: &HashSet<PathBuf>) {
        let before = self.entries.len();
        self.entries.retain(|path, _| keep.contains(path));
        if self.entries.len() != before {
            self.dirty = true;
        }
    }
}

fn is_jar(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("jar"))
}

struct Prepared {
    meta: FileMeta,
    size: u64,
    modified_ns: u128,
    state: Option<FileState>,
}

/// Build the manifest and the download lookup for the given configuration.
///
/// `Config::sync` paths are relative to the server root, so they are resolved
/// explicitly instead of relying on the process working directory.
pub async fn file_mapping(
    config: &Config,
    paths: &SyncraftPaths,
    hash_cache: &mut HashCache,
) -> Result<(FileMap, HashSourceMap), Error> {
    let mut filelist = Vec::new();
    let mut any_mod_filter = false;

    for object in &config.sync {
        let source = paths.resolve(&object.source);
        let target = &object.target;
        if source.is_file() {
            let target_is_dir = object
                .target_is_dir
                .unwrap_or_else(|| target.is_dir() || target.extension().is_none());
            let target_path = if target_is_dir {
                target.join(source.file_name().ok_or_else(|| {
                    Error::Server(format!("Source has no file name: {}", source.display()))
                })?)
            } else {
                target.clone()
            };
            filelist.push(FileMeta {
                source: source.clone(),
                target: target_path,
                mode: object.mode,
                // `dir_filters` only apply when the source is a directory.
                filter: None,
            });
        } else if source.is_dir() {
            let filters = Arc::new(FileFilters::new(&object.dir_filters));
            any_mod_filter |= filters.mod_filter();
            filelist.extend(expand_dir(
                &source,
                target,
                object.mode,
                filters,
                Path::new(""),
            )?);
        } else {
            log_info!("Sync source not found: {}", source.display());
        }
    }

    // 1. Stat everything and reuse cached hashes when size and mtime match.
    let mut prepared = Vec::with_capacity(filelist.len());
    for meta in filelist {
        let metadata = match tokio::fs::metadata(&meta.source).await {
            Ok(metadata) => metadata,
            Err(e) => {
                log_warn!("Skipping {}: {e}", meta.source.display());
                continue;
            }
        };
        let size = metadata.len();
        let modified = modified_ns(&metadata);
        let state = hash_cache.lookup(&meta.source, size, modified);
        prepared.push(Prepared {
            meta,
            size,
            modified_ns: modified,
            state,
        });
    }

    // 2. Hash the cache misses concurrently.
    let mut futures = FuturesUnordered::new();
    for (index, item) in prepared.iter().enumerate() {
        if item.state.is_none() {
            let path = item.meta.source.clone();
            futures.push(async move { (index, FileState::hash(&path).await) });
        }
    }
    while let Some((index, result)) = futures.next().await {
        let hash = result?;
        let item = &mut prepared[index];
        item.state = Some(FileState {
            size: item.size,
            hash,
        });
        hash_cache.remember(&item.meta.source, item.size, item.modified_ns, hash);
    }

    // 3. Analyze all jars and decide which ones clients need. The whole sync
    //    set participates so required libraries can be promoted by the
    //    dependency tree, even when they live in another sync entry.
    let mut analysis_cache = AnalysisCache::load(paths);
    let mut candidate_for_item: Vec<Option<usize>> = vec![None; prepared.len()];
    let mut mod_hashes = HashSet::new();
    let mut outcomes = Vec::new();

    if any_mod_filter {
        let mut candidates = Vec::new();
        for (item_index, item) in prepared.iter().enumerate() {
            if !is_jar(&item.meta.source) {
                continue;
            }
            let state = item.state.as_ref().expect("hashed in step 2");
            let hash = state.hash.to_hex().to_string();
            mod_hashes.insert(hash.clone());

            let (relative, auto, explicit_preserve, explicit_ignore) =
                match item.meta.filter.as_ref() {
                    Some(filter) => {
                        let preserve = filter.filters.preserve(&filter.relative);
                        let ignore = filter.filters.ignore(&filter.relative);
                        (
                            filter.relative.clone(),
                            filter.filters.mod_filter() && !preserve && !ignore,
                            preserve,
                            ignore,
                        )
                    }
                    None => (
                        item.meta
                            .source
                            .file_name()
                            .map(PathBuf::from)
                            .unwrap_or_default(),
                        false,
                        false,
                        false,
                    ),
                };

            candidate_for_item[item_index] = Some(candidates.len());
            candidates.push(JarCandidate {
                sync_index: 0,
                path: item.meta.source.clone(),
                relative,
                hash,
                auto,
                explicit_preserve,
                explicit_ignore,
            });
        }

        let (result, cache) = tokio::task::spawn_blocking(move || {
            let mut cache = analysis_cache;
            let result =
                mod_sync::decide_jars(&mut cache, &candidates).map_err(|error| error.to_string());
            (result, cache)
        })
        .await
        .map_err(|error| Error::Server(format!("mod analysis task failed: {error}")))?;
        analysis_cache = cache;
        outcomes = result.map_err(Error::Server)?;
    }

    let pending_review = outcomes
        .iter()
        .filter(|outcome| outcome.review.is_some())
        .count();
    if pending_review > 0 {
        log_info!(
            "{pending_review} mod(s) need review and stay out of the manifest until `syncraft publish` records a decision"
        );
    }

    // 4. Apply each sync entry's `[sync.dir_filters]` rules
    //    (preserve > ignore > automatic mod filter) and build the maps.
    let mut files = FileMap::new();
    let mut sources = HashSourceMap::new();
    let mut hashed_sources = HashSet::with_capacity(prepared.len());

    for (item_index, item) in prepared.into_iter().enumerate() {
        let state = item.state.expect("all states are filled in step 2");
        // Keep the hash-cache entry even when a filter excludes the file: the
        // cache is about staleness, not about what is published.
        hashed_sources.insert(item.meta.source.clone());

        let keep = if let Some(filter) = item.meta.filter.as_ref() {
            if filter.filters.preserve(&filter.relative) {
                true
            } else if filter.filters.ignore(&filter.relative) {
                log_debug!(
                    "Excluding ignored path {} ({})",
                    filter.relative.display(),
                    item.meta.source.display()
                );
                false
            } else if let Some(candidate_index) = candidate_for_item[item_index] {
                let outcome = &outcomes[candidate_index];
                if outcome.dependency_forced {
                    log_debug!(
                        "Including dependency {} (required by a synced mod)",
                        item.meta.source.display()
                    );
                }
                if !outcome.sync {
                    log_debug!(
                        "Excluding mod {} (recommendation: {}; {})",
                        item.meta.source.display(),
                        mod_sync::recommendation_label(outcome.recommendation),
                        outcome
                            .review
                            .map(|reason| reason.label())
                            .unwrap_or("auto")
                    );
                }
                outcome.sync
            } else {
                true
            }
        } else {
            true
        };

        if !keep {
            continue;
        }

        sources
            .entry(state.hash)
            .or_default()
            .push(item.meta.source);
        files.insert(
            item.meta.target,
            SyncFile {
                state: Some(state),
                mode: item.meta.mode,
            },
        );
    }

    // 5. Explicit "must not exist on the client" entries. These do not need a
    //    matching file on the server.
    for path in &config.forbid {
        if !is_safe_client_path(path) {
            log_warn!("Ignoring unsafe forbid path: {}", path.display());
            continue;
        }
        files.insert(
            path.clone(),
            SyncFile {
                state: None,
                mode: SyncMode::Forbidden,
            },
        );
    }

    if any_mod_filter {
        analysis_cache.retain(&mod_hashes);
        analysis_cache.save(paths)?;
    }
    hash_cache.retain_paths(&hashed_sources);
    hash_cache.save(paths)?;

    Ok((files, sources))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, SyncObject};
    use mod_type::{
        Confidence, EnvReport, Functionality, Install, Loadability, ModInfo, ModRole,
        SideRelevance, SideStatus,
    };

    fn test_mod_info(
        modid: &str,
        role: ModRole,
        load: Loadability,
        functional: Functionality,
        install: Install,
        confidence: Confidence,
    ) -> ModInfo {
        let client = EnvReport {
            load,
            functional,
            install,
            confidence,
            relevance: SideRelevance::Active,
            selective: false,
            evidence: Vec::new(),
        };
        let dedicated = EnvReport {
            load: Loadability::Yes,
            functional: Functionality::Full,
            install: Install::Required,
            confidence: Confidence::High,
            relevance: SideRelevance::Active,
            selective: false,
            evidence: Vec::new(),
        };
        ModInfo {
            source: format!("{modid}.jar"),
            modid: Some(modid.to_string()),
            modids: vec![modid.to_string()],
            role,
            loaders: Vec::new(),
            pack: None,
            class_count: 1,
            dependencies: Vec::new(),
            dependents: Vec::new(),
            client_env: client.clone(),
            logical_server: client.clone(),
            dedicated_server: dedicated,
            client: SideStatus::Required,
            server: SideStatus::Required,
            nested: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[tokio::test]
    async fn file_mapping_resolves_sources_against_root() {
        let root = temp_root("syncraft_test_file_mapping");
        std::fs::create_dir_all(root.join("server_files")).unwrap();
        std::fs::write(root.join("server_files/ops.json"), b"[]").unwrap();

        let paths = SyncraftPaths::new(root.clone());
        paths.create_dirs().unwrap();

        let config = Config {
            sync: vec![SyncObject {
                source: "server_files/ops.json".into(),
                target: "ops.json".into(),
                mode: SyncMode::Strict,
                dir_filters: Default::default(),
                target_is_dir: None,
            }],
            ..Default::default()
        };

        let mut cache = HashCache::default();
        let (files, sources) = file_mapping(&config, &paths, &mut cache).await.unwrap();

        // Manifest keys are client paths, downloads are served from sources.
        let entry = files
            .get(Path::new("ops.json"))
            .expect("manifest keyed by client path");
        let state = entry.state.as_ref().unwrap();
        assert_eq!(
            sources.get(&state.hash),
            Some(&vec![root.join("server_files/ops.json")])
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn mod_filter_is_keyed_by_content() {
        let root = temp_root("syncraft_test_mod_filter");
        let paths = SyncraftPaths::new(root.clone());
        paths.create_dirs().unwrap();
        std::fs::create_dir_all(root.join("mods")).unwrap();

        let client_only = root.join("mods/client-only.jar");
        let common = root.join("mods/common.jar");
        std::fs::write(&client_only, b"client-only").unwrap();
        std::fs::write(&common, b"common").unwrap();

        let ignored_hash = blake3::hash(b"client-only").to_hex().to_string();
        let common_hash = blake3::hash(b"common").to_hex().to_string();
        let mut analysis = AnalysisCache::default();
        analysis.insert_for_test(
            ignored_hash,
            test_mod_info(
                "client-only",
                ModRole::Mod,
                Loadability::No,
                Functionality::None,
                Install::Unsupported,
                Confidence::High,
            ),
        );
        analysis.insert_for_test(
            common_hash,
            test_mod_info(
                "common",
                ModRole::Mod,
                Loadability::Yes,
                Functionality::Full,
                Install::Required,
                Confidence::High,
            ),
        );
        analysis.save(&paths).unwrap();

        let config = Config {
            sync: vec![SyncObject {
                source: "mods".into(),
                target: "mods".into(),
                mode: SyncMode::Strict,
                dir_filters: crate::config::FiltersConfig {
                    mod_filter: true,
                    ignore: Vec::new(),
                    preserve: Vec::new(),
                },
                target_is_dir: None,
            }],
            ..Default::default()
        };

        let mut cache = HashCache::default();
        let (files, _) = file_mapping(&config, &paths, &mut cache).await.unwrap();

        assert!(!files.contains_key(Path::new("mods/client-only.jar")));
        assert!(files.contains_key(Path::new("mods/common.jar")));
        // Analysis is cached by content, not by path.
        assert!(paths.mod_type_cache().exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn dependency_tree_keeps_required_libraries_only() {
        use mod_type::{DependencyKind, DependencySide, ModDependency};

        let root = temp_root("syncraft_test_mod_dependencies");
        let paths = SyncraftPaths::new(root.clone());
        paths.create_dirs().unwrap();
        std::fs::create_dir_all(root.join("mods")).unwrap();

        let app = root.join("mods/app.jar");
        let library = root.join("mods/library.jar");
        let unused = root.join("mods/unused.jar");
        std::fs::write(&app, b"app").unwrap();
        std::fs::write(&library, b"library").unwrap();
        std::fs::write(&unused, b"unused").unwrap();

        let app_hash = blake3::hash(b"app").to_hex().to_string();
        let library_hash = blake3::hash(b"library").to_hex().to_string();
        let unused_hash = blake3::hash(b"unused").to_hex().to_string();

        let mut app_info = test_mod_info(
            "app",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::Full,
            Install::Required,
            Confidence::High,
        );
        app_info.dependencies = vec![ModDependency {
            modid: "library".into(),
            kind: DependencyKind::Required,
            side: DependencySide::Both,
            version: None,
            resolved: None,
        }];

        let mut analysis = AnalysisCache::default();
        analysis.insert_for_test(app_hash, app_info);
        analysis.insert_for_test(
            library_hash,
            test_mod_info(
                "library",
                ModRole::Library,
                Loadability::Yes,
                Functionality::None,
                Install::Optional,
                Confidence::Low,
            ),
        );
        analysis.insert_for_test(
            unused_hash,
            test_mod_info(
                "unused",
                ModRole::Library,
                Loadability::Yes,
                Functionality::None,
                Install::Optional,
                Confidence::Low,
            ),
        );
        analysis.save(&paths).unwrap();

        let config = Config {
            sync: vec![SyncObject {
                source: "mods".into(),
                target: "mods".into(),
                mode: SyncMode::Strict,
                dir_filters: crate::config::FiltersConfig {
                    mod_filter: true,
                    ignore: Vec::new(),
                    preserve: Vec::new(),
                },
                target_is_dir: None,
            }],
            ..Default::default()
        };

        let mut cache = HashCache::default();
        let (files, _) = file_mapping(&config, &paths, &mut cache).await.unwrap();

        assert!(files.contains_key(Path::new("mods/app.jar")));
        assert!(files.contains_key(Path::new("mods/library.jar")));
        assert!(!files.contains_key(Path::new("mods/unused.jar")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn preserve_overrides_ignore_and_duplicate_names_are_distinct() {
        let root = temp_root("syncraft_test_filter_precedence");
        let paths = SyncraftPaths::new(root.clone());
        paths.create_dirs().unwrap();
        std::fs::create_dir_all(root.join("mods/a")).unwrap();
        std::fs::create_dir_all(root.join("mods/b")).unwrap();

        std::fs::write(root.join("mods/a/duplicate.jar"), b"a").unwrap();
        std::fs::write(root.join("mods/b/duplicate.jar"), b"b").unwrap();
        std::fs::write(root.join("mods/server-only.jar"), b"server").unwrap();
        std::fs::write(root.join("mods/keep.jar"), b"keep").unwrap();

        let config = Config {
            sync: vec![SyncObject {
                source: "mods".into(),
                target: "mods".into(),
                mode: SyncMode::Strict,
                dir_filters: crate::config::FiltersConfig {
                    mod_filter: false,
                    ignore: vec!["duplicate.jar".into(), "server-only.jar".into()],
                    preserve: vec!["a/duplicate.jar".into(), "server-only.jar".into()],
                },
                target_is_dir: None,
            }],
            ..Default::default()
        };

        let mut cache = HashCache::default();
        let (files, _) = file_mapping(&config, &paths, &mut cache).await.unwrap();

        // A plain name matches every file with that name; a path selects one.
        assert!(files.contains_key(Path::new("mods/a/duplicate.jar")));
        assert!(!files.contains_key(Path::new("mods/b/duplicate.jar")));
        // preserve wins over ignore.
        assert!(files.contains_key(Path::new("mods/server-only.jar")));
        // No rule: kept by default.
        assert!(files.contains_key(Path::new("mods/keep.jar")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn preserve_reincludes_one_file_from_an_ignored_directory() {
        let root = temp_root("syncraft_test_filter_directory");
        let paths = SyncraftPaths::new(root.clone());
        paths.create_dirs().unwrap();
        std::fs::create_dir_all(root.join("mods/server-only/nested")).unwrap();
        std::fs::write(root.join("mods/server-only/drop.jar"), b"drop").unwrap();
        std::fs::write(root.join("mods/server-only/keep.jar"), b"keep").unwrap();
        std::fs::write(root.join("mods/server-only/nested/also-drop.jar"), b"drop").unwrap();

        let config = Config {
            sync: vec![SyncObject {
                source: "mods".into(),
                target: "mods".into(),
                mode: SyncMode::Strict,
                dir_filters: crate::config::FiltersConfig {
                    mod_filter: false,
                    ignore: vec!["server-only".into()],
                    preserve: vec!["server-only/keep.jar".into()],
                },
                target_is_dir: None,
            }],
            ..Default::default()
        };

        let mut cache = HashCache::default();
        let (files, _) = file_mapping(&config, &paths, &mut cache).await.unwrap();

        assert!(!files.contains_key(Path::new("mods/server-only/drop.jar")));
        assert!(!files.contains_key(Path::new("mods/server-only/nested/also-drop.jar")));
        assert!(files.contains_key(Path::new("mods/server-only/keep.jar")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn dir_filters_are_ignored_for_single_file_sources() {
        let root = temp_root("syncraft_test_filter_file_source");
        let paths = SyncraftPaths::new(root.clone());
        paths.create_dirs().unwrap();
        std::fs::create_dir_all(root.join("mods")).unwrap();
        std::fs::write(root.join("mods/server-only.jar"), b"server").unwrap();

        let config = Config {
            sync: vec![SyncObject {
                source: "mods/server-only.jar".into(),
                target: "mods/server-only.jar".into(),
                mode: SyncMode::Strict,
                dir_filters: crate::config::FiltersConfig {
                    mod_filter: true,
                    ignore: vec!["server-only.jar".into()],
                    preserve: Vec::new(),
                },
                target_is_dir: None,
            }],
            ..Default::default()
        };

        let mut cache = HashCache::default();
        let (files, _) = file_mapping(&config, &paths, &mut cache).await.unwrap();

        // `dir_filters` only apply to directory sources.
        assert!(files.contains_key(Path::new("mods/server-only.jar")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn filters_are_scoped_to_their_sync_entry() {
        let root = temp_root("syncraft_test_filter_scope");
        let paths = SyncraftPaths::new(root.clone());
        paths.create_dirs().unwrap();
        std::fs::create_dir_all(root.join("mods-a")).unwrap();
        std::fs::create_dir_all(root.join("mods-b")).unwrap();
        std::fs::write(root.join("mods-a/same.jar"), b"a").unwrap();
        std::fs::write(root.join("mods-b/same.jar"), b"b").unwrap();

        let config = Config {
            sync: vec![
                SyncObject {
                    source: "mods-a".into(),
                    target: "mods/a".into(),
                    mode: SyncMode::Strict,
                    dir_filters: crate::config::FiltersConfig {
                        mod_filter: false,
                        ignore: vec!["same.jar".into()],
                        preserve: Vec::new(),
                    },
                    target_is_dir: None,
                },
                SyncObject {
                    source: "mods-b".into(),
                    target: "mods/b".into(),
                    mode: SyncMode::Strict,
                    dir_filters: Default::default(),
                    target_is_dir: None,
                },
            ],
            ..Default::default()
        };

        let mut cache = HashCache::default();
        let (files, _) = file_mapping(&config, &paths, &mut cache).await.unwrap();

        assert!(!files.contains_key(Path::new("mods/a/same.jar")));
        assert!(files.contains_key(Path::new("mods/b/same.jar")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn forbid_entries_do_not_need_a_server_file() {
        let root = temp_root("syncraft_test_forbid");
        let paths = SyncraftPaths::new(root.clone());
        paths.create_dirs().unwrap();

        let config = Config {
            forbid: vec!["mods/never-here.jar".into()],
            ..Default::default()
        };

        let mut cache = HashCache::default();
        let (files, _) = file_mapping(&config, &paths, &mut cache).await.unwrap();

        let entry = files.get(Path::new("mods/never-here.jar")).unwrap();
        assert_eq!(entry.mode, SyncMode::Forbidden);
        assert!(entry.state.is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn hash_cache_reuses_unchanged_entries() {
        let root = temp_root("syncraft_test_hash_cache");
        std::fs::create_dir_all(root.join("files")).unwrap();
        std::fs::write(root.join("files/a.txt"), b"hello").unwrap();

        let paths = SyncraftPaths::new(root.clone());
        paths.create_dirs().unwrap();

        let config = Config {
            sync: vec![SyncObject {
                source: "files/a.txt".into(),
                target: "a.txt".into(),
                mode: SyncMode::Strict,
                dir_filters: Default::default(),
                target_is_dir: None,
            }],
            ..Default::default()
        };

        let mut cache = HashCache::default();
        let (files, _) = file_mapping(&config, &paths, &mut cache).await.unwrap();
        let expected = files
            .get(Path::new("a.txt"))
            .unwrap()
            .state
            .as_ref()
            .unwrap()
            .hash;

        let source = root.join("files/a.txt");
        let metadata = std::fs::metadata(&source).unwrap();
        let modified = modified_ns(&metadata);

        // Same size and mtime: the cached hash is reused.
        assert_eq!(
            cache
                .lookup(&source, metadata.len(), modified)
                .map(|s| s.hash),
            Some(expected)
        );
        // Different mtime: the entry is considered stale.
        assert_eq!(cache.lookup(&source, metadata.len(), modified + 1), None);
        // The cache is persisted next to the workspace.
        assert!(paths.hash_cache().exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
