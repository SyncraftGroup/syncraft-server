//! Mod-to-client sync decisions and dependency resolution.
//!
//! One decision function is shared by the daemon (which builds manifests) and
//! by `git publish` (which reviews low-confidence mods). The dedicated server
//! side is deliberately not part of the verdict: a jar installed on the server
//! is assumed to be usable there, so only the client side matters.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use mod_type::{
    Confidence, DependencyKind, DependencySide, Functionality, Install, Loadability, ModInfo,
    ModRole, SideRelevance,
};

use crate::error::Error;
use crate::paths::SyncraftPaths;
use crate::{log_debug, log_warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModVerdict {
    Sync,
    Skip,
}

impl ModVerdict {
    pub fn wants_sync(self) -> bool {
        matches!(self, Self::Sync)
    }
}

pub fn recommendation_label(verdict: Option<ModVerdict>) -> &'static str {
    match verdict {
        Some(ModVerdict::Sync) => "sync",
        Some(ModVerdict::Skip) => "ignore",
        None => "unknown",
    }
}

pub fn confidence_label(confidence: Confidence) -> &'static str {
    match confidence {
        Confidence::High => "high",
        Confidence::Medium => "medium",
        Confidence::Low => "low",
        Confidence::Unknown => "unknown",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewReason {
    LowConfidence,
    UnknownInstall,
    UnknownAxes,
    Contradiction,
    NoEntrypoint,
    Coremod,
    AmbiguousPack,
    UnresolvedLibrary,
    AnalysisFailed,
}

impl ReviewReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::LowConfidence => "low_confidence",
            Self::UnknownInstall => "unknown_install",
            Self::UnknownAxes => "unknown_axes",
            Self::Contradiction => "contradiction",
            Self::NoEntrypoint => "no_entrypoint",
            Self::Coremod => "coremod",
            Self::AmbiguousPack => "ambiguous_pack",
            Self::UnresolvedLibrary => "unresolved_library",
            Self::AnalysisFailed => "analysis_failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModDecision {
    /// `None` means mod-type has no trustworthy recommendation.
    pub verdict: Option<ModVerdict>,
    pub review: Option<ReviewReason>,
}

/// Base recommendation for a jar. `None` means the evidence is not decisive
/// and the mod must go through review instead of receiving a default action.
/// The dependency tree can still promote required libraries afterwards.
pub fn recommend(info: &ModInfo) -> Option<ModVerdict> {
    let client = &info.client_env;

    // Pack-like archives need the detailed layout to tell a pure data pack
    // from a mixed resource+data pack. Missing details are ambiguous.
    if matches!(info.role, ModRole::ResourcePack | ModRole::DataPack) {
        return match info.pack {
            Some(pack) if pack.has_assets => Some(ModVerdict::Sync),
            Some(pack) if pack.has_data => Some(ModVerdict::Skip),
            _ => None,
        };
    }

    if client.install == Install::Unsupported {
        return Some(ModVerdict::Skip);
    }
    if client.install == Install::Required {
        return Some(ModVerdict::Sync);
    }

    // From here on the install axis is Optional or Unknown. Unknown axes are
    // never guessed: they go to review.
    if client.install == Install::Unknown
        || client.load == Loadability::Unknown
        || client.functional == Functionality::Unknown
    {
        return None;
    }

    if client.load == Loadability::No {
        return Some(ModVerdict::Skip);
    }
    if matches!(
        client.functional,
        Functionality::Full | Functionality::Partial
    ) {
        return Some(ModVerdict::Sync);
    }
    if info.role == ModRole::Library {
        // A library with no resolvable mod id cannot participate in the
        // dependency tree; leave the decision to review.
        return if info.modid.is_none() {
            None
        } else {
            Some(ModVerdict::Skip)
        };
    }
    if info.role == ModRole::Unknown {
        return None;
    }
    if client.install == Install::Optional {
        return Some(ModVerdict::Skip);
    }

    None
}

