//! Sign-in to GitHub (github.com) and GitLab (gitlab.com or self-hosted).
//!
//! An [`Account`] is non-secret: provider, host and username, kept in
//! `accounts.json` in the config folder so the GUI and TUI share it.
//! The token itself is looked up, first hit wins, from:
//!
//! | provider | 1. environment                         | 2. CLI login            | 3. OS keychain |
//! |----------|----------------------------------------|-------------------------|----------------|
//! | GitHub   | `GITHUB_TOKEN` / `GH_TOKEN`            | `gh auth token`         | `gitrust` / `github.com` |
//! | GitLab   | `GITLAB_TOKEN` (if `GITLAB_HOST` fits) | `glab config get token` | `gitrust` / `<host>` |
//!
//! Tokens are never written to gitrust's own files and never handed to the
//! UI. They are used for the provider's REST API (who am I, list repos) and
//! for HTTPS fetch/pull/push/clone to the account's host: first by libgit2
//! (see `git_ops::callbacks`), and by the `git` CLI fallback through a
//! one-off credential helper that reads the token from the child's
//! environment (see [`cli_credential_env`]).
//!
//! gitrust keeps at most one account per provider: one GitHub account and
//! one GitLab account, whichever GitLab server it is on. Signing in to a
//! provider again replaces that provider's account.
//!
//! All network calls go over HTTPS and trust the OS certificate store, so a
//! company GitLab signed by an internal CA works when the OS trusts that CA.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const KEYRING_SERVICE: &str = "gitrust";
const GITHUB_HOST: &str = "github.com";
const GITHUB_API: &str = "https://api.github.com";
/// Safety cap: 10 pages × 100 repos.
const MAX_PAGES: usize = 10;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    GitHub,
    GitLab,
}

impl Provider {
    pub fn label(self) -> &'static str {
        match self {
            Provider::GitHub => "GitHub",
            Provider::GitLab => "GitLab",
        }
    }

    /// Where to create a token, for the sign-in hint.
    pub fn token_page(self, host: &str) -> String {
        match self {
            Provider::GitHub => "https://github.com/settings/tokens".into(),
            Provider::GitLab => format!("https://{host}/-/user_settings/personal_access_tokens"),
        }
    }

    /// Scopes to ask for when creating a token.
    pub fn token_scopes(self) -> &'static str {
        match self {
            Provider::GitHub => "classic: repo · fine-grained: Contents read/write + Metadata read",
            Provider::GitLab => "read_api, read_repository, write_repository",
        }
    }

    /// Username to pair with a token for git over HTTPS.
    fn git_username(self) -> &'static str {
        match self {
            Provider::GitHub => "x-access-token",
            Provider::GitLab => "oauth2",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenSource {
    Env,
    Cli,
    Keychain,
}

impl TokenSource {
    pub fn label(self, provider: Provider) -> &'static str {
        match (self, provider) {
            (TokenSource::Env, _) => "environment variable",
            (TokenSource::Cli, Provider::GitHub) => "GitHub CLI (gh)",
            (TokenSource::Cli, Provider::GitLab) => "GitLab CLI (glab)",
            (TokenSource::Keychain, _) => "OS keychain",
        }
    }
}

/// A signed-in account. No secrets.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Account {
    pub provider: Provider,
    /// `github.com`, `gitlab.com`, or a self-hosted host such as
    /// `gitlab.acme.dev`, `gitlab.acme.dev:8443` or `acme.dev/gitlab`.
    pub host: String,
    pub username: String,
}

impl Account {
    pub fn base_url(&self) -> String {
        format!("https://{}", self.host)
    }

    /// "GitHub · octocat" or "GitLab gitlab.acme.dev · alice".
    pub fn label(&self) -> String {
        match self.provider {
            Provider::GitHub => format!("GitHub · {}", self.username),
            Provider::GitLab => format!("GitLab {} · {}", self.host, self.username),
        }
    }

    fn same_login(&self, other: &Account) -> bool {
        self.provider == other.provider && self.host == other.host
    }
}

