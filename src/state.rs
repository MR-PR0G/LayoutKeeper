use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

pub const MAX_PERSISTED_APPS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PersistedState {
    #[serde(default)]
    pub app_layouts: HashMap<String, String>,
    #[serde(default)]
    pub last_non_terminal_layout: Option<String>,
}

impl PersistedState {
    pub fn state_dir() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("layoutkeeper");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".local/state/layoutkeeper");
        }
        PathBuf::from("/tmp/.local/state/layoutkeeper")
    }

    pub fn state_path() -> PathBuf {
        Self::state_dir().join("state.json")
    }

    pub fn load() -> Self {
        let path = Self::state_path();
        if !path.exists() {
            return Self::default();
        }
        let Ok(content) = fs::read_to_string(&path) else {
            return Self::default();
        };
        if content.len() > 256 * 1024 {
            // Refuse unexpectedly large state files
            return Self::default();
        }
        let mut state: Self = serde_json::from_str(&content).unwrap_or_default();
        if state.app_layouts.len() > MAX_PERSISTED_APPS {
            state.app_layouts.clear();
        }
        state
    }

    /// Atomically persist state to disk with restrictive 0600 permissions.
    pub fn save(&self) -> Result<(), std::io::Error> {
        let dir = Self::state_dir();
        fs::create_dir_all(&dir)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }

        let mut bounded = self.clone();
        if bounded.app_layouts.len() > MAX_PERSISTED_APPS {
            bounded.app_layouts = bounded
                .app_layouts
                .into_iter()
                .take(MAX_PERSISTED_APPS)
                .collect();
        }

        let json = serde_json::to_string_pretty(&bounded)
            .map_err(|e| std::io::Error::other(format!("State serialize error: {e}")))?;

        let path = Self::state_path();
        let tmp_path = dir.join("state.json.tmp");
        fs::write(&tmp_path, json)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
        }

        fs::rename(&tmp_path, &path)?;
        Ok(())
    }

    pub fn clear() {
        let _ = fs::remove_file(Self::state_path());
    }
}