/// Whether the operator should confirm the recommendation.
pub fn review_reason(info: &ModInfo) -> Option<ReviewReason> {
    let client = &info.client_env;

    if is_contradictory(info) {
        return Some(ReviewReason::Contradiction);
    }
    if matches!(info.role, ModRole::ResourcePack | ModRole::DataPack) {
        return if info
            .pack
            .is_some_and(|pack| pack.has_assets || pack.has_data)
        {
            None
        } else {
            Some(ReviewReason::AmbiguousPack)
        };
    }
    if client.install == Install::Unknown {
        return Some(ReviewReason::UnknownInstall);
    }
    if client.load == Loadability::Unknown || client.functional == Functionality::Unknown {
        return Some(ReviewReason::UnknownAxes);
    }

    // Library confidence is structurally low: there is no entrypoint to
    // analyze. Do not ask about every library jar.
    if info.role == ModRole::Library {
        return if info.modid.is_none() {
            Some(ReviewReason::UnresolvedLibrary)
        } else {
            None
        };
    }
    if info.role == ModRole::Unknown {
        return Some(ReviewReason::NoEntrypoint);
    }

    if matches!(client.confidence, Confidence::Low | Confidence::Unknown) {
        return Some(ReviewReason::LowConfidence);
    }
    if info.role == ModRole::Coremod {
        return Some(ReviewReason::Coremod);
    }
    if matches!(
        client.relevance,
        SideRelevance::Unknown | SideRelevance::NoEntrypoint
    ) {
        return Some(ReviewReason::NoEntrypoint);
    }
    None
}

pub fn decide(info: &ModInfo) -> ModDecision {
    ModDecision {
        verdict: recommend(info),
        review: review_reason(info),
    }
}

fn is_contradictory(info: &ModInfo) -> bool {
    let client = &info.client_env;
    (client.install == Install::Required && client.load == Loadability::No)
        || (client.load == Loadability::No && client.functional != Functionality::None)
        || (client.install == Install::Unsupported
            && matches!(
                client.functional,
                Functionality::Full | Functionality::Partial
            )
            && client.relevance == SideRelevance::Active)
        || (client.relevance == SideRelevance::CrashRisk && client.install != Install::Unsupported)
}

/// One jar that participates in the sync plan.
#[derive(Debug, Clone)]
pub struct JarCandidate {
    /// Index into `Config::sync`, used when writing review overrides back.
    pub sync_index: usize,
    pub path: PathBuf,
    /// Path relative to the sync source directory (or the file name).
    pub relative: PathBuf,
    /// Content hash as hex.
    pub hash: String,
    /// Automatic mod filtering controls this file.
    pub auto: bool,
    pub explicit_preserve: bool,
    pub explicit_ignore: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CandidateFlags {
    pub auto: bool,
    pub explicit_preserve: bool,
    pub explicit_ignore: bool,
}

#[derive(Debug, Clone)]
pub struct JarOutcome {
    /// Final manifest decision after dependency resolution.
    pub sync: bool,
    /// Review request for an automatic (non-explicit) decision.
    pub review: Option<ReviewReason>,
    /// Base mod-type recommendation before dependency resolution. `None`
    /// means mod-type has no trustworthy recommendation.
    pub recommendation: Option<ModVerdict>,
    /// `true` when a dependency forced this jar to sync.
    pub dependency_forced: bool,
    pub info: Option<ModInfo>,
}

/// Analyze missing jars, then decide the whole set together so dependencies
/// can promote libraries that are absent from the client.
pub fn decide_jars(
    cache: &mut AnalysisCache,
    candidates: &[JarCandidate],
) -> Result<Vec<JarOutcome>, Error> {
    let mut infos = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if let Some(info) = cache.get(&candidate.hash) {
            infos.push(Some(info.clone()));
            continue;
        }

        match mod_type::analyze_mod_jar(&candidate.path) {
            Ok(info) => {
                cache.insert(candidate.hash.clone(), info.clone());
                infos.push(Some(info));
            }
            Err(error) => {
                log_warn!(
                    "Mod analysis failed for {}, syncing it by default: {error}",
                    candidate.path.display()
                );
                infos.push(None);
            }
        }
    }

    let flags: Vec<CandidateFlags> = candidates
        .iter()
        .map(|candidate| CandidateFlags {
            auto: candidate.auto,
            explicit_preserve: candidate.explicit_preserve,
            explicit_ignore: candidate.explicit_ignore,
        })
        .collect();
    Ok(decide_loaded(&infos, &flags))
}

