//! Opening a repository or file in the user's editor / IDE.
//!
//! Resolution order: the editor saved in gitrust's settings, then
//! `$GITRUST_EDITOR`, then the first known GUI editor found on `PATH`
//! (VS Code, Cursor, Zed, Sublime, IntelliJ, …), then the OS default
//! application for the path.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// GUI editors probed on `PATH`, in order.
pub const KNOWN_GUI_EDITORS: &[&str] = &[
    "code",
    "cursor",
    "zed",
    "windsurf",
    "subl",
    "idea",
    "rustrover",
    "fleet",
    "code-insiders",
];

/// Editors that take over the terminal; the TUI must suspend while they run.
const TERMINAL_EDITORS: &[&str] = &[
    "vi", "vim", "nvim", "hx", "helix", "nano", "micro", "kak", "emacs",
];

#[derive(Debug)]
pub struct Launch {
    pub command: Command,
    /// True when the editor runs inside this terminal (vim, helix, …).
    pub in_terminal: bool,
    /// Human-readable description, e.g. "code -g src/main.rs:12".
    pub label: String,
}

/// Finds an executable on `PATH` (honouring `PATHEXT` on Windows).
pub fn which(program: &str) -> Option<PathBuf> {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    let exts: Vec<OsString> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into())
            .split(';')
            .map(|e| OsString::from(e.to_ascii_lowercase()))
            .chain([OsString::new()])
            .collect()
    } else {
        vec![OsString::new()]
    };
    for dir in std::env::split_paths(&path) {
        for ext in &exts {
            let mut name = OsString::from(program);
            name.push(ext);
            let cand = dir.join(&name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Splits a configured editor string like `code --new-window` into words.
/// Quotes group words: `"C:\Program Files\Zed\zed.exe" --wait`.
pub fn split_command(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in s.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(ch),
            (None, c) if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            (_, c) => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn stem(program: &str) -> String {
    Path::new(program)
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Editor-specific arguments to open `target`, at `line` when given.
fn target_args(editor: &str, target: &Path, line: Option<u32>) -> Vec<String> {
    let t = target.to_string_lossy().into_owned();
    let Some(line) = line else { return vec![t] };
    match stem(editor).as_str() {
        "code" | "code-insiders" | "cursor" | "windsurf" | "codium" => {
            vec!["-g".into(), format!("{t}:{line}")]
        }
        "zed" | "subl" | "fleet" => vec![format!("{t}:{line}")],
        "idea" | "rustrover" | "clion" | "goland" | "pycharm" | "webstorm" => {
            vec!["--line".into(), line.to_string(), t]
        }
        "vi" | "vim" | "nvim" | "nano" | "micro" | "kak" | "emacs" => vec![format!("+{line}"), t],
        "hx" | "helix" => vec![format!("{t}:{line}")],
        _ => vec![t],
    }
}

fn base_command(program: &Path) -> Command {
    // On Windows, editor shims like `code.cmd` must go through cmd.exe.
    #[cfg(windows)]
    {
        let ext = program
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase());
        if matches!(ext.as_deref(), Some("cmd" | "bat")) {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(program);
            return c;
        }
    }
    Command::new(program)
}

/// The OS "open with default app" command for a path.
fn os_open(target: &Path) -> Launch {
    let (prog, pre): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("open", &[])
    } else if cfg!(windows) {
        ("explorer", &[])
    } else {
        ("xdg-open", &[])
    };
    let mut command = Command::new(prog);
    command.args(pre).arg(target);
    Launch {
        command,
        in_terminal: false,
        label: format!("{prog} {}", target.display()),
    }
}

/// Builds the command to open `target` (a repo folder or a file).
/// `configured` is the editor saved in settings, if any.
pub fn plan(configured: Option<&str>, target: &Path, line: Option<u32>) -> Launch {
    let from_env = std::env::var("GITRUST_EDITOR").ok();
    let chosen = configured
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or(from_env.filter(|s| !s.trim().is_empty()))
        .or_else(|| {
            KNOWN_GUI_EDITORS
                .iter()
                .find(|e| which(e).is_some())
                .map(|e| e.to_string())
        });
    let Some(chosen) = chosen else {
        return os_open(target);
    };
    let words = split_command(&chosen);
    let Some((prog, extra)) = words.split_first() else {
        return os_open(target);
    };
    let resolved = which(prog).unwrap_or_else(|| PathBuf::from(prog));
    let args = target_args(prog, target, line);
    let mut command = base_command(&resolved);
    command.args(extra).args(&args);
    Launch {
        command,
        in_terminal: TERMINAL_EDITORS.contains(&stem(prog).as_str()),
        label: std::iter::once(prog.clone())
            .chain(extra.iter().cloned())
            .chain(args)
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Starts a GUI editor without waiting for it and detached from our stdio.
pub fn spawn_detached(mut launch: Launch) -> Result<String, String> {
    launch
        .command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    launch
        .command
        .spawn()
        .map(|_| format!("Opened: {}", launch.label))
        .map_err(|e| format!("Could not run `{}`: {e}", launch.label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_commands() {
        assert_eq!(split_command("code --new-window"), ["code", "--new-window"]);
        assert_eq!(
            split_command(r#""C:\Program Files\Zed\zed.exe" --wait"#),
            [r"C:\Program Files\Zed\zed.exe", "--wait"]
        );
    }

    #[test]
    fn line_arguments_per_editor() {
        let f = Path::new("src/main.rs");
        assert_eq!(target_args("code", f, Some(12)), ["-g", "src/main.rs:12"]);
        assert_eq!(target_args("/usr/bin/zed", f, Some(3)), ["src/main.rs:3"]);
        assert_eq!(
            target_args("idea", f, Some(7)),
            ["--line", "7", "src/main.rs"]
        );
        assert_eq!(target_args("nvim", f, Some(9)), ["+9", "src/main.rs"]);
        assert_eq!(target_args("code", f, None), ["src/main.rs"]);
    }

    #[test]
    fn configured_editor_wins_and_terminal_editors_are_flagged() {
        let l = plan(Some("nvim -p"), Path::new("a.txt"), Some(2));
        assert!(l.in_terminal);
        assert_eq!(l.label, "nvim -p +2 a.txt");
        let l = plan(Some("my-ide"), Path::new("/repo"), None);
        assert!(!l.in_terminal);
        assert_eq!(l.label, "my-ide /repo");
    }
}
