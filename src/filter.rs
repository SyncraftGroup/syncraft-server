//! Directory filters for `sync[].dir_filters`.
//!
//! Patterns are matched against both the path relative to the sync source
//! directory (`server-only/a.jar`) and the full file name (`a.jar`). A plain
//! pattern is an exact/directory match; a pattern prefixed with `regex:` (or
//! `re:`) is a regular expression searched in both strings.

use std::path::Path;

use regex::Regex;

use crate::config::FiltersConfig;
use crate::log_warn;

#[derive(Debug, Clone)]
enum Pattern {
    Exact(String),
    Regex(Regex),
}

impl Pattern {
    fn matches(&self, path: &str, name: &str) -> bool {
        match self {
            Self::Exact(value) => matches_exact(value, path, name),
            Self::Regex(regex) => regex.is_match(path) || regex.is_match(name),
        }
    }
}

/// Exact matching also applies directory entries to everything beneath them:
/// `mods/server-only/` (or `mods/server-only`) matches every file below that
/// directory, and a bare `server-only` matches that directory at any depth.
/// This lets `preserve` re-include one file from an ignored directory because
/// callers check `preserve` first.
fn matches_exact(pattern: &str, path: &str, name: &str) -> bool {
    if pattern == path || pattern == name {
        return true;
    }

    let directory = pattern.trim_end_matches('/');
    if directory.is_empty() {
        return false;
    }

    // Path prefix with a component boundary, so `mods/a` does not match
    // `mods/ab/file`.
    if path.len() > directory.len()
        && path.starts_with(directory)
        && path.as_bytes().get(directory.len()) == Some(&b'/')
    {
        return true;
    }

    // A bare directory name matches that directory at any depth.
    !directory.contains('/') && path.split('/').any(|component| component == directory)
}

/// Compiled `sync[].dir_filters` rules.
#[derive(Debug, Clone, Default)]
pub struct FileFilters {
    mod_filter: bool,
    ignore: Vec<Pattern>,
    preserve: Vec<Pattern>,
}

impl FileFilters {
    pub fn new(config: &FiltersConfig) -> Self {
        Self {
            mod_filter: config.mod_filter,
            ignore: compile(&config.ignore),
            preserve: compile(&config.preserve),
        }
    }

    pub fn mod_filter(&self) -> bool {
        self.mod_filter
    }

    /// Whether the file is explicitly preserved. Checked before `ignore`.
    pub fn preserve(&self, relative_path: &Path) -> bool {
        matches_any(&self.preserve, relative_path)
    }

    /// Whether the file is explicitly ignored.
    pub fn ignore(&self, relative_path: &Path) -> bool {
        matches_any(&self.ignore, relative_path)
    }
}

fn compile(entries: &[String]) -> Vec<Pattern> {
    entries
        .iter()
        .filter_map(|raw| {
            let raw = raw.trim();
            if raw.is_empty() {
                return None;
            }
            let (is_regex, body) = if let Some(body) = raw
                .strip_prefix("regex:")
                .or_else(|| raw.strip_prefix("re:"))
            {
                (true, body.trim())
            } else {
                (false, raw)
            };

            if is_regex {
                if body.is_empty() {
                    log_warn!("Ignoring empty filter regex");
                    return None;
                }
                match Regex::new(body) {
                    Ok(regex) => Some(Pattern::Regex(regex)),
                    Err(error) => {
                        log_warn!("Invalid filter regex '{body}': {error}");
                        None
                    }
                }
            } else {
                Some(Pattern::Exact(normalize(raw)))
            }
        })
        .collect()
}

fn matches_any(patterns: &[Pattern], relative_path: &Path) -> bool {
    if patterns.is_empty() {
        return false;
    }

    let path = normalize(&relative_path.to_string_lossy());
    let name = relative_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    patterns.iter().any(|pattern| pattern.matches(&path, &name))
}

/// Normalize separators and remove a leading `./` so config entries and
/// relative paths compare consistently.
fn normalize(value: &str) -> String {
    let value = value.replace('\\', "/");
    value.strip_prefix("./").unwrap_or(&value).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filters(ignore: &[&str], preserve: &[&str]) -> FileFilters {
        FileFilters::new(&FiltersConfig {
            mod_filter: true,
            ignore: ignore.iter().map(|value| value.to_string()).collect(),
            preserve: preserve.iter().map(|value| value.to_string()).collect(),
        })
    }

    #[test]
    fn exact_patterns_match_full_name_or_path() {
        let filters = filters(&["server-only.jar", "mods/special.jar"], &[]);
        assert!(filters.ignore(Path::new("mods/server-only.jar")));
        assert!(filters.ignore(Path::new("mods/nested/server-only.jar")));
        assert!(filters.ignore(Path::new("mods/special.jar")));
        assert!(!filters.ignore(Path::new("mods/nested/special.jar")));
        assert!(!filters.ignore(Path::new("mods/other.jar")));
    }

    #[test]
    fn exact_directory_patterns_match_children() {
        let filters = filters(
            &["mods/server-only", "mods/with-slash/", "anywhere-only"],
            &[],
        );
        assert!(filters.ignore(Path::new("mods/server-only/a.jar")));
        assert!(filters.ignore(Path::new("mods/server-only/nested/b.jar")));
        // Component boundary: a similar prefix is not the directory.
        assert!(!filters.ignore(Path::new("mods/server-only-two/a.jar")));

        assert!(filters.ignore(Path::new("mods/with-slash/a.jar")));
        // A bare directory name matches at any depth.
        assert!(filters.ignore(Path::new("mods/nested/anywhere-only/a.jar")));
    }

    #[test]
    fn preserve_can_excavate_a_file_from_an_ignored_directory() {
        let filters = filters(&["mods/server-only"], &["mods/server-only/keep.jar"]);
        let keep = Path::new("mods/server-only/keep.jar");
        assert!(filters.ignore(keep));
        assert!(filters.preserve(keep));

        let other = Path::new("mods/server-only/drop.jar");
        assert!(filters.ignore(other));
        assert!(!filters.preserve(other));
    }

    #[test]
    fn regex_patterns_match_path_or_name() {
        let filters = filters(&[r"regex:^mods/.*-server\.jar$", r"re:^client-.*"], &[]);
        assert!(filters.ignore(Path::new("mods/foo-server.jar")));
        assert!(!filters.ignore(Path::new("mods/foo-client.jar")));
        assert!(filters.ignore(Path::new("other/client-tool.jar")));
    }

    #[test]
    fn preserve_takes_precedence_over_ignore() {
        let filters = filters(&["server-only.jar"], &["mods/server-only.jar"]);
        assert!(filters.preserve(Path::new("mods/server-only.jar")));
        assert!(filters.ignore(Path::new("mods/server-only.jar")));
        // Callers must check `preserve` first.
        assert!(filters.preserve(Path::new("mods/server-only.jar")));
    }

    #[test]
    fn invalid_regex_is_skipped() {
        let filters = filters(&["regex:["], &[]);
        assert!(!filters.ignore(Path::new("mods/anything.jar")));
    }

    #[test]
    fn backslash_patterns_are_normalized() {
        let filters = filters(&[r"mods\nested\mod.jar"], &[]);
        assert!(filters.ignore(Path::new("mods/nested/mod.jar")));
    }
}
