//! "View on web": the browser page of a repository, worked out from its
//! remote URL, and opening it in the default browser.
//!
//! Works for any host that serves the repository page at
//! `https://<host>/<path-without-.git>`: GitHub, GitLab (gitlab.com or
//! self-hosted, nested groups included), Gitea/Forgejo, Bitbucket.
//! Credentials in HTTPS remotes are never copied into the page URL.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use git2::Repository;

/// The remote `snapshot` links to: the current branch's upstream remote,
/// else `origin`, else the first remote.
pub fn pick_remote(repo: &Repository, head_branch: Option<&str>) -> Option<String> {
    if let Some(b) = head_branch
        && let Ok(buf) = repo.branch_upstream_remote(&format!("refs/heads/{b}"))
        && let Ok(name) = buf.as_str()
        && !name.is_empty()
        && name != "."
    {
        return Some(name.to_string());
    }
    let names = repo.remotes().ok()?;
    let names: Vec<String> = names.iter().flatten().map(str::to_string).collect();
    names
        .iter()
        .find(|n| *n == "origin")
        .or_else(|| names.first())
        .cloned()
}

/// Web page of the repository behind `repo`'s remote, if it has one that
/// points at a web host. Cheap: reads config, and runs `ssh -G` at most
/// once per SSH host alias for the life of the process.
pub fn repo_web_url(repo: &Repository, head_branch: Option<&str>) -> Option<String> {
    let name = pick_remote(repo, head_branch)?;
    let remote = repo.find_remote(&name).ok()?;
    let url = remote.url().ok()?;
    web_url_with(url, resolve_ssh_alias)
}

/// Web page for a remote URL, without resolving SSH host aliases.
pub fn web_url(remote_url: &str) -> Option<String> {
    web_url_with(remote_url, |h| h.to_string())
}

/// Parsed pieces of a remote URL.
struct Parts<'a> {
    ssh: bool,
    /// `https` / `http` for HTTP remotes.
    scheme: &'a str,
    host: &'a str,
    /// Kept for HTTP remotes only; an SSH port says nothing about the web port.
    port: Option<&'a str>,
    path: &'a str,
}

fn parse(url: &str) -> Option<Parts<'_>> {
    let url = url.trim();
    if let Some((scheme, rest)) = url.split_once("://") {
        let scheme_l = scheme.to_ascii_lowercase();
        let ssh = match scheme_l.as_str() {
            "ssh" | "git+ssh" | "ssh+git" | "git" => true,
            "http" | "https" => false,
            _ => return None, // file://, ext::, …
        };
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        // Drop `user[:password]@`; the password may be a token.
        let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let (host, port) = split_port(hostport);
        // ssh://host/~user/repo is a home-relative path with no web page.
        if path.starts_with('~') {
            return None;
        }
        return Some(Parts {
            ssh,
            scheme: if ssh {
                "https"
            } else if scheme_l == "http" {
                "http"
            } else {
                "https"
            },
            host,
            port: if ssh { None } else { port },
            path,
        });
    }
    // scp-like: [user@]host:path. Not a Windows drive (`C:\…`) or a local
    // path that happens to contain a colon after a slash.
    let (left, path) = url.split_once(':')?;
    if left.is_empty() || left.contains('/') || left.contains('\\') || left.len() == 1 {
        return None;
    }
    let host = left.rsplit_once('@').map_or(left, |(_, h)| h);
    let path = path.trim_start_matches('/');
    if path.starts_with('~') {
        return None;
    }
    Some(Parts {
        ssh: true,
        scheme: "https",
        host,
        port: None,
        path,
    })
}

fn split_port(hostport: &str) -> (&str, Option<&str>) {
    // [ipv6]:port
    if let Some(rest) = hostport.strip_prefix('[')
        && let Some((h, tail)) = rest.split_once(']')
    {
        return (h, tail.strip_prefix(':').filter(|p| !p.is_empty()));
    }
    match hostport.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, Some(p)),
        Some((h, "")) => (h, None),
        _ => (hostport, None),
    }
}

