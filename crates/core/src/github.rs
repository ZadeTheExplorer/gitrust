//! Minimal GitHub API access for "clone from GitHub".
//!
//! Token lookup order (first hit wins), so most users never store anything:
//! 1. `GITHUB_TOKEN` / `GH_TOKEN` environment variables
//! 2. `gh auth token` (the GitHub CLI's login)
//! 3. the OS keychain (macOS Keychain, Windows Credential Manager,
//!    Secret Service on Linux), entry `gitrust` / `github.com`
//!
//! Tokens are never written to gitrust's own files.

use std::process::{Command, Stdio};

use serde::Deserialize;

const KEYRING_SERVICE: &str = "gitrust";
const KEYRING_USER: &str = "github.com";
const API: &str = "https://api.github.com";
/// Safety cap: 10 pages × 100 repos.
const MAX_PAGES: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenSource {
    Env,
    GhCli,
    Keychain,
}

impl TokenSource {
    pub fn label(self) -> &'static str {
        match self {
            TokenSource::Env => "environment variable",
            TokenSource::GhCli => "GitHub CLI (gh)",
            TokenSource::Keychain => "OS keychain",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct GhRepo {
    pub full_name: String,
    pub clone_url: String,
    pub ssh_url: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub fork: bool,
    #[serde(default)]
    pub pushed_at: Option<String>,
}

fn env_token() -> Option<String> {
    ["GITHUB_TOKEN", "GH_TOKEN"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|t| t.trim().to_string())
        .find(|t| !t.is_empty())
}

fn gh_cli_token() -> Option<String> {
    crate::ide::which("gh")?;
    let out = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !t.is_empty()).then_some(t)
}

fn entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).map_err(|e| e.to_string())
}

fn keychain_token() -> Option<String> {
    entry().ok()?.get_password().ok().filter(|t| !t.is_empty())
}

/// Finds a token without prompting. See the module docs for the order.
pub fn resolve_token() -> Option<(String, TokenSource)> {
    if let Some(t) = env_token() {
        return Some((t, TokenSource::Env));
    }
    if let Some(t) = gh_cli_token() {
        return Some((t, TokenSource::GhCli));
    }
    keychain_token().map(|t| (t, TokenSource::Keychain))
}

/// Saves a token to the OS keychain.
pub fn save_token(token: &str) -> Result<(), String> {
    entry()?
        .set_password(token.trim())
        .map_err(|e| format!("Keychain unavailable: {e}"))
}

/// Removes gitrust's token from the OS keychain (other sources untouched).
pub fn delete_token() -> Result<(), String> {
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Repositories the token's user owns, collaborates on, or can access via
/// an organisation, most recently pushed first.
pub fn list_repos(token: &str) -> Result<Vec<GhRepo>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .build()
        .into();
    let mut all = Vec::new();
    for page in 1..=MAX_PAGES {
        let url = format!(
            "{API}/user/repos?per_page=100&page={page}&sort=pushed\
             &affiliation=owner,collaborator,organization_member"
        );
        let mut resp = agent
            .get(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "gitrust")
            .call()
            .map_err(|e| match e {
                ureq::Error::StatusCode(401) => "GitHub rejected the token (401)".to_string(),
                ureq::Error::StatusCode(403) => {
                    "GitHub refused the request (403): rate limit or missing scope".to_string()
                }
                other => format!("GitHub request failed: {other}"),
            })?;
        let batch: Vec<GhRepo> = resp
            .body_mut()
            .read_json()
            .map_err(|e| format!("Unexpected GitHub response: {e}"))?;
        let n = batch.len();
        all.extend(batch);
        if n < 100 {
            break;
        }
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_repo_json() {
        let body = r#"[{"full_name":"a/b","clone_url":"https://github.com/a/b.git",
            "ssh_url":"git@github.com:a/b.git","description":null,"private":true,
            "fork":false,"pushed_at":"2026-01-01T00:00:00Z","extra":1}]"#;
        let v: Vec<GhRepo> = serde_json::from_str(body).unwrap();
        assert_eq!(v[0].full_name, "a/b");
        assert!(v[0].private);
    }
}