/// An account plus where its token currently comes from (`None`: the token
/// is gone, e.g. removed from the keychain or the env var unset).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountStatus {
    pub account: Account,
    pub source: Option<TokenSource>,
}

/// A repository from a provider's API, in a provider-neutral shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteRepo {
    /// `owner/name` (GitHub) or `group/sub/name` (GitLab).
    pub full_name: String,
    pub clone_url: String,
    pub ssh_url: String,
    pub description: Option<String>,
    pub private: bool,
    pub fork: bool,
    /// RFC 3339 time of the last push/activity.
    pub updated: Option<String>,
}

impl RemoteRepo {
    /// Last path segment, used as the clone folder name.
    pub fn short_name(&self) -> &str {
        self.full_name.rsplit('/').next().unwrap_or(&self.full_name)
    }
}

// ---------------------------------------------------------------------------
// Host input
// ---------------------------------------------------------------------------

/// Turns what a user types ("https://gitlab.acme.dev/", "gitlab.acme.dev",
/// "acme.dev/gitlab") into the stored host form. Plain `http://` is refused
/// so tokens never cross the network unencrypted.
pub fn normalize_host(input: &str) -> Result<String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("Enter your GitLab address, e.g. gitlab.example.com".into());
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://") {
        return Err("gitrust only signs in over HTTPS; use an https:// address".into());
    }
    let rest = if lower.starts_with("https://") {
        &s[8..]
    } else if s.contains("://") {
        return Err("Use an https:// address".into());
    } else {
        s
    };
    let rest = rest.trim_end_matches('/');
    // Drop a pasted page path such as /users/sign_in or /-/profile.
    let rest = match rest.find("/-/").or_else(|| rest.find("/users/")) {
        Some(i) => &rest[..i],
        None => rest,
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty()
        || authority.contains('@')
        || !authority
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
    {
        return Err(format!("\"{s}\" doesn't look like a server address"));
    }
    if path.contains(['?', '#', ' ']) {
        return Err(format!("\"{s}\" doesn't look like a server address"));
    }
    Ok(format!("{}{}", authority.to_ascii_lowercase(), path))
}

// ---------------------------------------------------------------------------
// Account list (non-secret file)
// ---------------------------------------------------------------------------

#[derive(Default, Serialize, Deserialize)]
struct AccountsFile {
    #[serde(default)]
    accounts: Vec<Account>,
}

pub fn accounts_path() -> Option<PathBuf> {
    crate::state::config_dir().map(|d| d.join("accounts.json"))
}

/// Saved accounts, at most one per provider; a missing or unreadable file
/// gives none. Files from older versions could hold several GitLab
/// accounts: the most recently added one wins.
pub fn saved_accounts() -> Vec<Account> {
    let all = accounts_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<AccountsFile>(&s).ok())
        .map(|f| f.accounts)
        .unwrap_or_default();
    one_per_provider(all)
}

/// Keeps the last account of each provider, in their original order.
fn one_per_provider(all: Vec<Account>) -> Vec<Account> {
    let mut out: Vec<Account> = Vec::new();
    for a in all.into_iter().rev() {
        if !out.iter().any(|o| o.provider == a.provider) {
            out.push(a);
        }
    }
    out.reverse();
    out
}

/// The saved account for `provider`, if any. Signing in to that provider
/// again replaces it.
pub fn signed_in(provider: Provider) -> Option<Account> {
    saved_accounts()
        .into_iter()
        .find(|a| a.provider == provider)
}

/// The account a new sign-in to `provider` would replace, picked from a
/// list the UI already has.
pub fn would_replace(accounts: &[Account], provider: Provider) -> Option<&Account> {
    accounts.iter().find(|a| a.provider == provider)
}

/// One-line warning for the sign-in form: what a sign-in would replace.
pub fn replace_note(existing: &Account) -> String {
    format!(
        "Signing in replaces {}. gitrust keeps one GitHub and one GitLab account.",
        existing.label()
    )
}