fn web_url_with(remote_url: &str, resolve: impl Fn(&str) -> String) -> Option<String> {
    let p = parse(remote_url)?;
    let mut host = if p.ssh {
        resolve(p.host)
    } else {
        p.host.to_string()
    };
    host = host.to_ascii_lowercase();
    // GitHub's SSH-over-443 endpoint; the web is on github.com.
    if p.ssh && host == "ssh.github.com" {
        host = "github.com".into();
    }
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._:".contains(&b))
    {
        return None;
    }
    let path = p.path.split(['?', '#']).next().unwrap_or("");
    let path = path.trim_matches('/');
    let path = path
        .strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/');
    if path.is_empty() || path.contains("..") || path.chars().any(char::is_whitespace) {
        return None;
    }
    let host = if host.contains(':') {
        format!("[{host}]") // bare IPv6
    } else {
        host
    };
    let port = p.port.map(|p| format!(":{p}")).unwrap_or_default();
    Some(format!("{}://{host}{port}/{path}", p.scheme))
}

/// An SSH `Host` alias (e.g. `github-work` from `~/.ssh/config`) mapped to
/// its real `HostName`, via `ssh -G`. Hosts with a dot are taken as real.
fn resolve_ssh_alias(host: &str) -> String {
    if host.contains('.') || host.contains(':') || host == "localhost" {
        return host.to_string();
    }
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(h) = cache.lock().ok().and_then(|c| c.get(host).cloned()) {
        return h;
    }
    let resolved = ssh_hostname(host)
        .or_else(|| {
            let text =
                std::fs::read_to_string(dirs::home_dir()?.join(".ssh").join("config")).ok()?;
            config_hostname(&text, host)
        })
        .unwrap_or_else(|| host.to_string());
    if let Ok(mut c) = cache.lock() {
        c.insert(host.to_string(), resolved.clone());
    }
    resolved
}

fn ssh_hostname(alias: &str) -> Option<String> {
    if alias.starts_with('-') || crate::ide::which("ssh").is_none() {
        return None;
    }
    let out = Command::new("ssh")
        .args(["-G", alias])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("hostname "))
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
}

/// Fallback for when `ssh` is not installed: the `HostName` of a plain
/// (non-wildcard) `Host` block in an OpenSSH config. No `Include`/`Match`.
fn config_hostname(config: &str, alias: &str) -> Option<String> {
    let mut in_block = false;
    for line in config.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(|c: char| c.is_whitespace() || c == '=') else {
            continue;
        };
        let value = value.trim_start_matches(|c: char| c.is_whitespace() || c == '=');
        match key.to_ascii_lowercase().as_str() {
            "host" => in_block = value.split_whitespace().any(|h| h == alias),
            "match" => in_block = false,
            "hostname" if in_block => return Some(value.trim().to_string()),
            _ => {}
        }
    }
    None
}