fn decide_loaded(infos: &[Option<ModInfo>], flags: &[CandidateFlags]) -> Vec<JarOutcome> {
    let mut recommendations = Vec::with_capacity(infos.len());
    let mut reviews = Vec::with_capacity(infos.len());
    let mut sync = Vec::with_capacity(infos.len());

    for (index, info) in infos.iter().enumerate() {
        let flags = flags[index];
        let decision = info.as_ref().map(decide).unwrap_or(ModDecision {
            verdict: None,
            review: Some(ReviewReason::AnalysisFailed),
        });
        let review = if flags.explicit_preserve || flags.explicit_ignore || !flags.auto {
            None
        } else {
            decision.review
        };
        let wanted = if flags.explicit_ignore {
            false
        } else if flags.explicit_preserve || !flags.auto {
            true
        } else if decision.review.is_some() {
            // Any uncertain auto decision is withheld until publish records an
            // explicit preserve/ignore rule.
            false
        } else {
            decision.verdict.is_some_and(ModVerdict::wants_sync)
        };
        recommendations.push(decision.verdict);
        reviews.push(review);
        sync.push(wanted);
    }

    // modid -> jars. Every id declared by metadata, annotations or nested
    // jars is registered, normalized so `fabric-api-base` and
    // `fabric_api_base` resolve to the same dependency.
    let mut by_modid: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, info) in infos.iter().enumerate() {
        let Some(info) = info else {
            continue;
        };
        let mut ids: Vec<String> = info.modids.clone();
        if let Some(modid) = &info.modid {
            ids.push(modid.clone());
        }
        for nested in &info.nested {
            if let Some(modid) = &nested.modid {
                ids.push(modid.clone());
            }
        }
        for id in ids {
            let id = normalize_modid(&id);
            let targets = by_modid.entry(id).or_default();
            if !targets.contains(&index) {
                targets.push(index);
            }
        }
    }
    for (modid, indices) in &by_modid {
        if indices.len() <= 1 {
            continue;
        }
        let direct = indices
            .iter()
            .filter(|&&index| {
                infos[index]
                    .as_ref()
                    .and_then(|info| info.modid.as_deref())
                    .is_some_and(|primary| normalize_modid(primary) == *modid)
            })
            .count();
        if direct > 1 {
            log_warn!(
                "Duplicate mod id '{modid}' is provided by {direct} jars; dependency resolution uses one provider"
            );
        } else {
            log_debug!(
                "Mod id '{modid}' is also bundled inside {} other jar(s); dependency resolution treats them as providers",
                indices.len() - 1
            );
        }
    }

    let mut dependency_forced = vec![false; infos.len()];
    let mut queue: VecDeque<usize> = sync
        .iter()
        .enumerate()
        .filter_map(|(index, &wanted)| wanted.then_some(index))
        .collect();
    let mut warned = HashSet::new();

    while let Some(index) = queue.pop_front() {
        let Some(info) = &infos[index] else {
            continue;
        };

        for dependency in client_dependencies(info) {
            let required = dependency.kind == DependencyKind::Required;
            let modid = normalize_modid(&dependency.modid);
            let Some(targets) = by_modid.get(&modid) else {
                if required && warned.insert(format!("missing:{modid}")) {
                    log_warn!(
                        "Mod '{}' requires '{}', which is not part of the sync set",
                        info.modid.as_deref().unwrap_or(&info.source),
                        dependency.modid
                    );
                }
                continue;
            };

            let candidates: Vec<usize> = targets
                .iter()
                .copied()
                .filter(|&target| !flags[target].explicit_ignore)
                .collect();
            if candidates.is_empty() {
                if required && warned.insert(format!("ignored:{modid}")) {
                    log_warn!(
                        "Mod '{}' requires '{}', but it is explicitly ignored",
                        info.modid.as_deref().unwrap_or(&info.source),
                        dependency.modid
                    );
                }
                continue;
            }
            // If any provider is already synced, the dependency is satisfied.
            if candidates.iter().any(|&target| sync[target]) {
                continue;
            }

            // Prefer a jar whose primary id is the dependency, then a library,
            // then the first deterministic provider. Never force every jar
            // that happens to bundle the same id.
            let target = candidates
                .iter()
                .copied()
                .find(|&target| {
                    infos[target]
                        .as_ref()
                        .and_then(|info| info.modid.as_deref())
                        .is_some_and(|primary| normalize_modid(primary) == modid)
                })
                .or_else(|| {
                    candidates.iter().copied().find(|&target| {
                        infos[target]
                            .as_ref()
                            .is_some_and(|info| info.role == ModRole::Library)
                    })
                })
                .unwrap_or(candidates[0]);

            // Optional dependencies only pull in libraries: they are safe to
            // add and can enable optional client features. A normal mod is
            // only forced by a required dependency.
            let optional_library = !required
                && infos[target].as_ref().is_some_and(|target| {
                    target.role == ModRole::Library
                        && target.client_env.install != Install::Unsupported
                        && recommend(target).is_some()
                });
            if required || optional_library {
                sync[target] = true;
                dependency_forced[target] = true;
                queue.push_back(target);
            }
        }
    }

    (0..infos.len())
        .map(|index| JarOutcome {
            sync: sync[index],
            review: if dependency_forced[index] {
                None
            } else {
                reviews[index]
            },
            recommendation: recommendations[index],
            dependency_forced: dependency_forced[index],
            info: infos[index].clone(),
        })
        .collect()
}