fn write_accounts(accounts: Vec<Account>) -> Result<()> {
    let path = accounts_path().ok_or("No config folder on this system")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    let body =
        serde_json::to_string_pretty(&AccountsFile { accounts }).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// Adds an account, replacing any account of the same provider. Returns
/// the replaced account.
fn remember(account: &Account) -> Result<Option<Account>> {
    let mut all = saved_accounts();
    let old = all.iter().find(|a| a.provider == account.provider).cloned();
    all.retain(|a| a.provider != account.provider);
    all.push(account.clone());
    write_accounts(all)?;
    Ok(old)
}

fn forget(account: &Account) -> Result<()> {
    let mut all = saved_accounts();
    all.retain(|a| !a.same_login(account));
    write_accounts(all)
}

// ---------------------------------------------------------------------------
// Token lookup
// ---------------------------------------------------------------------------

fn non_empty(s: String) -> Option<String> {
    let t = s.trim().to_string();
    (!t.is_empty()).then_some(t)
}

fn env_token(provider: Provider, host: &str) -> Option<String> {
    match provider {
        Provider::GitHub => ["GITHUB_TOKEN", "GH_TOKEN"]
            .iter()
            .filter_map(|k| std::env::var(k).ok())
            .find_map(non_empty),
        Provider::GitLab => {
            // glab's convention: GITLAB_TOKEN belongs to GITLAB_HOST, or to
            // gitlab.com when no host is set.
            let env_host = std::env::var("GITLAB_HOST")
                .ok()
                .and_then(|h| normalize_host(&h).ok())
                .unwrap_or_else(|| "gitlab.com".into());
            if env_host != host {
                return None;
            }
            std::env::var("GITLAB_TOKEN").ok().and_then(non_empty)
        }
    }
}

fn cli_output(cmd: &str, args: &[&str]) -> Option<String> {
    crate::ide::which(cmd)?;
    let mut c = Command::new(cmd);
    c.args(args).stdin(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    let out = c.output().ok()?;
    if !out.status.success() {
        return None;
    }
    non_empty(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn cli_token(provider: Provider, host: &str) -> Option<String> {
    match provider {
        Provider::GitHub => cli_output("gh", &["auth", "token", "--hostname", GITHUB_HOST]),
        Provider::GitLab => cli_output("glab", &["config", "get", "token", "--host", host]),
    }
}

fn entry(host: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, host).map_err(|e| e.to_string())
}

fn keychain_token(host: &str) -> Option<String> {
    entry(host).ok()?.get_password().ok().and_then(non_empty)
}

fn host_for(provider: Provider, host: &str) -> String {
    match provider {
        Provider::GitHub => GITHUB_HOST.into(),
        Provider::GitLab => host.into(),
    }
}

/// Finds a token without prompting. See the module docs for the order.
fn resolve_token(provider: Provider, host: &str) -> Option<(String, TokenSource)> {
    let host = host_for(provider, host);
    if let Some(t) = env_token(provider, &host) {
        return Some((t, TokenSource::Env));
    }
    if let Some(t) = cli_token(provider, &host) {
        return Some((t, TokenSource::Cli));
    }
    keychain_token(&host).map(|t| (t, TokenSource::Keychain))
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

fn agent() -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig};
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .into()
}

fn http_error(provider: Provider, host: &str, e: ureq::Error) -> String {
    let p = provider.label();
    match e {
        ureq::Error::StatusCode(401) => {
            format!("{p} rejected the token (401): expired, revoked or mistyped")
        }
        ureq::Error::StatusCode(403) => {
            format!(
                "{p} refused the request (403): the token is missing a scope, or you hit a rate limit"
            )
        }
        ureq::Error::StatusCode(404) => {
            format!("{host} answered 404: is this the right address for a {p} server?")
        }
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => format!(
            "Couldn't verify {host}'s HTTPS certificate. If it uses a company CA, \
             install that CA in your OS certificate store. ({e})"
        ),
        ureq::Error::HostNotFound => format!("Couldn't find {host}: check the address or your VPN"),
        other => {
            let msg = other.to_string();
            if msg.to_lowercase().contains("certificate") {
                format!(
                    "Couldn't verify {host}'s HTTPS certificate. If it uses a company CA, \
                     install that CA in your OS certificate store. ({msg})"
                )
            } else {
                format!("{p} request to {host} failed: {msg}")
            }
        }
    }
}

fn get_json<T: for<'de> Deserialize<'de>>(
    agent: &ureq::Agent,
    provider: Provider,
    host: &str,
    url: &str,
    token: &str,
) -> Result<T> {
    let req = agent.get(url).header("User-Agent", "gitrust");
    let req = match provider {
        Provider::GitHub => req
            .header("Authorization", &format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28"),
        Provider::GitLab => req.header("PRIVATE-TOKEN", token),
    };
    let mut resp = req.call().map_err(|e| http_error(provider, host, e))?;
    resp.body_mut().read_json().map_err(|e| {
        format!(
            "Unexpected answer from {host} ({e}). Is it a {} server?",
            provider.label()
        )
    })
}

#[derive(Deserialize)]
struct GhUser {
    login: String,
}

#[derive(Deserialize)]
struct GlUser {
    username: String,
}

/// Asks the provider who the token belongs to.
fn whoami(provider: Provider, host: &str, token: &str) -> Result<String> {
    let agent = agent();
    match provider {
        Provider::GitHub => get_json::<GhUser>(
            &agent,
            provider,
            GITHUB_HOST,
            &format!("{GITHUB_API}/user"),
            token,
        )
        .map(|u| u.login),
        Provider::GitLab => get_json::<GlUser>(
            &agent,
            provider,
            host,
            &format!("https://{host}/api/v4/user"),
            token,
        )
        .map(|u| u.username),
    }
}

#[derive(Deserialize)]
struct GhRepo {
    full_name: String,
    clone_url: String,
    ssh_url: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    fork: bool,
    #[serde(default)]
    pushed_at: Option<String>,
}

impl From<GhRepo> for RemoteRepo {
    fn from(r: GhRepo) -> Self {
        RemoteRepo {
            full_name: r.full_name,
            clone_url: r.clone_url,
            ssh_url: r.ssh_url,
            description: r.description,
            private: r.private,
            fork: r.fork,
            updated: r.pushed_at,
        }
    }
}

#[derive(Deserialize)]
struct GlProject {
    path_with_namespace: String,
    http_url_to_repo: String,
    ssh_url_to_repo: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    forked_from_project: Option<serde_json::Value>,
    #[serde(default)]
    last_activity_at: Option<String>,
}

impl From<GlProject> for RemoteRepo {
    fn from(p: GlProject) -> Self {
        RemoteRepo {
            full_name: p.path_with_namespace,
            clone_url: p.http_url_to_repo,
            ssh_url: p.ssh_url_to_repo,
            description: p.description.filter(|d| !d.trim().is_empty()),
            private: p.visibility.as_deref().is_some_and(|v| v != "public"),
            fork: p.forked_from_project.is_some_and(|v| !v.is_null()),
            updated: p.last_activity_at,
        }
    }
}

// ---------------------------------------------------------------------------
// Public operations (blocking; run them on the worker)
// ---------------------------------------------------------------------------

/// Signs in. With `token`, checks it with the provider and stores it in
/// the OS keychain. Without, looks for an existing login (env var, gh/glab
/// CLI, keychain) and checks that. Either way the account is remembered.
pub fn sign_in(
    provider: Provider,
    host: &str,
    token: Option<&str>,
) -> Result<(Account, TokenSource)> {
    let host = match provider {
        Provider::GitHub => GITHUB_HOST.to_string(),
        Provider::GitLab => normalize_host(host)?,
    };
    let (token, source) = match token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => (t.to_string(), TokenSource::Keychain),
        None => resolve_token(provider, &host).ok_or_else(|| {
            format!(
                "No existing {} login found for {host}. Paste a personal access token.",
                provider.label()
            )
        })?,
    };
    let username = whoami(provider, &host, &token)?;
    if token_was_typed(source, &token, &host) {
        entry(&host)?
            .set_password(&token)
            .map_err(|e| format!("Signed in, but the OS keychain refused the token: {e}"))?;
    }
    let account = Account {
        provider,
        host,
        username,
    };
    if let Some(old) = remember(&account)?
        && old.host != account.host
    {
        // One account per provider: the replaced server's token goes too.
        delete_keychain_token(&old.host)?;
    }
    Ok((account, source))
}

/// True when the token came from the user and isn't in the keychain yet.
fn token_was_typed(source: TokenSource, token: &str, host: &str) -> bool {
    source == TokenSource::Keychain && keychain_token(host).as_deref() != Some(token)
}

/// Forgets the account and deletes gitrust's keychain entry for it. Logins
/// owned by other tools (env vars, gh, glab) are left alone.
pub fn sign_out(account: &Account) -> Result<()> {
    forget(account)?;
    delete_keychain_token(&account.host)
}

fn delete_keychain_token(host: &str) -> Result<()> {
    let deleted = keyring::Entry::new(KEYRING_SERVICE, host).and_then(|e| e.delete_credential());
    match deleted {
        // No entry, or no keychain on this system: nothing stored to remove.
        Ok(()) | Err(keyring::Error::NoEntry) | Err(keyring::Error::NoDefaultStore) => Ok(()),
        Err(e) => Err(format!(
            "Signed out of {host}, but couldn't remove its token from the OS keychain: {e}"
        )),
    }
}

/// Saved accounts with their token source. A GitHub login from env/gh that
/// was never saved is included too, so it works with no setup.
pub fn account_statuses() -> Vec<AccountStatus> {
    let mut out: Vec<AccountStatus> = saved_accounts()
        .into_iter()
        .map(|account| {
            let source = resolve_token(account.provider, &account.host).map(|(_, s)| s);
            AccountStatus { account, source }
        })
        .collect();
    if !out.iter().any(|s| s.account.provider == Provider::GitHub)
        && let Some((token, source)) = resolve_token(Provider::GitHub, GITHUB_HOST)
        && source != TokenSource::Keychain
        && let Ok(username) = whoami(Provider::GitHub, GITHUB_HOST, &token)
    {
        out.insert(
            0,
            AccountStatus {
                account: Account {
                    provider: Provider::GitHub,
                    host: GITHUB_HOST.into(),
                    username,
                },
                source: Some(source),
            },
        );
    }
    out
}

/// Repositories the account can access, most recently active first.
pub fn list_repos(account: &Account) -> Result<Vec<RemoteRepo>> {
    let (token, _) = resolve_token(account.provider, &account.host)
        .ok_or_else(|| format!("No token for {} any more. Sign in again.", account.label()))?;
    let agent = agent();
    let mut all = Vec::new();
    for page in 1..=MAX_PAGES {
        let n = match account.provider {
            Provider::GitHub => {
                let url = format!(
                    "{GITHUB_API}/user/repos?per_page=100&page={page}&sort=pushed\
                     &affiliation=owner,collaborator,organization_member"
                );
                let batch: Vec<GhRepo> =
                    get_json(&agent, Provider::GitHub, GITHUB_HOST, &url, &token)?;
                let n = batch.len();
                all.extend(batch.into_iter().map(RemoteRepo::from));
                n
            }
            Provider::GitLab => {
                let url = format!(
                    "https://{}/api/v4/projects?membership=true&archived=false\
                     &order_by=last_activity_at&sort=desc&per_page=100&page={page}",
                    account.host
                );
                let batch: Vec<GlProject> =
                    get_json(&agent, Provider::GitLab, &account.host, &url, &token)?;
                let n = batch.len();
                all.extend(batch.into_iter().map(RemoteRepo::from));
                n
            }
        };
        if n < 100 {
            break;
        }
    }
    Ok(all)
}

/// The account whose host serves `url`, if the URL is HTTPS.
fn account_for_url<'a>(accounts: &'a [Account], url: &str) -> Option<&'a Account> {
    let lower = url.to_ascii_lowercase();
    let rest = lower.strip_prefix("https://")?;
    // Drop "user@" so https://oauth2@gitlab.acme.dev/... still matches.
    let rest = match (rest.find('@'), rest.find('/')) {
        (Some(at), Some(slash)) if at < slash => &rest[at + 1..],
        (Some(at), None) => &rest[at + 1..],
        _ => rest,
    };
    accounts
        .iter()
        .filter(|a| {
            rest.strip_prefix(a.host.as_str())
                .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
        })
        // Longest host wins: acme.dev/gitlab beats acme.dev.
        .max_by_key(|a| a.host.len())
}