/// Opens an `http(s)` URL in the default browser without waiting.
pub fn open_in_browser(url: &str) -> Result<String, String> {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://"))
        || url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '"')
    {
        return Err(format!("Not a web address: {url}"));
    }
    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        // Not `cmd /C start`: cmd would treat `&` in the URL as a separator.
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else {
        Command::new("xdg-open")
    };
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
        .map(|_| format!("Opened {url}"))
        .map_err(|e| format!("Could not open the browser: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_https_and_ssh() {
        let want = Some("https://github.com/ZadeTheExplorer/gitrust".to_string());
        assert_eq!(
            web_url("https://github.com/ZadeTheExplorer/gitrust.git"),
            want
        );
        assert_eq!(web_url("https://github.com/ZadeTheExplorer/gitrust"), want);
        assert_eq!(web_url("https://github.com/ZadeTheExplorer/gitrust/"), want);
        assert_eq!(web_url("git@github.com:ZadeTheExplorer/gitrust.git"), want);
        assert_eq!(web_url("github.com:ZadeTheExplorer/gitrust"), want);
        assert_eq!(
            web_url("ssh://git@github.com/ZadeTheExplorer/gitrust.git"),
            want
        );
        assert_eq!(
            web_url("ssh://git@ssh.github.com:443/ZadeTheExplorer/gitrust.git"),
            want
        );
        assert_eq!(
            web_url("git://github.com/ZadeTheExplorer/gitrust.git"),
            want
        );
        assert_eq!(
            web_url("  git@GitHub.com:ZadeTheExplorer/gitrust.git\n"),
            want
        );
    }

    #[test]
    fn self_hosted_gitlab_with_groups_and_ports() {
        assert_eq!(
            web_url("git@gitlab.corp.example:team/sub/app.git").as_deref(),
            Some("https://gitlab.corp.example/team/sub/app")
        );
        // The SSH port is not the web port.
        assert_eq!(
            web_url("ssh://git@gitlab.corp.example:2222/team/app.git").as_deref(),
            Some("https://gitlab.corp.example/team/app")
        );
        // An HTTP(S) port and a sub-path install are kept.
        assert_eq!(
            web_url("https://gitlab.corp.example:8443/gitlab/team/app.git").as_deref(),
            Some("https://gitlab.corp.example:8443/gitlab/team/app")
        );
        assert_eq!(
            web_url("http://10.0.0.5/team/app.git").as_deref(),
            Some("http://10.0.0.5/team/app")
        );
    }

    #[test]
    fn credentials_never_reach_the_page_url() {
        assert_eq!(
            web_url("https://oauth2:glpat-SECRET@gitlab.corp.example/team/app.git").as_deref(),
            Some("https://gitlab.corp.example/team/app")
        );
        assert_eq!(
            web_url("https://x-access-token:ghp_SECRET@github.com/o/r.git").as_deref(),
            Some("https://github.com/o/r")
        );
    }

    #[test]
    fn local_and_odd_remotes_have_no_page() {
        for url in [
            "/srv/git/repo.git",
            "../other",
            "file:///srv/git/repo.git",
            r"C:\repos\thing",
            "C:/repos/thing",
            "ext::ssh -i key host path",
            "git@github.com:",
            "ssh://host/~me/repo.git",
            "host:~/repo.git",
            "",
        ] {
            assert_eq!(web_url(url), None, "{url}");
        }
    }

    #[test]
    fn ssh_aliases_go_through_the_resolver() {
        let r = |h: &str| {
            if h == "github-work" {
                "github.com".to_string()
            } else {
                h.to_string()
            }
        };
        assert_eq!(
            web_url_with("git@github-work:acme/api.git", r).as_deref(),
            Some("https://github.com/acme/api")
        );
        // HTTPS hosts are never resolved as SSH aliases.
        assert_eq!(
            web_url_with("https://github-work/acme/api.git", r).as_deref(),
            Some("https://github-work/acme/api")
        );
    }

    #[test]
    fn ssh_config_fallback() {
        let cfg = "Host *\n  User git\nCompression\n\nHost gh-work gh-alt\n  HostName github.com\n  IdentityFile ~/.ssh/work\nHost corp\n    hostname=gitlab.corp.example\n";
        assert_eq!(
            config_hostname(cfg, "gh-alt").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            config_hostname(cfg, "corp").as_deref(),
            Some("gitlab.corp.example")
        );
        assert_eq!(config_hostname(cfg, "nope"), None);
    }

    #[test]
    fn picks_upstream_then_origin_then_first() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        assert_eq!(repo_web_url(&repo, None), None);
        repo.remote("zeta", "git@gitlab.corp.example:t/zeta.git")
            .unwrap();
        assert_eq!(
            repo_web_url(&repo, None).as_deref(),
            Some("https://gitlab.corp.example/t/zeta")
        );
        repo.remote("origin", "https://github.com/o/r.git").unwrap();
        assert_eq!(
            repo_web_url(&repo, None).as_deref(),
            Some("https://github.com/o/r")
        );
        let mut cfg = repo.config().unwrap();
        cfg.set_str("branch.main.remote", "zeta").unwrap();
        cfg.set_str("branch.main.merge", "refs/heads/main").unwrap();
        assert_eq!(
            repo_web_url(&repo, Some("main")).as_deref(),
            Some("https://gitlab.corp.example/t/zeta")
        );
    }

    #[test]
    fn browser_refuses_non_web_urls() {
        assert!(open_in_browser("file:///etc/passwd").is_err());
        assert!(open_in_browser("https://x.example/a b").is_err());
        assert!(open_in_browser("javascript:alert(1)").is_err());
    }
}
