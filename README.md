# gitrust

A fast desktop git client written in Rust. It follows the familiar
"changes → commit → sync" workflow of GUI git clients, with a native
GPU-rendered UI and all git work done off the UI thread.

![gitrust screenshot](docs/screenshot.png)

![history view](docs/history.png)

## Features (MVP)

- **Repositories**: add existing repos (folder picker, pasted path, or `gitrust <path>`), create new ones, switch between them. The list is remembered.
- **Changes**: every changed file with a checkbox. Checked files go into the commit, unchecked ones stay local. Right-click a file to discard its changes or copy its path.
- **Diff view**: HEAD → working tree, with line numbers. Long diffs scroll smoothly because only visible rows are drawn.
- **Commit**: summary + description, `Ctrl/⌘ + Enter` to commit. **Amend** the last commit (message and/or files) and **Undo** it (changes go back to your working tree, message back in the commit box). Both are disabled once the commit is pushed.
- **History**: commit list for the current branch (paged 500 at a time), with each commit's files and diffs. Right-click to copy a SHA.
- **Stash**: stash all changes (including new files), then restore or discard from the sidebar.
- **Clone**: from any URL, or type GitHub shorthand like `owner/repo`.
- **Branches**: filterable list of local and remote branches, switch (a remote branch becomes a tracking local branch), create from the current branch.
- **Sync**: one button that offers Publish / Pull / Push / Fetch based on ahead/behind counts, plus a separate Fetch.
- Refreshes on window focus, every 10 s while focused, and on `F5` / `Ctrl+R`.

## Why it's fast

- **egui (eframe + wgpu)**: immediate-mode UI rendered on the GPU. No DOM, no JS runtime, single small native binary. Picked over iced (more ceremony for a tool-heavy UI) and Slint (markup + licence considerations).
- **git2 (libgit2, vendored)**: status, diff, index, commit, branch, fetch, push and merge in-process; no `git` subprocess per refresh. `gix` is faster for some reads but does not yet cover push/merge/index writes.
- **Background workers**: the UI sends jobs to worker threads and gets results over a channel (`src/worker.rs`). Stale status/diff results are dropped by generation number, so the UI never waits on git.
- **Virtualised lists**: file list and diff use `show_rows`, so 100k-file change sets and 50k-line diffs stay responsive.

Rough numbers on a 4-core container: status of a 40,000-file repo with 2,000 modified files takes ~115 ms (on a worker thread); `git status` takes ~85 ms.

## Authentication

Fetch/pull/push try, in order: ssh-agent, `~/.ssh/id_ed25519|id_ecdsa|id_rsa`, your git credential helper (e.g. Git Credential Manager). If libgit2 still can't authenticate or reach the remote, gitrust retries the operation with your installed `git` CLI, so anything that works in your terminal works here.

## Build

```sh
cargo run --release              # or: cargo run --release -- /path/to/repo
cargo test
```

Linux needs the usual windowing libs at runtime (`libxkbcommon-x11`, Vulkan or GL drivers) and OpenSSL headers to build (`libssl-dev`).

### Windows exe

The **Windows build** workflow runs only when started by hand: Actions → Windows build → Run workflow, then pick a branch. It produces a portable `gitrust.exe` (and `gitrust-tui.exe` once the TUI is in the tree) as run artifacts. The exe has the C runtime, libgit2 and libssh2 linked in, so it runs on a clean Windows 10/11 machine with nothing to install. Windows SmartScreen will warn on first launch because the exe is unsigned.

## Layout

| File | Purpose |
| --- | --- |
| `src/git_ops.rs` | All git operations (git2) + integration tests against temp repos and a local bare remote |
| `src/worker.rs` | Job/event types and background execution |
| `src/app.rs` | UI: toolbar, changes sidebar, commit box, diff view, popups |
| `src/theme.rs` | "Ember" dark theme |

## Not yet

Partial (line/hunk) staging, merge-conflict UI, revert / cherry-pick, tags, GitHub sign-in and PR integration.
