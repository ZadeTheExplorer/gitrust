# gitrust

A fast git client written in Rust, in two flavours that share one git core:

- **`gitrust`**: desktop app (egui, GPU-rendered)
- **`gitrust-tui`**: terminal app you can drive entirely with the mouse (or keyboard)

---

## Desktop app

A fast desktop git client. It follows the familiar
"changes → commit → sync" workflow of GUI git clients, with a native
GPU-rendered UI and all git work done off the UI thread.

![gitrust screenshot](docs/screenshot.png)

![history view](docs/history.png)

![compare view](docs/gui-compare.png)

## Features (MVP)

- **Repositories**: add existing repos (folder picker, pasted path, or `gitrust <path>`), create new ones, switch between them. The list is remembered.
- **Changes**: every changed file with a checkbox. Checked files go into the commit, unchecked ones stay local. Right-click a file to discard its changes or copy its path.
- **Line and hunk picking**: click a line or a hunk header in the diff to leave it out of (or put it back into) the commit. A partly included file shows a `–` in its checkbox. Picking is instant: nothing is written until you commit, and then only the partly picked files are re-diffed. If a file changes on disk after you picked lines, its picks are cleared and it is unchecked, so you never commit lines you didn't see.
- **Diff view**: HEAD → working tree, with line numbers. Long diffs scroll smoothly because only visible rows are drawn.
- **Commit**: summary + description, `Ctrl/⌘ + Enter` to commit. **Amend** the last commit (message and/or files) and **Undo** it (changes go back to your working tree, message back in the commit box). Both are disabled once the commit is pushed.
- **History**: commit list for the current branch (paged 500 at a time), with each commit's files and diffs. Right-click to copy a SHA.
- **Compare**: the Compare tab compares any two branches (local or remote). Pick a base and a compare branch, or swap them, and see commits ahead/behind, changed files with `+/−` line counts, each file's diff, and both sides' commits. The compare side follows the checked-out branch until you pick one. Right-click a branch in the branch list and choose "Compare with …" to jump there. Uses the merge base like a pull request does.
- **Stash**: stash all changes (including new files), then restore or discard from the sidebar.
- **Clone**: from any URL, type GitHub shorthand like `owner/repo`, or pick from your repositories on a signed-in account ("From account" tab).
- **Accounts**: sign in to GitHub and to GitLab (gitlab.com or a self-hosted server) from the Accounts window. See [Accounts and sign-in](#accounts-and-sign-in).
- **Branches**: filterable list of local and remote branches, switch (a remote branch becomes a tracking local branch), create from the current branch.
- **Sync**: one button that offers Publish / Pull / Push / Fetch based on ahead/behind counts, plus a separate Fetch.
- Refreshes on window focus, every 10 s while focused, and on `F5` / `Ctrl+R`.

## Why it's fast

- **egui (eframe + wgpu)**: immediate-mode UI rendered on the GPU. No DOM, no JS runtime, single small native binary. Picked over iced (more ceremony for a tool-heavy UI) and Slint (markup + licence considerations).
- **git2 (libgit2, vendored)**: status, diff, index, commit, branch, fetch, push and merge in-process; no `git` subprocess per refresh. `gix` is faster for some reads but does not yet cover push/merge/index writes.
- **Background workers**: the UI sends jobs to worker threads and gets results over a channel (`crates/core/src/worker.rs`). Stale status/diff results are dropped by generation number, so the UI never waits on git.
- **Virtualised lists**: file list and diff use `show_rows`, so 100k-file change sets and 50k-line diffs stay responsive.

Rough numbers on a 4-core container: status of a 40,000-file repo with 2,000 modified files takes ~115 ms (on a worker thread); `git status` takes ~85 ms.

## Performance log

Both apps write timings to a log file so slowdowns can be investigated (and compared with other clients) after the fact.

- **Where**: `%LOCALAPPDATA%\gitrust\logs` on Windows, `~/.local/state/gitrust/logs` on Linux, `~/Library/Logs/gitrust` on macOS. Files are `gitrust-gui.log` and `gitrust-tui.log`. The TUI's Help (`?`) and the GUI's status bar show the folder.
- **Change it**: `--log-dir <DIR>` on either app, or `GITRUST_LOG_DIR`. Turn it off with `--no-log` or `GITRUST_LOG=off`.
- **Rotation**: a file rolls over at 5 MB; 4 old files are kept (`gitrust-tui.1.log` … `.4.log`), so at most 25 MB per app.
- **Format**: one tab-separated line per record: UTC time, category, name, milliseconds, details.

```text
2026-12-20T16:53:37.151Z  job    snapshot     50.7  run=3.2 spawn=0.2 wait=47.3 handle=0.0 ok files=8 branches=2 repo=gitrust
2026-12-20T16:53:37.100Z  ui     action:Refresh  0.1
2026-12-20T16:53:41.105Z  frame  summary      -     frames=11 window_s=7 mean=0.5 p50=0.4 p95=0.9 max=0.9
```

  - `job`: every git job, total time from the click/key to the UI having applied the result. `run` = git work on the worker thread, `wait` = result waiting for the UI to pick it up, `handle` = UI processing.
  - `ui`: TUI actions (every click and key that maps to an action); raw key/mouse handling only when slower than 8 ms. Key codes and typed text are never logged.
  - `frame`: frames slower than 16 ms one by one, plus a once-a-minute summary. GUI frame time is egui's CPU time per frame (UI + tessellation + render submit).
  - `startup first_frame`: process start to the first frame on screen.
- **Cost**: logging calls do a `format!` and a non-blocking channel send (~0.6 µs measured); file writes happen on a separate thread. If that thread falls behind, lines are dropped and counted (`dropped_lines` on the `session end` line) instead of slowing the UI.

Tip: `cut -f2-4 gitrust-tui.log | sort -t$'\t' -k3 -n -r | head` lists the slowest records.

## Authentication

Fetch/pull/push try, in order: ssh-agent, `~/.ssh/id_ed25519|id_ecdsa|id_rsa`, your git credential helper (e.g. Git Credential Manager). If libgit2 still can't authenticate or reach the remote, gitrust retries the operation with your installed `git` CLI, so anything that works in your terminal works here.

## Build

```sh
cargo run --release -p gitrust          # desktop app (or: -- /path/to/repo)
cargo run --release -p gitrust-tui      # terminal app
cargo test --workspace
```

Linux needs the usual windowing libs at runtime (`libxkbcommon-x11`, Vulkan or GL drivers) and OpenSSL headers to build (`libssl-dev`).

### Windows exe

The **Windows build** workflow runs only when started by hand: Actions → Windows build → Run workflow, then pick a branch. It produces a portable `gitrust.exe` (and `gitrust-tui.exe` once the TUI is in the tree) as run artifacts. The exe has the C runtime, libgit2 and libssh2 linked in, so it runs on a clean Windows 10/11 machine with nothing to install. Windows SmartScreen will warn on first launch because the exe is unsigned.

Tick **tui_installer** when starting the run to also get `gitrust-tui-setup-<version>.exe`. It installs per user into `%LOCALAPPDATA%\Programs\gitrust-tui` with no admin prompt, adds that folder to your user PATH, and registers an uninstaller. On machines with application control (AppLocker, WDAC, Intune allowlists) neither the installer nor the portable exe gets past policy unless IT approves it.

## Layout

Cargo workspace:

| Path | Purpose |
| --- | --- |
| `crates/core` (`gitrust-core`) | No UI code. `git_ops.rs` (status, diff, commit, branches, fetch/pull/push), `compare.rs` (branch comparison, log), `clone.rs` (clone, folder import), `ide.rs` (editor launch), `state.rs` (TUI settings file), `accounts.rs` (GitHub/GitLab sign-in, token lookup, repo list, HTTPS token for git), `worker.rs` (background jobs) |
| `crates/gui` (`gitrust`) | Desktop app: `app.rs` UI, `theme.rs` "Temper" theme and fonts. `assets/fonts` holds Recursive Sans and Mono (static instances) (SIL Open Font License, see `OFL.txt`) |
| `crates/tui` (`gitrust-tui`) | Terminal app: `app.rs` state + input, `ui.rs` rendering + click regions, `tests.rs` end-to-end click tests |

---

## Terminal app (`gitrust-tui`)

![gitrust-tui compare view](docs/tui-compare.png)

```sh
gitrust-tui            # opens the repo containing the current folder
gitrust-tui ~/code/x   # or any path inside a repo
gitrust-tui --repos    # start in the repository browser
```

**Everything is clickable**: buttons, tabs, list rows, checkboxes. The wheel scrolls lists and diffs, double-click opens/checks out, and every action also has a key (`?` shows them).

- **Open from any folder.** Inside a repo (or any subfolder) it opens that repo. Elsewhere it asks: open your last repo, go to the repo browser, or `git init` here. Tick "Remember my choice" to skip the question next time (change it in Settings).
- **Header names are links.** Click the repo name (or press `o`) for a dropdown of your repos and click one to switch to it. Click the branch name to go to the Branches tab.
- **Repo browser**: your repos, most recently opened first, with a filter. Add an existing repo, **import a whole folder** (finds every repo up to 4 levels deep), **clone by URL** (GitHub, GitLab, anything), or **clone from account** from a filterable list of your GitHub or GitLab repos (HTTPS or SSH, Shift+Tab switches account). Sign in from Settings.
- **Changes**: tick which files go into the commit, see the diff, write a summary, commit. To commit only some lines, press `→` (or click a line) to move into the diff, then `space` toggles the line under the cursor, `a` the whole hunk, `[` `]` jump between hunks. Clicking a `[x]` box in the diff does the same.
- **Branches**: check out (double-click), create, or "Compare with current".
- **Compare**: pick any base and compare ref (branch, remote branch, tag, sha), swap them, and see commits ahead/behind, files changed with `+/−` line counts and a size bar, and the diff of each file. Uses the merge base like a pull request does, so changes that only landed on the base don't show up as removals.
- **History**: the last 1,000 commits on HEAD.
- **Open in IDE** (`e`): the selected file (at its first changed line) or the repo. Uses the editor in Settings, else `$GITRUST_EDITOR`, else the first of VS Code, Cursor, Zed, Windsurf, Sublime, IntelliJ/RustRover, Fleet found on `PATH`, else the OS default app. Terminal editors (vim, nvim, helix, nano…) run in place: the TUI suspends and comes back when you quit them.

### Credentials and security

gitrust stores **no passwords or tokens in its own files**.

- **git auth** (clone/fetch/pull/push): ssh-agent, your `~/.ssh` keys, your git credential helper (e.g. Git Credential Manager, `gh auth setup-git`), and then the token of a signed-in account for that server (HTTPS only). If libgit2 can't authenticate, the operation is retried with your `git` CLI, so anything that works in your terminal works here.
- **Account tokens**: see below. They live in the OS keychain or come from env vars / the gh and glab CLIs.
- The settings file (`~/.config/gitrust/tui-state.json` on Linux, the platform config dir elsewhere; override with `GITRUST_CONFIG_DIR`) only holds repo paths, the last repo, and preferences.

### Accounts and sign-in

Both apps sign in to **GitHub** (github.com) and **GitLab** (gitlab.com or a self-hosted server such as `gitlab.example.com`, `gitlab.example.com:8443` or `example.com/gitlab`). Signing in lets you list and clone your repositories, and lets HTTPS pull/push use the account's token when ssh-agent and your credential helper have nothing.

Sign-in uses a **personal access token**, checked against the server before it's saved:

| | Token lookup, first hit wins | Scopes |
|---|---|---|
| GitHub | `GITHUB_TOKEN` / `GH_TOKEN`, `gh auth token`, OS keychain (`gitrust` / `github.com`) | classic `repo`, or fine-grained Contents read/write + Metadata read |
| GitLab | `GITLAB_TOKEN` (when `GITLAB_HOST` matches, or gitlab.com if unset), `glab config get token --host <host>`, OS keychain (`gitrust` / `<host>`) | `read_api`, `read_repository`, `write_repository` |

- "Use gh / glab" adopts an existing CLI or env-var login without pasting anything.
- The account list (`accounts.json` in the config folder: provider, host, username) holds no secrets and is shared by the desktop app and the TUI.
- Requests go over HTTPS only and trust your **OS certificate store**, so a company GitLab signed by an internal CA works once that CA is installed system-wide.
- No OS keychain (e.g. headless Linux without Secret Service): use `GITLAB_TOKEN`/`GITLAB_HOST`, `GITHUB_TOKEN`, or the gh/glab CLIs instead. gitrust won't fall back to a file.
- Sign out removes the account and gitrust's keychain entry. Logins owned by env vars or gh/glab stay until you remove them there.
- Browser (OAuth) sign-in isn't supported: it needs an OAuth app registered per server.

Why not SQLite for credentials: a token in a local database file is readable by any process running as you and ends up in backups. Encrypting it means storing the key somewhere, which brings you back to the keychain anyway.

## Not yet

TUI: commit inspector, undo, stash (in the core; desktop-only so far). Both: partial (line/hunk) staging, merge-conflict UI, revert / cherry-pick, tags, PR/MR creation.