/// Username + token for git over HTTPS to a signed-in host, if any.
/// Used by `git_ops` after ssh-agent and the credential helper.
pub(crate) fn https_credentials(url: &str, username: Option<&str>) -> Option<(String, String)> {
    let mut accounts = saved_accounts();
    if !accounts.iter().any(|a| a.provider == Provider::GitHub) {
        // An env/gh GitHub login works for git too, like it does for the API.
        accounts.push(Account {
            provider: Provider::GitHub,
            host: GITHUB_HOST.into(),
            username: String::new(),
        });
    }
    let account = account_for_url(&accounts, url)?;
    let (token, _) = resolve_token(account.provider, &account.host)?;
    let user = username
        .filter(|u| !u.is_empty())
        .unwrap_or(account.provider.git_username());
    Some((user.to_string(), token))
}

/// `scheme://host[:port]` of an HTTPS URL, without user info or path.
fn https_origin(url: &str) -> Option<String> {
    let rest = url
        .get(..8)?
        .eq_ignore_ascii_case("https://")
        .then(|| &url[8..])?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    (!authority.is_empty()).then(|| format!("https://{}", authority.to_ascii_lowercase()))
}

/// Environment for running the `git` CLI against `url` with the signed-in
/// account's token. Empty when the URL isn't HTTPS or no account serves it.
///
/// Adds, through `GIT_CONFIG_COUNT` (git 2.31+), a credential helper scoped
/// to the URL's origin. An empty `helper` value first clears the user's own
/// helpers for this command, so Git Credential Manager can't pop up a
/// sign-in window for a server gitrust already has a token for. The token
/// travels in the child's environment, never on its command line.
pub(crate) fn cli_credential_env(url: &str) -> Vec<(String, String)> {
    let Some(origin) = https_origin(url) else {
        return Vec::new();
    };
    let Some((user, token)) = https_credentials(url, None) else {
        return Vec::new();
    };
    credential_env(
        &origin,
        &user,
        &token,
        std::env::var("GIT_CONFIG_COUNT").ok(),
    )
}