fn normalize_modid(modid: &str) -> String {
    modid.trim().to_ascii_lowercase().replace('-', "_")
}

fn client_dependencies(info: &ModInfo) -> impl Iterator<Item = &mod_type::ModDependency> {
    info.dependencies
        .iter()
        .chain(
            info.nested
                .iter()
                .flat_map(|nested| nested.dependencies.iter()),
        )
        .filter(|dependency| {
            dependency.kind != DependencyKind::Incompatible
                && matches!(
                    dependency.side,
                    DependencySide::Client | DependencySide::Both
                )
        })
}

/// Cache of raw `ModInfo` results, keyed by jar content hash.
///
/// Raw analysis is cached instead of the final verdict so policy changes and
/// dependency changes are re-evaluated without re-reading every jar. The cache
/// is disposable state, not a compatibility surface.
#[derive(Debug, Default)]
pub struct AnalysisCache {
    entries: HashMap<String, ModInfo>,
    dirty: bool,
}

impl AnalysisCache {
    pub fn load(paths: &SyncraftPaths) -> Self {
        let content = std::fs::read_to_string(paths.mod_type_cache()).unwrap_or_default();
        let entries =
            serde_json::from_str::<HashMap<String, ModInfo>>(&content).unwrap_or_default();
        Self {
            entries,
            dirty: false,
        }
    }

    pub fn save(&mut self, paths: &SyncraftPaths) -> Result<(), Error> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(parent) = paths.mod_type_cache().parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(
            paths.mod_type_cache(),
            serde_json::to_string_pretty(&self.entries)?,
        )?;
        self.dirty = false;
        Ok(())
    }

    pub fn retain(&mut self, hashes: &HashSet<String>) {
        let before = self.entries.len();
        self.entries.retain(|hash, _| hashes.contains(hash));
        if self.entries.len() != before {
            self.dirty = true;
        }
    }

    fn get(&self, hash: &str) -> Option<&ModInfo> {
        self.entries.get(hash)
    }

    fn insert(&mut self, hash: String, info: ModInfo) {
        self.entries.insert(hash, info);
        self.dirty = true;
    }

    #[cfg(test)]
    pub fn insert_for_test(&mut self, hash: String, info: ModInfo) {
        self.insert(hash, info);
    }
}

