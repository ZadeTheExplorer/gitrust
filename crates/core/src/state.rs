//! Non-secret app state (known repositories, last repo, preferences),
//! stored as JSON in the user's config folder.
//!
//! Secrets never go here: git authentication is left to ssh-agent and the
//! git credential helper, and API tokens live in the OS keychain
//! (see `accounts`).

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// What to do when gitrust is started in a folder that is not a repository.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoRepoAction {
    /// Ask every time (open the last repo, or the repo browser).
    #[default]
    Ask,
    Browser,
    LastRepo,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoEntry {
    pub path: PathBuf,
    /// Seconds since the Unix epoch; 0 if never opened from gitrust.
    #[serde(default)]
    pub last_opened: i64,
}

impl RepoEntry {
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    pub repos: Vec<RepoEntry>,
    pub last_repo: Option<PathBuf>,
    pub no_repo_action: NoRepoAction,
    /// Editor command, e.g. `code` or `zed`; `None` = auto-detect.
    pub editor: Option<String>,
    /// Where new clones go; `None` = `~/code`.
    pub clone_root: Option<PathBuf>,
    /// Width in columns of the TUI's file pane; `None` = automatic.
    pub tui_split: Option<u16>,
}

/// Drops trailing separators (git2 returns work dirs as `/repo/`) so the
/// same repository always compares equal.
pub fn normalize(p: &Path) -> PathBuf {
    p.components().collect()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `$GITRUST_CONFIG_DIR`, else the platform config dir + `/gitrust`.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("GITRUST_CONFIG_DIR") {
        return Some(PathBuf::from(d));
    }
    dirs::config_dir().map(|d| d.join("gitrust"))
}

pub fn default_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("tui-state.json"))
}

impl AppState {
    /// Loads state; a missing or unreadable file gives the default state.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Writes atomically (temp file + rename) so a crash can't corrupt it.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }

    /// Adds a repository if unknown. Returns true if it was new.
    pub fn add_repo(&mut self, path: &Path) -> bool {
        let path = normalize(path);
        let path = path.as_path();
        if self.repos.iter().any(|r| r.path == path) {
            return false;
        }
        self.repos.push(RepoEntry {
            path: path.to_path_buf(),
            last_opened: 0,
        });
        true
    }

    /// Records that `path` was opened: adds it and makes it the last repo.
    pub fn touch_repo(&mut self, path: &Path) {
        let path = normalize(path);
        let path = path.as_path();
        self.add_repo(path);
        if let Some(r) = self.repos.iter_mut().find(|r| r.path == path) {
            r.last_opened = now();
        }
        self.last_repo = Some(path.to_path_buf());
    }

    pub fn remove_repo(&mut self, path: &Path) {
        let path = normalize(path);
        let path = path.as_path();
        self.repos.retain(|r| r.path != path);
        if self.last_repo.as_deref() == Some(path) {
            self.last_repo = None;
        }
    }

    /// Repositories, most recently opened first, then by name.
    pub fn sorted_repos(&self) -> Vec<RepoEntry> {
        let mut v = self.repos.clone();
        v.sort_by(|a, b| {
            b.last_opened
                .cmp(&a.last_opened)
                .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
        });
        v
    }

    /// The last repo, if it still exists on disk.
    pub fn last_existing_repo(&self) -> Option<PathBuf> {
        self.last_repo.clone().filter(|p| p.join(".git").exists())
    }

    pub fn clone_root(&self) -> PathBuf {
        self.clone_root.clone().unwrap_or_else(|| {
            crate::git_ops::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("code")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_ordering() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("cfg/state.json");
        let mut s = AppState::default();
        assert!(s.add_repo(Path::new("/r/zeta")));
        assert!(!s.add_repo(Path::new("/r/zeta/")));
        s.add_repo(Path::new("/r/Alpha"));
        s.touch_repo(Path::new("/r/zeta"));
        s.no_repo_action = NoRepoAction::LastRepo;
        s.save(&file).unwrap();

        let back = AppState::load(&file);
        assert_eq!(back, s);
        let names: Vec<_> = back.sorted_repos().iter().map(RepoEntry::name).collect();
        assert_eq!(names, ["zeta", "Alpha"]);
        assert_eq!(back.last_repo.as_deref(), Some(Path::new("/r/zeta")));

        let mut back = back;
        back.remove_repo(Path::new("/r/zeta"));
        assert_eq!(back.last_repo, None);
        assert_eq!(back.repos.len(), 1);
    }

    #[test]
    fn missing_or_corrupt_file_gives_default() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            AppState::load(&tmp.path().join("nope.json")),
            AppState::default()
        );
        let bad = tmp.path().join("bad.json");
        std::fs::write(&bad, "{not json").unwrap();
        assert_eq!(AppState::load(&bad), AppState::default());
    }
}