fn credential_env(
    origin: &str,
    user: &str,
    token: &str,
    existing_count: Option<String>,
) -> Vec<(String, String)> {
    // Keep config the user already passes this way.
    let base: usize = existing_count
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0);
    let key = format!("credential.{origin}.helper");
    let helper = r#"!f() { test "$1" = get || exit 0; echo "username=$GITRUST_GIT_USERNAME"; echo "password=$GITRUST_GIT_PASSWORD"; }; f"#;
    vec![
        ("GIT_CONFIG_COUNT".into(), (base + 2).to_string()),
        (format!("GIT_CONFIG_KEY_{base}"), key.clone()),
        (format!("GIT_CONFIG_VALUE_{base}"), String::new()),
        (format!("GIT_CONFIG_KEY_{}", base + 1), key),
        (format!("GIT_CONFIG_VALUE_{}", base + 1), helper.into()),
        ("GITRUST_GIT_USERNAME".into(), user.into()),
        ("GITRUST_GIT_PASSWORD".into(), token.into()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_normalization() {
        assert_eq!(
            normalize_host("gitlab.acme.dev").unwrap(),
            "gitlab.acme.dev"
        );
        assert_eq!(
            normalize_host(" https://GitLab.Acme.dev/ ").unwrap(),
            "gitlab.acme.dev"
        );
        assert_eq!(
            normalize_host("https://gitlab.acme.dev:8443/users/sign_in").unwrap(),
            "gitlab.acme.dev:8443"
        );
        assert_eq!(
            normalize_host("acme.dev/gitlab").unwrap(),
            "acme.dev/gitlab"
        );
        assert_eq!(
            normalize_host("https://acme.dev/gitlab/-/user_settings/profile").unwrap(),
            "acme.dev/gitlab"
        );
        assert!(normalize_host("http://gitlab.acme.dev").is_err());
        assert!(normalize_host("ssh://gitlab.acme.dev").is_err());
        assert!(normalize_host("user@gitlab.acme.dev").is_err());
        assert!(normalize_host("").is_err());
        assert!(normalize_host("not a host").is_err());
    }

    #[test]
    fn url_matching() {
        let a = |provider, host: &str| Account {
            provider,
            host: host.into(),
            username: "u".into(),
        };
        let accts = vec![
            a(Provider::GitHub, "github.com"),
            a(Provider::GitLab, "acme.dev"),
            a(Provider::GitLab, "acme.dev/gitlab"),
            a(Provider::GitLab, "git.corp:8443"),
        ];
        let host = |url| account_for_url(&accts, url).map(|a| a.host.as_str());
        assert_eq!(host("https://github.com/o/r.git"), Some("github.com"));
        assert_eq!(
            host("https://acme.dev/gitlab/team/r.git"),
            Some("acme.dev/gitlab")
        );
        assert_eq!(host("https://oauth2@acme.dev/team/r.git"), Some("acme.dev"));
        assert_eq!(host("https://git.corp:8443/x/y.git"), Some("git.corp:8443"));
        assert_eq!(host("https://git.corp/x/y.git"), None);
        assert_eq!(host("https://github.com.evil.io/o/r.git"), None);
        assert_eq!(host("http://github.com/o/r.git"), None);
        assert_eq!(host("git@github.com:o/r.git"), None);
    }

    #[test]
    fn old_files_keep_one_account_per_provider() {
        let a = |provider, host: &str| Account {
            provider,
            host: host.into(),
            username: "u".into(),
        };
        let kept = one_per_provider(vec![
            a(Provider::GitLab, "one.dev"),
            a(Provider::GitHub, "github.com"),
            a(Provider::GitLab, "two.dev"),
        ]);
        assert_eq!(
            kept,
            vec![
                a(Provider::GitHub, "github.com"),
                a(Provider::GitLab, "two.dev")
            ]
        );
        assert_eq!(
            would_replace(&kept, Provider::GitLab).map(|a| a.host.as_str()),
            Some("two.dev")
        );
    }

    #[test]
    fn origins() {
        assert_eq!(
            https_origin("https://oauth2@GitLab.acme.dev:8443/g/r.git").as_deref(),
            Some("https://gitlab.acme.dev:8443")
        );
        assert_eq!(
            https_origin("https://acme.dev/gitlab/g/r.git").as_deref(),
            Some("https://acme.dev")
        );
        assert_eq!(https_origin("http://acme.dev/r.git"), None);
        assert_eq!(https_origin("git@acme.dev:r.git"), None);
    }

    /// The env from `cli_credential_env` makes the real `git` answer with the
    /// account token for that server, ahead of the user's own helper (which
    /// stands in for Git Credential Manager), and leaves other servers alone.
    #[test]
    fn cli_env_overrides_user_helper_for_that_server_only() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let gitconfig = tmp.path().join("gitconfig");
        std::fs::write(
            &gitconfig,
            "[credential]\n\thelper = \"!f() { test \\\"$1\\\" = get && echo username=helper-user && echo password=from-user-helper; }; f\"\n",
        )
        .unwrap();
        let fill = |url: &str, env: &[(String, String)]| {
            let mut c = Command::new("git");
            c.args(["credential", "fill"])
                .env("GIT_CONFIG_GLOBAL", &gitconfig)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env_remove("GIT_CONFIG_COUNT")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            for (k, v) in env {
                c.env(k, v);
            }
            let mut child = c.spawn().unwrap();
            writeln!(child.stdin.take().unwrap(), "url={url}\n").unwrap();
            String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
        };
        let env = credential_env(
            "https://gitlab.acme.dev",
            "oauth2",
            "test-token-not-real",
            None,
        );
        let out = fill("https://gitlab.acme.dev/team/app.git", &env);
        assert!(out.contains("username=oauth2"), "{out}");
        assert!(out.contains("password=test-token-not-real"), "{out}");
        let out = fill("https://github.com/o/r.git", &env);
        assert!(out.contains("password=from-user-helper"), "{out}");
        // Config the user already passes through GIT_CONFIG_COUNT is kept.
        let env = credential_env("https://gitlab.acme.dev", "oauth2", "t", Some("3".into()));
        assert_eq!(env[0], ("GIT_CONFIG_COUNT".into(), "5".into()));
        assert_eq!(env[1].0, "GIT_CONFIG_KEY_3");
    }

    #[test]
    fn parses_api_json() {
        let gh = r#"[{"full_name":"a/b","clone_url":"https://github.com/a/b.git",
            "ssh_url":"git@github.com:a/b.git","description":null,"private":true,
            "fork":false,"pushed_at":"2026-01-01T00:00:00Z","extra":1}]"#;
        let v: Vec<GhRepo> = serde_json::from_str(gh).unwrap();
        let r = RemoteRepo::from(v.into_iter().next().unwrap());
        assert_eq!(r.full_name, "a/b");
        assert!(r.private);
        assert_eq!(r.short_name(), "b");

        let gl = r#"[{"id":1,"path_with_namespace":"team/sub/app",
            "http_url_to_repo":"https://gitlab.acme.dev/team/sub/app.git",
            "ssh_url_to_repo":"git@gitlab.acme.dev:team/sub/app.git",
            "description":"","visibility":"internal",
            "forked_from_project":{"id":9},"last_activity_at":"2026-02-02T00:00:00Z"}]"#;
        let v: Vec<GlProject> = serde_json::from_str(gl).unwrap();
        let r = RemoteRepo::from(v.into_iter().next().unwrap());
        assert_eq!(r.short_name(), "app");
        assert!(r.private && r.fork);
        assert_eq!(r.description, None);
    }

    #[test]
    fn accounts_file_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: tests in this module that touch the env run in this one test.
        unsafe { std::env::set_var("GITRUST_CONFIG_DIR", tmp.path()) };
        let acct = Account {
            provider: Provider::GitLab,
            host: "gitlab.acme.dev".into(),
            username: "alice".into(),
        };
        assert_eq!(remember(&acct).unwrap(), None);
        remember(&Account {
            username: "alice2".into(),
            ..acct.clone()
        })
        .unwrap();
        let all = saved_accounts();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].username, "alice2");

        // One GitLab account for all GitLab servers: another server replaces it.
        let other = Account {
            provider: Provider::GitLab,
            host: "gitlab.com".into(),
            username: "bob".into(),
        };
        let replaced = remember(&other).unwrap();
        assert_eq!(replaced.map(|a| a.host), Some("gitlab.acme.dev".into()));
        let gh = Account {
            provider: Provider::GitHub,
            host: GITHUB_HOST.into(),
            username: "octo".into(),
        };
        assert_eq!(remember(&gh).unwrap(), None);
        assert_eq!(saved_accounts(), vec![other.clone(), gh.clone()]);
        assert_eq!(signed_in(Provider::GitLab), Some(other.clone()));
        let body = std::fs::read_to_string(tmp.path().join("accounts.json")).unwrap();
        assert!(!body.to_lowercase().contains("token"));
        assert!(body.contains(r#""provider": "gitlab""#));
        forget(&other).unwrap();
        forget(&gh).unwrap();
        assert!(saved_accounts().is_empty());
    }
}
