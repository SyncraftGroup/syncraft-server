//! Registry of Minecraft server roots managed by one daemon process.
//!
//! Stored in the per-user data directory (`servers.toml`), independent of any
//! individual server. Each entry points at a directory that contains
//! `syncraft.toml` and its own `syncraft/` workspace.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::Error;
use crate::paths::{GlobalPaths, SyncraftPaths};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerEntry {
    /// Stable management id (`[info].id` from the server's config).
    pub id: String,
    /// Absolute path to the Minecraft server directory.
    pub path: PathBuf,
}

/// User-facing failures when managing the registry.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    TomlDe(#[from] toml::de::Error),
    #[error("{0}")]
    TomlSer(#[from] toml::ser::Error),
    #[error("not initialized: {0}")]
    NotInitialized(PathBuf),
    #[error("server id must not be empty")]
    EmptyId,
    #[error("{path} is already registered with id '{id}'")]
    DuplicatePath { path: PathBuf, id: String },
    #[error("server id '{id}' is already used by {path}")]
    DuplicateId { id: String, path: PathBuf },
    #[error("invalid path {path}: {reason}")]
    InvalidPath { path: PathBuf, reason: String },
}

impl From<RegistryError> for Error {
    fn from(value: RegistryError) -> Self {
        Error::Daemon(value.to_string())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Registry {
    #[serde(default)]
    pub servers: Vec<ServerEntry>,
}

impl Registry {
    pub fn load(global: &GlobalPaths) -> Result<Self, RegistryError> {
        let path = global.registry_path();
        match std::fs::read_to_string(&path) {
            Ok(content) => Ok(toml::from_str(&content)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, global: &GlobalPaths) -> Result<(), RegistryError> {
        std::fs::create_dir_all(global.root())?;
        let content = toml::to_string_pretty(self)?;
        std::fs::write(global.registry_path(), content)?;
        Ok(())
    }

    /// Register `path`. The management id is always the server's `info.id`.
    pub fn add(&mut self, path: &Path) -> Result<ServerEntry, RegistryError> {
        let root = canonical_dir(path)?;
        let paths = SyncraftPaths::new(root.clone());
        let config =
            Config::load(&paths).ok_or_else(|| RegistryError::NotInitialized(root.clone()))?;

        let id = config.info.id.trim().to_string();
        if id.is_empty() {
            return Err(RegistryError::EmptyId);
        }

        if let Some(existing) = self.servers.iter().find(|entry| entry.path == root) {
            return Err(RegistryError::DuplicatePath {
                path: root,
                id: existing.id.clone(),
            });
        }
        if let Some(existing) = self.servers.iter().find(|entry| entry.id == id) {
            return Err(RegistryError::DuplicateId {
                id,
                path: existing.path.clone(),
            });
        }

        let entry = ServerEntry { id, path: root };
        self.servers.push(entry.clone());
        Ok(entry)
    }

    /// Remove by id.
    pub fn remove(&mut self, id: &str) -> Option<ServerEntry> {
        let index = self.servers.iter().position(|entry| entry.id == id)?;
        Some(self.servers.remove(index))
    }

    /// Find by id.
    pub fn find(&self, id: &str) -> Option<&ServerEntry> {
        self.servers.iter().find(|entry| entry.id == id)
    }

    /// Find by canonical server directory. Used only when the CLI is run from
    /// inside a server directory; explicit management keys are always ids.
    pub fn find_path(&self, path: &Path) -> Option<&ServerEntry> {
        let candidate = path.canonicalize().ok()?;
        self.servers.iter().find(|entry| entry.path == candidate)
    }
}

impl ServerEntry {
    pub(crate) fn matches(&self, id: &str) -> bool {
        self.id == id
    }
}

fn canonical_dir(path: &Path) -> Result<PathBuf, RegistryError> {
    let canonical = path
        .canonicalize()
        .map_err(|e| RegistryError::InvalidPath {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })?;
    if !canonical.is_dir() {
        return Err(RegistryError::InvalidPath {
            path: canonical,
            reason: "not a directory".into(),
        });
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_rejects_duplicate_path_and_id() {
        let root = std::env::temp_dir().join("syncraft_test_registry");
        let _ = std::fs::remove_dir_all(&root);
        let server = root.join("mc");
        std::fs::create_dir_all(&server).unwrap();
        let paths = SyncraftPaths::new(server.clone());
        paths.create_dirs().unwrap();
        std::fs::write(
            paths.config_path(),
            "[info]\nname = \"Test\"\nid = \"test\"\nvanilla_version = \"1.21.1\"\nloader = \"Vanilla\"\n[network]\nhost = \"127.0.0.1\"\nport = 3000\n[[sync]]\nsource = \".\"\ntarget = \".\"\n[yggdrasil]\nbase_url = \"http://localhost/yggdrasil\"\nskin_domains = []\nidentity_falsification = false\n",
        )
        .unwrap();

        let mut registry = Registry::default();
        let entry = registry.add(&server).unwrap();
        assert_eq!(entry.id, "test");
        assert!(registry.add(&server).is_err());
        assert!(registry.remove("test").is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn registry_uses_id_not_name() {
        let registry = Registry {
            servers: vec![ServerEntry {
                id: "alpha".into(),
                path: PathBuf::from("/srv/alpha"),
            }],
        };
        let text = toml::to_string(&registry).unwrap();
        assert!(text.contains("id = \"alpha\""));
        assert!(!text.contains("name ="));

        let parsed: Registry = toml::from_str(&text).unwrap();
        assert_eq!(parsed.servers[0].id, "alpha");
        assert_eq!(parsed.servers[0].path, PathBuf::from("/srv/alpha"));
    }
}