pub fn hash_file(path: &Path) -> Result<String, Error> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mod_type::{
        Confidence, DependencySide, EnvReport, Evidence, Functionality, Install, Loadability,
        ModDependency, ModLoader, ModRole, PackInfo, SideRelevance, SideStatus,
    };

    fn info(
        modid: &str,
        role: ModRole,
        load: Loadability,
        functional: Functionality,
        install: Install,
        confidence: Confidence,
    ) -> ModInfo {
        let report = EnvReport {
            load,
            functional,
            install,
            confidence,
            relevance: SideRelevance::Active,
            selective: false,
            evidence: vec![Evidence::new("test", "test")],
        };
        ModInfo {
            source: format!("{modid}.jar"),
            modid: Some(modid.to_string()),
            modids: vec![modid.to_string()],
            role,
            loaders: vec![ModLoader::NeoForge],
            pack: None,
            class_count: 1,
            dependencies: Vec::new(),
            dependents: Vec::new(),
            client_env: report.clone(),
            logical_server: report.clone(),
            dedicated_server: report,
            client: SideStatus::Required,
            server: SideStatus::Required,
            nested: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn dependency(modid: &str, side: DependencySide) -> ModDependency {
        dependency_with_kind(modid, DependencyKind::Required, side)
    }

    fn dependency_with_kind(
        modid: &str,
        kind: DependencyKind,
        side: DependencySide,
    ) -> ModDependency {
        ModDependency {
            modid: modid.to_string(),
            kind,
            side,
            version: None,
            resolved: None,
        }
    }

    fn flags() -> CandidateFlags {
        CandidateFlags {
            auto: true,
            explicit_preserve: false,
            explicit_ignore: false,
        }
    }

    #[test]
    fn client_axis_controls_the_base_decision() {
        // Server-only mod: not needed on clients.
        let server_only = info(
            "server",
            ModRole::Mod,
            Loadability::No,
            Functionality::None,
            Install::Unsupported,
            Confidence::High,
        );
        assert_eq!(recommend(&server_only), Some(ModVerdict::Skip));
        assert_eq!(review_reason(&server_only), None);

        // Client-required mod: sync.
        let client = info(
            "client",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::Full,
            Install::Required,
            Confidence::High,
        );
        assert_eq!(recommend(&client), Some(ModVerdict::Sync));
        assert_eq!(review_reason(&client), None);

        // Optional but no client function: skip.
        let server_utility = info(
            "utility",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::High,
        );
        assert_eq!(recommend(&server_utility), Some(ModVerdict::Skip));
    }

    #[test]
    fn roles_handle_packs_and_libraries() {
        let mut data_pack = info(
            "data",
            ModRole::DataPack,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::High,
        );
        data_pack.pack = Some(PackInfo {
            has_assets: false,
            has_data: true,
        });
        assert_eq!(recommend(&data_pack), Some(ModVerdict::Skip));

        let mut resource_pack = info(
            "resource",
            ModRole::ResourcePack,
            Loadability::Yes,
            Functionality::Full,
            Install::Required,
            Confidence::High,
        );
        resource_pack.pack = Some(PackInfo {
            has_assets: true,
            has_data: false,
        });
        assert_eq!(recommend(&resource_pack), Some(ModVerdict::Sync));

        let mut mixed_pack = info(
            "mixed",
            ModRole::DataPack,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::High,
        );
        mixed_pack.pack = Some(PackInfo {
            has_assets: true,
            has_data: true,
        });
        assert_eq!(recommend(&mixed_pack), Some(ModVerdict::Sync));

        let ambiguous = info(
            "ambiguous",
            ModRole::DataPack,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::High,
        );
        assert_eq!(recommend(&ambiguous), None);
        assert_eq!(review_reason(&ambiguous), Some(ReviewReason::AmbiguousPack));

        // A library has no entrypoint, so its Low confidence is structural and
        // must not trigger a review. It is skipped until a dependency needs it.
        let library = info(
            "lib",
            ModRole::Library,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::Low,
        );
        assert_eq!(recommend(&library), Some(ModVerdict::Skip));
        assert_eq!(review_reason(&library), None);
    }

    #[test]
    fn unknown_and_contradictory_results_are_reviewed() {
        let unknown = info(
            "unknown",
            ModRole::Mod,
            Loadability::Unknown,
            Functionality::Unknown,
            Install::Unknown,
            Confidence::Unknown,
        );
        assert_eq!(recommend(&unknown), None);
        assert_eq!(review_reason(&unknown), Some(ReviewReason::UnknownInstall));

        let contradiction = info(
            "contradiction",
            ModRole::Mod,
            Loadability::No,
            Functionality::Full,
            Install::Required,
            Confidence::High,
        );
        assert_eq!(
            review_reason(&contradiction),
            Some(ReviewReason::Contradiction)
        );
    }

    #[test]
    fn reviewed_mods_are_withheld_until_an_explicit_rule() {
        let low = info(
            "low",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::Full,
            Install::Required,
            Confidence::Low,
        );
        let outcome = decide_loaded(&[Some(low)], &[flags()]);
        assert_eq!(outcome[0].recommendation, Some(ModVerdict::Sync));
        assert_eq!(outcome[0].review, Some(ReviewReason::LowConfidence));
        assert!(
            !outcome[0].sync,
            "a reviewed mod must not be synced by default"
        );
    }

    #[test]
    fn dependency_tree_promotes_required_libraries_only() {
        let mut app = info(
            "app",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::Full,
            Install::Required,
            Confidence::High,
        );
        app.dependencies = vec![dependency("lib", DependencySide::Both)];

        let library = info(
            "lib",
            ModRole::Library,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::Low,
        );
        let unused = info(
            "unused",
            ModRole::Library,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::Low,
        );

        let outcome = decide_loaded(
            &[Some(app), Some(library), Some(unused)],
            &[flags(), flags(), flags()],
        );

        assert!(outcome[0].sync);
        assert!(outcome[1].sync);
        assert!(outcome[1].dependency_forced);
        assert!(!outcome[2].sync);
    }

    #[test]
    fn dependency_tree_resolves_transitively_and_respects_explicit_ignore() {
        let mut app = info(
            "app",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::Full,
            Install::Required,
            Confidence::High,
        );
        app.dependencies = vec![dependency("lib-a", DependencySide::Client)];

        let mut lib_a = info(
            "lib-a",
            ModRole::Library,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::Low,
        );
        lib_a.dependencies = vec![dependency("lib-b", DependencySide::Both)];

        let lib_b = info(
            "lib-b",
            ModRole::Library,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::Low,
        );
        let ignored = info(
            "lib-c",
            ModRole::Library,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::Low,
        );
        let mut app_with_ignored = app.clone();
        app_with_ignored
            .dependencies
            .push(dependency("lib-c", DependencySide::Both));

        let ignored_flags = CandidateFlags {
            explicit_ignore: true,
            ..flags()
        };
        let outcome = decide_loaded(
            &[
                Some(app_with_ignored),
                Some(lib_a),
                Some(lib_b),
                Some(ignored),
            ],
            &[flags(), flags(), flags(), ignored_flags],
        );

        assert!(outcome[0].sync);
        assert!(outcome[1].sync);
        assert!(outcome[2].sync);
        assert!(
            !outcome[3].sync,
            "explicit ignore must win over a dependency"
        );
    }

    #[test]
    fn dependencies_match_normalized_and_bundled_ids() {
        let mut app = info(
            "app",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::Full,
            Install::Required,
            Confidence::High,
        );
        app.dependencies = vec![
            dependency("fabric-api-base", DependencySide::Both),
            dependency("sablecompanion", DependencySide::Both),
        ];

        let mut fabric = info(
            "fabric_api_base",
            ModRole::Library,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::Low,
        );
        fabric.modids = vec!["fabric_api_base".into()];

        let mut sable = info(
            "sable",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::Full,
            Install::Required,
            Confidence::High,
        );
        sable.modids = vec!["sable".into(), "sablecompanion".into()];

        let outcome = decide_loaded(
            &[Some(app), Some(fabric), Some(sable)],
            &[flags(), flags(), flags()],
        );

        assert!(outcome[0].sync);
        assert!(outcome[1].sync, "hyphen/underscore variants must match");
        assert!(outcome[2].sync, "bundled nested ids must resolve");
    }

    #[test]
    fn duplicate_providers_force_only_one_jar() {
        let mut app = info(
            "app",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::Full,
            Install::Required,
            Confidence::High,
        );
        app.dependencies = vec![dependency("shared", DependencySide::Both)];

        let mut first = info(
            "first",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::High,
        );
        first.modids = vec!["first".into(), "shared".into()];
        let mut second = info(
            "second",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::High,
        );
        second.modids = vec!["second".into(), "shared".into()];

        let outcome = decide_loaded(
            &[Some(app), Some(first), Some(second)],
            &[flags(), flags(), flags()],
        );

        assert!(outcome[0].sync);
        assert_eq!(
            usize::from(outcome[1].sync) + usize::from(outcome[2].sync),
            1,
            "only one provider should be promoted"
        );
    }

    #[test]
    fn optional_dependencies_only_promote_libraries() {
        let mut app = info(
            "app",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::Full,
            Install::Required,
            Confidence::High,
        );
        app.dependencies = vec![
            dependency_with_kind("lib", DependencyKind::Optional, DependencySide::Both),
            dependency_with_kind(
                "optional-mod",
                DependencyKind::Optional,
                DependencySide::Both,
            ),
        ];

        let library = info(
            "lib",
            ModRole::Library,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::Low,
        );
        let optional_mod = info(
            "optional-mod",
            ModRole::Mod,
            Loadability::Yes,
            Functionality::None,
            Install::Optional,
            Confidence::High,
        );

        let outcome = decide_loaded(
            &[Some(app), Some(library), Some(optional_mod)],
            &[flags(), flags(), flags()],
        );

        assert!(outcome[0].sync);
        assert!(outcome[1].sync, "optional library dependencies are safe");
        assert!(
            !outcome[2].sync,
            "optional normal mods are not forced into the client"
        );
    }
}
