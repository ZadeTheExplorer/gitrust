//! End-to-end tests: real git repos, a virtual terminal, simulated clicks.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gitrust_core::accounts::Provider;
use gitrust_core::git_ops::{self, commit, create_branch, init};
use gitrust_core::state::AppState;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use crate::app::{Action, App, HistPane, ListId, Modal, Screen, Side, Tab};
use crate::ui;
use gitrust_core::partial::Check;

fn repo(dir: &Path) -> PathBuf {
    let root = init(dir).unwrap();
    let r = git2::Repository::open(&root).unwrap();
    let mut cfg = r.config().unwrap();
    cfg.set_str("user.name", "T").unwrap();
    cfg.set_str("user.email", "t@example.com").unwrap();
    fs::write(root.join("a.txt"), "1\n2\n3\n").unwrap();
    commit(&root, &["a.txt".into()], "base commit", false).unwrap();
    root
}

struct Harness {
    app: App,
    term: Terminal<TestBackend>,
}

impl Harness {
    fn new(state: AppState) -> Self {
        Self {
            app: App::new(state, None),
            term: Terminal::new(TestBackend::new(140, 40)).unwrap(),
        }
    }

    fn draw(&mut self) {
        let app = &mut self.app;
        self.term.draw(|f| ui::draw(f, app)).unwrap();
    }

    fn screen(&mut self) -> String {
        self.draw();
        let buf = self.term.backend().buffer();
        let mut s = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    fn wait(&mut self, what: &str, cond: impl Fn(&App) -> bool) {
        let start = Instant::now();
        while !cond(&self.app) {
            self.app.pump();
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        self.draw();
    }

    /// Clicks the centre of the topmost region whose action matches.
    fn click(&mut self, pred: impl Fn(&Action) -> bool) {
        self.draw();
        let (r, _) = self
            .app
            .hits
            .iter()
            .rev()
            .find(|(_, a)| pred(a))
            .cloned()
            .unwrap_or_else(|| {
                panic!(
                    "no clickable region; hits: {:?}",
                    self.app.hits.iter().map(|h| &h.1).collect::<Vec<_>>()
                )
            });
        self.app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x + r.width / 2,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn typ(&mut self, s: &str) {
        for c in s.chars() {
            self.app
                .on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
    }
}

#[test]
fn click_through_changes_commit_and_compare() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    let main = git2::Repository::open(&root)
        .unwrap()
        .head()
        .unwrap()
        .shorthand()
        .unwrap()
        .to_string();
    create_branch(&root, "feature", true).unwrap();
    fs::write(root.join("a.txt"), "1\nTWO\n3\n").unwrap();
    fs::write(root.join("b.txt"), "new\n").unwrap();

    let mut h = Harness::new(AppState::default());
    h.app.open_repo(root.clone());
    h.wait("snapshot", |a| {
        a.snapshot.as_ref().is_some_and(|s| s.changes.len() == 2)
    });
    h.wait("diff", |a| a.diff.is_some());
    let s = h.screen();
    assert!(s.contains("2 of 2 files will be committed"), "{s}");
    assert!(s.contains("TWO"), "diff should show the edit:\n{s}");

    // Untick b.txt via its checkbox, write a summary, click Commit.
    let b_idx = h
        .app
        .snapshot
        .as_ref()
        .unwrap()
        .changes
        .iter()
        .position(|c| c.path == "b.txt")
        .unwrap();
    h.click(|a| *a == Action::ToggleFile(b_idx));
    assert_eq!(h.app.sel.file("b.txt"), Check::None);
    h.click(|a| *a == Action::FocusCommit);
    h.typ("feature edit");
    h.click(|a| *a == Action::Commit);
    h.wait("commit", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.changes.len() == 1)
    });
    assert_eq!(h.app.snapshot.as_ref().unwrap().changes[0].path, "b.txt");

    // Compare tab: default base is main, head is the current branch.
    h.click(|a| *a == Action::SetTab(Tab::Compare));
    assert_eq!(h.app.tab, Tab::Compare);
    h.wait("comparison", |a| {
        matches!(&a.comparison, Some(Ok(_))) && !a.cmp_loading
    });
    assert_eq!(h.app.cmp_base.as_deref(), Some(main.as_str()));
    assert_eq!(h.app.cmp_head.as_deref(), Some("feature"));
    h.wait("compare diff", |a| a.cmp_diff.is_some());
    let s = h.screen();
    assert!(s.contains("↑1 ahead"), "{s}");
    assert!(s.contains("+1 −1"), "{s}");
    assert!(s.contains("Files (1)"), "{s}");

    // Commits view lists the feature commit.
    h.click(|a| matches!(a, Action::SetCompareView(crate::app::CompareView::Commits)));
    let s = h.screen();
    assert!(s.contains("feature edit"), "{s}");

    // Swap sides: now 1 behind.
    h.click(|a| *a == Action::SwapSides);
    h.wait("swapped", |a| !a.cmp_loading);
    assert!(h.screen().contains("↓1 behind"));

    // Pick the base through the branch picker by typing a filter.
    h.click(|a| *a == Action::PickSide(Side::Base));
    assert!(matches!(h.app.modal, Some(Modal::BranchPicker { .. })));
    h.typ("feat");
    h.app
        .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(h.app.cmp_base.as_deref(), Some("feature"));
}

#[test]
fn double_click_branch_checks_it_out_and_wheel_scrolls() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    create_branch(&root, "other", false).unwrap();
    let mut h = Harness::new(AppState::default());
    h.app.open_repo(root.clone());
    h.wait("snapshot", |a| a.snapshot.is_some());
    h.click(|a| *a == Action::SetTab(Tab::Branches));
    let idx = h.app.branch_row_of("other").unwrap();
    h.click(|a| *a == Action::Select(ListId::Branches, idx));
    h.click(|a| *a == Action::Select(ListId::Branches, idx));
    h.wait("checkout", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| s.head_branch.as_deref() == Some("other"))
    });

    // Wheel over the history list moves its offset, not the selection.
    for i in 0..30 {
        fs::write(root.join("a.txt"), format!("{i}\n")).unwrap();
        commit(&root, &["a.txt".into()], &format!("c{i}"), false).unwrap();
    }
    h.click(|a| *a == Action::SetTab(Tab::History));
    h.wait(
        "log",
        |a| matches!(&a.history, Some(Ok(l)) if l.len() == 31),
    );
    h.draw();
    let (r, _) = *h
        .app
        .scrolls
        .iter()
        .find(|(_, id)| *id == crate::app::ScrollId::List(ListId::History))
        .unwrap();
    h.app.on_mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: r.x + 1,
        row: r.y + 1,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(h.app.history_sel.offset, 3);
    assert_eq!(h.app.history_sel.selected, 0);
}

static OPENED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn record_url(url: &str) -> Result<String, String> {
    OPENED.lock().unwrap().push(url.to_string());
    Ok(format!("Opened {url}"))
}

#[test]
fn view_on_web_opens_the_remote_page() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    let mut h = Harness::new(AppState::default());
    h.app.open_url = record_url;
    h.app.open_repo(root.clone());
    h.wait("snapshot", |a| a.snapshot.is_some());
    // No remote: the button is there but does nothing.
    assert!(h.screen().lines().next().unwrap().contains(" Web "));
    h.typ("w");
    assert!(OPENED.lock().unwrap().is_empty());

    git2::Repository::open(&root)
        .unwrap()
        .remote("origin", "git@gitlab.corp.example:team/sub/app.git")
        .unwrap();
    h.app.do_action(Action::Refresh);
    h.wait("web url", |a| {
        a.snapshot.as_ref().is_some_and(|s| s.web_url.is_some())
    });
    h.click(|a| *a == Action::OpenWeb);
    h.typ("w");
    assert_eq!(
        *OPENED.lock().unwrap(),
        ["https://gitlab.corp.example/team/sub/app"; 2]
    );
}

#[test]
fn branch_list_sections_times_and_search() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    let main = git2::Repository::open(&root)
        .unwrap()
        .head()
        .unwrap()
        .shorthand()
        .unwrap()
        .to_string();
    for name in ["feature/login", "feature/logout", "fix/typo"] {
        create_branch(&root, name, false).unwrap();
    }
    // Visiting a branch puts it in Recent.
    git_ops::checkout_branch(&root, "feature/login", false).unwrap();
    git_ops::checkout_branch(&root, &main, false).unwrap();

    let mut h = Harness::new(AppState::default());
    h.app.open_repo(root.clone());
    h.wait("snapshot", |a| a.snapshot.is_some());
    h.click(|a| *a == Action::SetTab(Tab::Branches));
    let screen = h.screen();
    for text in ["RECENT 2", "OTHER BRANCHES 2", "just now"] {
        assert!(screen.contains(text), "missing {text:?}:\n{screen}");
    }
    // The current branch is selected first; Down skips the header rows.
    assert_eq!(h.app.selected_branch().unwrap().name, main);
    key(&mut h, KeyCode::Down);
    assert_eq!(h.app.selected_branch().unwrap().name, "feature/login");
    key(&mut h, KeyCode::Down);
    assert!(h.app.selected_branch().unwrap().name.starts_with("f"));

    // Search: "/" focuses the box, typing narrows every section.
    key(&mut h, KeyCode::Char('/'));
    h.typ("LOGOUT");
    let screen = h.screen();
    assert!(screen.contains("Branches 1 of 4"), "{screen}");
    assert!(!screen.contains("fix/typo"));
    assert_eq!(h.app.selected_branch().unwrap().name, "feature/logout");
    h.typ("zzz");
    assert!(h.screen().contains("No branch matches"));
    assert!(h.app.selected_branch().is_none());

    // Esc clears it; clicking the box focuses it again.
    key(&mut h, KeyCode::Esc);
    assert!(h.app.branch_filter.value.is_empty());
    assert!(h.screen().contains("fix/typo"));
    h.click(|a| *a == Action::FocusBranchFilter);
    h.typ("typo");
    key(&mut h, KeyCode::Enter);
    h.wait("checkout from search", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| s.head_branch.as_deref() == Some("fix/typo"))
    });
}

#[test]
fn non_repo_folder_asks_and_remembers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(&tmp.path().join("r"));
    let plain = tmp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();

    let mut state = AppState::default();
    state.touch_repo(&root);
    let mut h = Harness::new(state);
    h.app.start_in(&plain, false);
    assert!(matches!(h.app.modal, Some(Modal::NoRepo { .. })));
    let s = h.screen();
    assert!(s.contains("Open last repo: r"), "{s}");

    h.click(|a| *a == Action::ToggleRemember);
    h.click(|a| *a == Action::NoRepoLast);
    assert_eq!(h.app.screen, Screen::Repo);
    assert_eq!(h.app.repo, Some(gitrust_core::state::normalize(&root)));
    assert_eq!(
        h.app.state.no_repo_action,
        gitrust_core::state::NoRepoAction::LastRepo
    );

    // Next start in a non-repo folder goes straight to the last repo.
    let mut h2 = Harness::new(h.app.state.clone());
    h2.app.start_in(&plain, false);
    assert!(h2.app.modal.is_none());
    assert_eq!(h2.app.repo, Some(gitrust_core::state::normalize(&root)));

    // A subfolder of a repo opens that repo.
    fs::create_dir_all(root.join("deep/er")).unwrap();
    let mut h3 = Harness::new(AppState::default());
    h3.app.start_in(&root.join("deep/er"), false);
    assert_eq!(
        h3.app.repo,
        git_ops::discover(&root)
            .ok()
            .map(|p| gitrust_core::state::normalize(&p))
    );
}

#[test]
fn repo_browser_import_and_clone_by_url() {
    let tmp = tempfile::tempdir().unwrap();
    let src = repo(&tmp.path().join("projects/alpha"));
    repo(&tmp.path().join("projects/nested/beta"));
    let state = AppState {
        clone_root: Some(tmp.path().join("clones")),
        ..Default::default()
    };
    let mut h = Harness::new(state);
    h.app.start_in(tmp.path(), true);
    let s = h.screen();
    assert!(s.contains("No repositories yet"), "{s}");

    // Import a folder: finds both repos.
    h.click(|a| *a == Action::ScanFolder);
    if let Some(Modal::Input { input, .. }) = &mut h.app.modal {
        input.clear();
        input.insert_str(tmp.path().join("projects").to_str().unwrap());
    }
    h.click(|a| *a == Action::ModalOk);
    h.wait("scan", |a| a.state.repos.len() == 2);

    // Clone by URL (a local path is a valid git URL).
    h.click(|a| *a == Action::CloneUrl);
    h.typ(src.to_str().unwrap());
    h.click(|a| *a == Action::ModalOk);
    let Some(Modal::Input { input, .. }) = &h.app.modal else {
        panic!("expected destination prompt")
    };
    assert!(input.value.ends_with("clones/alpha"), "{}", input.value);
    h.click(|a| *a == Action::ModalOk);
    h.wait("clone", |a| a.busy.is_none() && a.screen == Screen::Repo);
    assert!(tmp.path().join("clones/alpha/a.txt").exists());
    assert_eq!(h.app.state.repos.len(), 3);

    // Back in the browser, filter by name.
    h.click(|a| *a == Action::GoRepos);
    h.click(|a| *a == Action::FocusRepoFilter);
    h.typ("beta");
    assert_eq!(h.app.filtered_repos().len(), 1);
    let s = h.screen();
    assert!(s.contains("beta"), "{s}");
}

/// Sign in to a real (or mock) GitLab server, list projects and clone one
/// over HTTPS with the account's token. Opt-in, because it needs a server:
///
/// ```sh
/// GITRUST_TEST_GITLAB_HOST=gitlab.example.com GITRUST_TEST_GITLAB_TOKEN=glpat-… \
///   cargo test -p gitrust-tui gitlab_sign_in -- --ignored
/// ```
#[test]
#[ignore = "needs a GitLab server; see doc comment"]
fn gitlab_sign_in_list_and_clone() {
    let (Ok(host), Ok(token)) = (
        std::env::var("GITRUST_TEST_GITLAB_HOST"),
        std::env::var("GITRUST_TEST_GITLAB_TOKEN"),
    ) else {
        panic!("set GITRUST_TEST_GITLAB_HOST and GITRUST_TEST_GITLAB_TOKEN");
    };
    let tmp = tempfile::tempdir().unwrap();
    // SAFETY: opt-in test, run on its own.
    unsafe {
        std::env::set_var("GITRUST_CONFIG_DIR", tmp.path().join("cfg"));
        // The env-var login is the one path that needs no OS keychain.
        std::env::set_var("GITLAB_HOST", &host);
        std::env::set_var("GITLAB_TOKEN", &token);
    }
    let state = AppState {
        clone_root: Some(tmp.path().join("clones")),
        ..Default::default()
    };
    let mut h = Harness::new(state);
    h.app.start_in(tmp.path(), true);

    h.click(|a| *a == Action::Settings);
    h.click(|a| *a == Action::SignIn(Provider::GitLab));
    h.typ(&format!("https://{host}/"));
    h.click(|a| *a == Action::ModalOk);
    h.wait("sign-in", |a| {
        a.status
            .as_ref()
            .is_some_and(|(m, _, _)| m.starts_with("Signed in"))
    });
    let s = h.screen();
    assert!(s.contains("GitLab"), "{s}");
    h.wait(
        "account list",
        |a| matches!(&a.modal, Some(Modal::Settings { accounts: Some(l) }) if !l.is_empty()),
    );
    assert!(h.screen().contains("token from environment variable"));

    h.click(|a| *a == Action::ModalCancel);
    h.click(|a| *a == Action::CloneFromAccount);
    h.wait(
        "accounts",
        |a| matches!(&a.modal, Some(Modal::Remote { accounts, .. }) if !accounts.is_empty()),
    );
    // A GitHub login from env/gh may be listed too; pick the GitLab one.
    if let Some(Modal::Remote { accounts, .. }) = &h.app.modal
        && accounts.len() > 1
    {
        let i = accounts
            .iter()
            .position(|a| a.provider == Provider::GitLab)
            .unwrap();
        h.click(|a| *a == Action::PickAccount(i));
    }
    h.wait("projects", |a| !a.filtered_remote().is_empty());
    let first = h.app.filtered_remote()[0].clone();
    assert!(h.screen().contains(&first.full_name));
    h.click(|a| *a == Action::ModalOk);
    h.wait("clone", |a| a.busy.is_none() && a.screen == Screen::Repo);
    assert!(
        tmp.path()
            .join("clones")
            .join(first.short_name())
            .join(".git")
            .exists()
    );
}

/// Renders the buffer as HTML with colours (for README screenshots).
#[test]
fn history_inspector_shows_commit_files_and_diff() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    fs::write(root.join("a.txt"), "1\nTWO\n3\n").unwrap();
    fs::write(root.join("b.txt"), "bee\n").unwrap();
    commit(
        &root,
        &["a.txt".into(), "b.txt".into()],
        "second commit\n\nWith a body line",
        false,
    )
    .unwrap();
    let mut h = Harness::new(AppState::default());
    h.app.open_repo(root.clone());
    h.wait("snapshot", |a| a.snapshot.is_some());
    h.click(|a| *a == Action::SetTab(Tab::History));
    h.wait(
        "files",
        |a| matches!(&a.hist_files, Some(Ok(f)) if f.len() == 2),
    );
    h.wait("diff", |a| matches!(&a.hist_diff, Some(Ok(_))));
    let s = h.screen();
    assert!(s.contains("With a body line"), "{s}");
    assert!(s.contains("b.txt"), "{s}");
    assert!(s.contains("TWO"), "diff of a.txt should show:\n{s}");

    // Click b.txt, then the older commit with the keyboard.
    h.click(|a| *a == Action::Select(ListId::HistoryFiles, 1));
    assert_eq!(h.app.hist_pane, HistPane::Files);
    h.wait(
        "b diff",
        |a| matches!(&a.hist_diff, Some(Ok(d)) if d.path == "b.txt"),
    );
    assert!(h.screen().contains("bee"));
    h.app
        .on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    h.app
        .on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    h.wait(
        "base files",
        |a| matches!(&a.hist_files, Some(Ok(f)) if f.len() == 1 && f[0].path == "a.txt"),
    );
    assert!(h.screen().contains("base commit"));
}

#[test]
fn undo_amend_discard_and_stash() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    fs::write(root.join("a.txt"), "changed\n").unwrap();
    commit(&root, &["a.txt".into()], "oops summary\n\nbody text", false).unwrap();

    let mut h = Harness::new(AppState::default());
    h.app.open_repo(root.clone());
    h.wait("snapshot", |a| a.snapshot.is_some());
    // No upstream: the HEAD commit can be undone.
    h.click(|a| *a == Action::Undo);
    h.wait("undo", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.changes.len() == 1)
    });
    assert_eq!(h.app.commit_msg.value, "oops summary");
    assert_eq!(h.app.commit_desc.value, "body text");

    // Commit it again, then amend with a new file and a new summary.
    h.click(|a| *a == Action::Commit);
    h.wait("recommit", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.changes.is_empty())
    });
    fs::write(root.join("c.txt"), "c\n").unwrap();
    h.app.do_action(Action::Refresh);
    h.wait("c.txt", |a| {
        a.snapshot.as_ref().is_some_and(|s| s.changes.len() == 1)
    });
    h.click(|a| *a == Action::ToggleAmend);
    assert!(h.app.amend);
    assert_eq!(h.app.commit_msg.value, "oops summary", "amend prefills");
    h.click(|a| *a == Action::FocusCommit);
    h.app
        .on_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    h.typ(" fixed");
    h.click(|a| *a == Action::Commit);
    h.wait("amend", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.changes.is_empty())
    });
    let r = git2::Repository::open(&root).unwrap();
    let head = r.head().unwrap().peel_to_commit().unwrap();
    assert_eq!(head.message().unwrap(), "oops summary fixed\n\nbody text");
    assert_eq!(head.parent_count(), 1, "amend must not add a commit");
    assert!(head.tree().unwrap().get_name("c.txt").is_some());
    assert!(!h.app.amend);

    // Discard asks first; Cancel keeps the change, OK reverts it.
    fs::write(root.join("a.txt"), "dirty\n").unwrap();
    h.app.do_action(Action::Refresh);
    h.wait("dirty", |a| {
        a.snapshot.as_ref().is_some_and(|s| s.changes.len() == 1)
    });
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(matches!(h.app.modal, Some(Modal::Confirm { .. })));
    assert!(h.screen().contains("Discard changes?"));
    h.click(|a| *a == Action::ModalCancel);
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "dirty\n");
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    h.click(|a| *a == Action::ModalOk);
    h.wait("discard", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.changes.is_empty())
    });
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "changed\n");

    // Stash a change (S), see it in the stash list (z), restore it.
    fs::write(root.join("a.txt"), "stash me\n").unwrap();
    h.app.do_action(Action::Refresh);
    h.wait("dirty2", |a| {
        a.snapshot.as_ref().is_some_and(|s| s.changes.len() == 1)
    });
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::NONE));
    h.wait("stash", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| s.changes.is_empty() && s.stashes.len() == 1)
    });
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
    assert!(h.screen().contains("stash@{0}"));
    h.click(|a| matches!(a, Action::StashRestore(0)));
    h.wait("restore", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| s.changes.len() == 1 && s.stashes.is_empty())
    });
    assert_eq!(
        fs::read_to_string(root.join("a.txt")).unwrap(),
        "stash me\n"
    );

    // Stash again and drop it through the confirm dialog.
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::NONE));
    h.wait("stash2", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.stashes.len() == 1)
    });
    h.app.do_action(Action::OpenStashes);
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    assert!(h.screen().contains("Discard stash?"));
    h.app
        .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    h.wait("drop", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.stashes.is_empty())
    });
}

fn log_subjects(root: &Path) -> Vec<String> {
    let r = git2::Repository::open(root).unwrap();
    let mut w = r.revwalk().unwrap();
    w.push_head().unwrap();
    let mut out: Vec<String> = w
        .map(|o| {
            r.find_commit(o.unwrap())
                .unwrap()
                .summary()
                .unwrap()
                .unwrap()
                .to_string()
        })
        .collect();
    out.reverse();
    out
}

#[test]
fn rewrite_squash_reword_and_reorder_from_history() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    for (f, m) in [("b.txt", "add b"), ("c.txt", "add c"), ("d.txt", "add d")] {
        fs::write(root.join(f), "x\n").unwrap();
        commit(&root, &[f.into()], m, false).unwrap();
    }
    let mut h = Harness::new(AppState::default());
    h.app.open_repo(root.clone());
    h.wait("snapshot", |a| a.snapshot.is_some());
    h.click(|a| *a == Action::SetTab(Tab::History));
    h.click(|a| *a == Action::OpenRewrite);
    h.wait("plan", |a| a.rewrite.plan.is_some());
    let s = h.screen();
    assert!(s.contains("4 unpushed commits"), "{s}");
    // Rows (oldest first): base, add b, add c, add d.
    h.click(|a| *a == Action::RewriteSet(2, gitrust_core::rebase::Action::Squash));
    // Reword "add b" with the keyboard.
    h.click(|a| *a == Action::Select(ListId::Modal, 1));
    h.typ("r");
    assert!(h.app.rewrite.reword.is_some());
    for _ in 0..10 {
        h.app
            .on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    }
    h.typ("b and c");
    h.app
        .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(h.app.rewrite.reword.is_none());
    // Move "add d" above everything else but base.
    h.click(|a| *a == Action::Select(ListId::Modal, 3));
    h.typ("KK");
    h.click(|a| *a == Action::RewriteApply);
    h.wait("rewritten", |a| a.modal.is_none() && a.busy.is_none());
    assert_eq!(log_subjects(&root), ["base commit", "add d", "b and c"]);
    assert!(root.join("c.txt").exists());
}

#[test]
fn rewrite_conflict_shows_files_and_abort_restores() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    for v in ["one", "two"] {
        fs::write(root.join("a.txt"), format!("{v}\n")).unwrap();
        commit(&root, &["a.txt".into()], v, false).unwrap();
    }
    let before = log_subjects(&root);
    let mut h = Harness::new(AppState::default());
    h.app.open_repo(root.clone());
    h.wait("snapshot", |a| a.snapshot.is_some());
    h.click(|a| *a == Action::SetTab(Tab::History));
    h.typ("i");
    h.wait("plan", |a| a.rewrite.plan.is_some());
    h.click(|a| *a == Action::RewriteMove(2, true));
    h.app
        .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    h.wait("conflict", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| s.in_progress.as_ref().is_some_and(|c| !c.files.is_empty()))
    });
    let s = h.screen();
    assert!(s.contains("Rebase: 1 conflicted file"), "{s}");
    assert!(s.contains("a.txt"), "{s}");
    // Continue is disabled while markers remain; F6 explains why.
    assert!(!h.app.hits.iter().any(|(_, a)| *a == Action::ContinueOp));
    h.click(|a| *a == Action::AbortOp);
    assert!(matches!(h.app.modal, Some(Modal::Confirm { .. })));
    h.click(|a| *a == Action::ModalOk);
    h.wait("aborted", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.in_progress.is_none())
    });
    assert_eq!(log_subjects(&root), before);
}

#[test]
fn modify_delete_conflict_mark_resolved_then_continue() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    fs::write(root.join("n.txt"), "a\n").unwrap();
    commit(&root, &["n.txt".into()], "add n", false).unwrap();
    fs::write(root.join("n.txt"), "b\n").unwrap();
    commit(&root, &["n.txt".into()], "edit n", false).unwrap();
    let mut h = Harness::new(AppState::default());
    h.app.open_repo(root.clone());
    h.wait("snapshot", |a| a.snapshot.is_some());
    h.click(|a| *a == Action::SetTab(Tab::History));
    h.typ("i");
    h.wait("plan", |a| a.rewrite.plan.is_some());
    h.click(|a| *a == Action::RewriteSet(1, gitrust_core::rebase::Action::Drop));
    h.click(|a| *a == Action::RewriteApply);
    h.wait("conflict", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.in_progress.is_some())
    });
    assert!(h.screen().contains("deleted on one side"));
    h.click(|a| *a == Action::MarkResolved(0));
    h.wait("resolved", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| s.in_progress.as_ref().is_some_and(|c| c.files.is_empty()))
    });
    h.click(|a| *a == Action::ContinueOp);
    h.wait("done", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.in_progress.is_none())
    });
    assert_eq!(log_subjects(&root), ["base commit", "edit n"]);
}

fn to_html(buf: &ratatui::buffer::Buffer) -> String {
    use ratatui::style::Color;
    let hex = |c: Color, d: &str| match c {
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        _ => d.to_string(),
    };
    let mut out = String::from(
        "<html><body style='margin:0;background:#111920'><pre style='margin:0;padding:8px;\
         font:14px/1.2 \"DejaVu Sans Mono\",monospace;color:#d8dbe0'>",
    );
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            let c = &buf[(x, y)];
            let sym = match c.symbol() {
                "<" => "&lt;",
                ">" => "&gt;",
                "&" => "&amp;",
                s => s,
            };
            let bold = if c.modifier.contains(ratatui::style::Modifier::BOLD) {
                "font-weight:bold;"
            } else {
                ""
            };
            out.push_str(&format!(
                "<span style='color:{};background:{};{bold}'>{sym}</span>",
                hex(c.fg, "#d8dbe0"),
                hex(c.bg, "#111920")
            ));
        }
        out.push('\n');
    }
    out.push_str("</pre></body></html>");
    out
}

/// `GITRUST_DUMP_DIR=/tmp/shots cargo test -p gitrust-tui dump_screens -- --ignored`
#[test]
#[ignore]
fn dump_screens() {
    let dir = PathBuf::from(
        std::env::var("GITRUST_DUMP_DIR").unwrap_or_else(|_| "target/screens".into()),
    );
    fs::create_dir_all(&dir).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(&tmp.path().join("demo-app"));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    let name = \"world\";\n    println!(\"hello {name}\");\n}\n",
    )
    .unwrap();
    commit(&root, &["src/main.rs".into()], "Add main", false).unwrap();
    create_branch(&root, "feature/login", true).unwrap();
    fs::write(root.join("a.txt"), "1\nTWO\n3\nfour\n").unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {\n    let name = std::env::args().nth(1).unwrap_or(\"world\".into());\n    greet(&name);\n}\n\nfn greet(name: &str) {\n    println!(\"hello {name}\");\n}\n").unwrap();
    fs::write(
        root.join("src/auth.rs"),
        "pub fn login(user: &str) -> bool {\n    !user.is_empty()\n}\n",
    )
    .unwrap();
    commit(
        &root,
        &["a.txt".into(), "src/main.rs".into(), "src/auth.rs".into()],
        "Add login flow",
        false,
    )
    .unwrap();
    fs::write(
        root.join("src/auth.rs"),
        "pub fn login(user: &str) -> bool {\n    // TODO: real check\n    !user.is_empty()\n}\n",
    )
    .unwrap();
    fs::write(root.join("notes.md"), "# notes\n").unwrap();
    // Publish only the first commit, so History marks "Add login flow".
    let remote_dir = tmp.path().join("remote.git");
    git2::Repository::init_bare(&remote_dir).unwrap();
    {
        let r = git2::Repository::open(&root).unwrap();
        let mut remote = r.remote("origin", remote_dir.to_str().unwrap()).unwrap();
        let base = r.revparse_single("HEAD~1").unwrap().id();
        r.reference("refs/heads/main-pushed", base, true, "")
            .unwrap();
        remote
            .push(&["refs/heads/main-pushed:refs/heads/main"], None)
            .unwrap();
        r.find_reference("refs/heads/main-pushed")
            .unwrap()
            .delete()
            .unwrap();
        r.reference("refs/remotes/origin/main", base, true, "")
            .unwrap();
    }
    let mut state = AppState::default();
    state.touch_repo(&root);
    let mut h = Harness::new(state);
    h.app.open_repo(root.clone());
    h.wait("snap", |a| a.snapshot.is_some() && a.diff.is_some());
    let shot = |h: &mut Harness, name: &str| {
        h.draw();
        fs::write(
            dir.join(format!("{name}.html")),
            to_html(h.term.backend().buffer()),
        )
        .unwrap();
    };
    shot(&mut h, "changes");
    // Leave one line of src/auth.rs out to show the broken commit rail.
    let i = h
        .app
        .snapshot
        .as_ref()
        .unwrap()
        .changes
        .iter()
        .position(|c| c.path == "src/auth.rs")
        .unwrap();
    h.click(|a| *a == Action::Select(ListId::Files, i));
    h.wait(
        "auth diff",
        |a| matches!(&a.diff, Some(Ok(d)) if d.path == "src/auth.rs"),
    );
    h.click(|a| matches!(a, Action::ToggleLine(_)));
    shot(&mut h, "changes-picked");
    h.click(|a| *a == Action::ToggleKindFilter(gitrust_core::filter::KindFilter::Modified));
    shot(&mut h, "changes-filtered");
    h.app.do_action(Action::ClearChangeFilter);
    h.click(|a| *a == Action::SetTab(Tab::Compare));
    h.wait("cmp", |a| a.cmp_diff.is_some());
    let i = match &h.app.comparison {
        Some(Ok(c)) => c
            .files
            .iter()
            .position(|f| f.path == "src/main.rs")
            .unwrap(),
        _ => 0,
    };
    h.click(|a| *a == Action::Select(ListId::CompareFiles, i));
    h.wait(
        "cmp diff",
        |a| matches!(&a.cmp_diff, Some(Ok(d)) if d.path == "src/main.rs"),
    );
    shot(&mut h, "compare");
    h.click(|a| *a == Action::SetTab(Tab::History));
    h.wait("hist", |a| a.hist_diff.is_some());
    h.click(|a| *a == Action::Select(ListId::HistoryFiles, 1));
    h.wait(
        "hist diff",
        |a| matches!(&a.hist_diff, Some(Ok(d)) if d.path == "src/auth.rs"),
    );
    shot(&mut h, "history");
    h.click(|a| *a == Action::SetTab(Tab::Changes));
    h.app.do_action(Action::DiscardSelected);
    shot(&mut h, "discard");
    h.app.modal = None;
    h.click(|a| *a == Action::GoRepos);
    shot(&mut h, "repos");

    // The rewrite shots edit commits that are on no remote.
    git2::Repository::open(&root)
        .unwrap()
        .remote_delete("origin")
        .unwrap();
    h.app.open_repo(root.clone());
    h.wait("snap", |a| a.snapshot.is_some());
    h.click(|a| *a == Action::SetTab(Tab::History));
    h.typ("i");
    h.wait("plan", |a| a.rewrite.plan.is_some());
    h.click(|a| *a == Action::RewriteMove(2, true));
    shot(&mut h, "rewrite");
    h.app
        .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    h.wait("conflict", |a| {
        a.busy.is_none() && a.snapshot.as_ref().is_some_and(|s| s.in_progress.is_some())
    });
    h.click(|a| *a == Action::SetTab(Tab::Changes));
    h.wait("diff", |a| a.diff.is_some());
    shot(&mut h, "conflict");
    gitrust_core::conflicts::abort_op(&root).unwrap();
}

/// Branches tab at Windows Terminal's default 120×30, for a repo you pick:
/// `GITRUST_DUMP_REPO=<repo> cargo test -p gitrust-tui dump_branch_screens -- --ignored`
#[test]
#[ignore]
fn dump_branch_screens() {
    let Ok(root) = std::env::var("GITRUST_DUMP_REPO") else {
        return;
    };
    let dir = PathBuf::from(
        std::env::var("GITRUST_DUMP_DIR").unwrap_or_else(|_| "target/screens".into()),
    );
    fs::create_dir_all(&dir).unwrap();
    let mut h = Harness::new(AppState::default());
    h.term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    h.app.open_repo(PathBuf::from(root));
    h.wait("snapshot", |a| a.snapshot.is_some());
    h.click(|a| *a == Action::SetTab(Tab::Branches));
    let shot = |h: &mut Harness, name: &str| {
        h.draw();
        fs::write(
            dir.join(format!("{name}.html")),
            to_html(h.term.backend().buffer()),
        )
        .unwrap();
    };
    key(&mut h, KeyCode::Down);
    shot(&mut h, "branches");
    key(&mut h, KeyCode::Char('/'));
    h.typ("auth");
    shot(&mut h, "branches-search");
}

#[test]
fn branch_merge_rebase_rename_and_delete() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    let main = git2::Repository::open(&root)
        .unwrap()
        .head()
        .unwrap()
        .shorthand()
        .unwrap()
        .to_string();
    // feature gets its own commit; main moves on too.
    create_branch(&root, "feature", true).unwrap();
    fs::write(root.join("f.txt"), "feature\n").unwrap();
    commit(&root, &["f.txt".into()], "feature work", false).unwrap();
    git_ops::checkout_branch(&root, &main, false).unwrap();
    fs::write(root.join("m.txt"), "main\n").unwrap();
    commit(&root, &["m.txt".into()], "main work", false).unwrap();

    let mut h = Harness::new(AppState::default());
    h.app.open_repo(root.clone());
    h.wait("snapshot", |a| a.snapshot.is_some());
    h.click(|a| *a == Action::SetTab(Tab::Branches));
    let pos = |h: &Harness, name: &str| h.app.branch_row_of(name).unwrap();
    let head_parents = || {
        git2::Repository::open(&root)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .parent_count()
    };

    // Check out feature and rebase it onto main (asks first).
    let i = pos(&h, "feature");
    h.app.branches_sel.set(i); // a second click would be a double-click
    h.click(|a| *a == Action::CheckoutSelected);
    h.wait("on feature", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| s.head_branch.as_deref() == Some("feature"))
    });
    let i = pos(&h, &main);
    h.app.branches_sel.set(i);
    h.click(|a| *a == Action::RebaseSelected);
    assert!(h.screen().contains("Rebase branch?"));
    h.click(|a| *a == Action::ModalOk);
    h.wait("rebase", |a| a.busy.is_none());
    assert!(root.join("m.txt").exists() && root.join("f.txt").exists());
    assert_eq!(head_parents(), 1, "rebase keeps history linear");

    // Back on main, merge feature with the m key: fast-forward.
    let i = pos(&h, &main);
    h.app.branches_sel.set(i);
    h.click(|a| *a == Action::CheckoutSelected);
    h.wait("on main", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| s.head_branch.as_deref() == Some(main.as_str()))
    });
    let i = pos(&h, "feature");
    h.app.branches_sel.set(i);
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    h.wait("merge", |a| a.busy.is_none());
    assert!(root.join("f.txt").exists(), "feature merged into main");
    let status = h
        .app
        .status
        .as_ref()
        .map(|s| s.0.clone())
        .unwrap_or_default();
    assert!(
        status.contains("Fast-forwarded") && status.contains(" ms)"),
        "{status}"
    );

    // Rename feature (F2) to topic.
    let i = pos(&h, "feature");
    h.app.branches_sel.set(i);
    h.app
        .on_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
    assert!(matches!(h.app.modal, Some(Modal::Input { .. })));
    for _ in 0.."feature".len() {
        h.app
            .on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    }
    h.typ("topic");
    h.app
        .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    h.wait("rename", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| s.branches.iter().any(|b| b.name == "topic"))
    });

    // An unmerged branch: Delete asks, then asks again before losing commits.
    create_branch(&root, "scratch", true).unwrap();
    fs::write(root.join("s.txt"), "s\n").unwrap();
    commit(&root, &["s.txt".into()], "scratch work", false).unwrap();
    git_ops::checkout_branch(&root, &main, false).unwrap();
    h.app.do_action(Action::Refresh);
    h.wait("scratch listed", |a| {
        a.snapshot
            .as_ref()
            .is_some_and(|s| s.branches.iter().any(|b| b.name == "scratch"))
    });
    let i = pos(&h, "scratch");
    h.app.branches_sel.set(i);
    h.click(|a| *a == Action::DeleteSelected);
    assert!(h.screen().contains("Delete branch?"));
    h.click(|a| *a == Action::ModalOk);
    h.wait("unmerged ask", |a| {
        a.busy.is_none()
            && matches!(&a.modal, Some(Modal::Confirm { title, .. }) if title.contains("unmerged"))
    });
    h.click(|a| *a == Action::ModalOk);
    h.wait("deleted", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| !s.branches.iter().any(|b| b.name == "scratch"))
    });
}

fn key(h: &mut Harness, code: KeyCode) {
    h.app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
}

/// Picks lines and a hunk with mouse and keys, commits, checks HEAD.
#[test]
fn pick_lines_and_hunks_then_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    let base: String = (1..=30).map(|i| format!("l{i}\n")).collect();
    fs::write(root.join("a.txt"), &base).unwrap();
    commit(&root, &["a.txt".into()], "thirty lines", false).unwrap();
    let work = base
        .replace("l2\n", "l2 keep\nDEBUG\n")
        .replace("l25\n", "l25 later\n");
    fs::write(root.join("a.txt"), &work).unwrap();

    let mut h = Harness::new(AppState::default());
    h.app.open_repo(root.clone());
    h.wait(
        "diff",
        |a| matches!(&a.diff, Some(Ok(d)) if d.fingerprint.is_some()),
    );
    let s = h.screen();
    assert!(s.contains("pick lines"), "{s}");

    let find = |h: &Harness, text: &str| match &h.app.diff {
        Some(Ok(d)) => d.lines.iter().position(|l| l.text == text).unwrap(),
        _ => panic!("no diff"),
    };
    // Mouse: untick the DEBUG line via its checkbox.
    let debug = find(&h, "DEBUG");
    h.click(|a| *a == Action::ToggleLine(debug));
    assert_eq!(h.app.sel.file("a.txt"), Check::Partial);
    let s = h.screen();
    assert!(s.contains("(1 partly)"), "{s}");
    assert!(s.contains("[-] M a.txt"), "{s}");

    // Keys: jump to the second hunk and leave it out.
    key(&mut h, KeyCode::Char(']'));
    let later = find(&h, "l25 later");
    let (hs, he) = match &h.app.diff {
        Some(Ok(d)) => d.hunk_bounds(later).unwrap(),
        _ => unreachable!(),
    };
    assert!((hs..he).contains(&h.app.diff_cursor));
    key(&mut h, KeyCode::Char('a'));
    key(&mut h, KeyCode::Esc);
    assert!(!h.app.diff_focus);
    assert_eq!(
        h.app.screen,
        Screen::Repo,
        "esc in the diff must not leave the repo"
    );

    h.click(|a| *a == Action::FocusCommit);
    h.typ("partial");
    h.click(|a| *a == Action::Commit);
    h.wait("commit", |a| {
        a.busy.is_none() && a.status.as_ref().is_some_and(|s| s.0.contains("Committed"))
    });

    let r = git2::Repository::open(&root).unwrap();
    let tree = r.head().unwrap().peel_to_tree().unwrap();
    let blob = r
        .find_blob(tree.get_path(Path::new("a.txt")).unwrap().id())
        .unwrap();
    assert_eq!(
        std::str::from_utf8(blob.content()).unwrap(),
        base.replace("l2\n", "l2 keep\n")
    );
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), work);
    // Picks are cleared after the commit; the leftovers are fully checked.
    h.wait("snapshot", |a| {
        a.snapshot.as_ref().is_some_and(|s| s.changes.len() == 1)
    });
    assert_eq!(h.app.sel.file("a.txt"), Check::All);
}

#[test]
fn filter_changes_and_mark_unpushed_commits() {
    use gitrust_core::filter::{KindFilter, PickFilter};
    let tmp = tempfile::tempdir().unwrap();
    let remote_dir = tmp.path().join("remote.git");
    git2::Repository::init_bare(&remote_dir).unwrap();
    let root = repo(&tmp.path().join("r"));
    fs::write(root.join("gone.txt"), "x\n").unwrap();
    commit(&root, &["gone.txt".into()], "add gone", false).unwrap();
    git2::Repository::open(&root)
        .unwrap()
        .remote("origin", remote_dir.to_str().unwrap())
        .unwrap();
    git_ops::push(&root, &|_| {}).unwrap();
    fs::write(root.join("a.txt"), "1\n2\n3\n4\n").unwrap();
    commit(&root, &["a.txt".into()], "local only", false).unwrap();

    // Work tree: one modified, one added, one deleted.
    fs::write(root.join("a.txt"), "changed\n").unwrap();
    fs::write(root.join("new.txt"), "n\n").unwrap();
    fs::remove_file(root.join("gone.txt")).unwrap();

    let mut state = AppState::default();
    state.touch_repo(&root);
    let mut h = Harness::new(state);
    // Windows Terminal's default size.
    h.term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    h.app.open_repo(root.clone());
    h.wait("snap", |a| a.snapshot.is_some());
    assert_eq!(h.app.file_rows().len(), 3);

    // Click the "D" chip: only the deleted file shows.
    h.click(|a| *a == Action::ToggleKindFilter(KindFilter::Deleted));
    assert_eq!(h.app.file_rows().len(), 1);
    assert_eq!(h.app.selected_file().unwrap().path, "gone.txt");
    let screen = h.screen();
    assert!(screen.contains("1 shown"), "{screen}");
    assert!(screen.contains("out  ×"), "whole chip row fits: {screen}");

    // Select-all only touches the filtered file.
    h.click(|a| *a == Action::ToggleAll);
    assert_eq!(h.app.sel.file("gone.txt"), Check::None);
    assert_eq!(h.app.sel.file("a.txt"), Check::All);

    // Keyboard: / then a adds "Added"; o shows only left-out files.
    h.typ("/a");
    assert_eq!(h.app.file_rows().len(), 2);
    h.typ("o");
    assert_eq!(h.app.change_filter.picks, PickFilter::Excluded);
    assert_eq!(h.app.file_rows().len(), 1, "only gone.txt is left out");
    h.typ("0");
    assert!(!h.app.change_filter.is_active());
    assert_eq!(h.app.file_rows().len(), 3);
    h.app
        .on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // History: the local commit is marked, the pushed ones are not.
    h.app.do_action(Action::SetTab(Tab::History));
    h.wait(
        "history",
        |a| matches!(&a.history, Some(Ok(v)) if v.len() == 3),
    );
    let screen = h.screen();
    assert!(screen.contains("History ↑1 "), "{screen}");
    let marked: Vec<&str> = screen.lines().filter(|l| l.contains("↑ ")).collect();
    assert!(marked.iter().any(|l| l.contains("local only")), "{screen}");
    assert!(!marked.iter().any(|l| l.contains("add gone")), "{screen}");
}

fn mouse(h: &mut Harness, kind: MouseEventKind, column: u16, row: u16, modifiers: KeyModifiers) {
    h.app.on_mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    });
}

/// Windows Terminal opens at 120x30. At that size the diff must pan
/// sideways, the pane border must drag, and scrollbars must drag.
#[test]
fn default_terminal_size_pans_resizes_and_drags_scrollbars() {
    use crate::app::{Axis, ScrollId};

    let tmp = tempfile::tempdir().unwrap();
    let root = repo(tmp.path());
    let long = format!("start {} END", "x".repeat(150));
    let mut work: String = (1..=80).map(|i| format!("line {i}\n")).collect();
    work.push_str(&long);
    work.push('\n');
    fs::write(root.join("a.txt"), &work).unwrap();

    let mut h = Harness::new(AppState::default());
    h.term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    h.app.open_repo(root.clone());
    h.wait(
        "diff",
        |a| matches!(&a.diff, Some(Ok(d)) if !d.lines.is_empty()),
    );
    h.draw();

    // Sideways: the long line is cut with a marker, and there is a bar.
    let hbar = *h
        .app
        .bars
        .iter()
        .find(|b| b.axis == Axis::Horizontal && b.id == ScrollId::Diff)
        .expect("horizontal scrollbar");
    let vbar = *h
        .app
        .bars
        .iter()
        .find(|b| b.axis == Axis::Vertical && b.id == ScrollId::Diff)
        .expect("vertical diff scrollbar");
    h.app.diff_scroll = 80;
    let s = h.screen();
    assert!(s.contains("start xxx") && s.contains('›'), "{s}");
    assert!(!s.contains("END"), "{s}");
    for _ in 0..30 {
        h.app
            .on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
    }
    let s = h.screen();
    assert!(s.contains("xxx END") && s.contains('‹'), "{s}");
    assert_eq!(h.app.diff_hscroll, hbar.max, "clamped at the far end");
    key(&mut h, KeyCode::Char('<'));
    assert_eq!(h.app.diff_hscroll, hbar.max - 8);
    // Shift+wheel and a sideways wheel pan too.
    let (cx, cy) = (vbar.track.x - 10, vbar.track.y + 5);
    mouse(
        &mut h,
        MouseEventKind::ScrollUp,
        cx,
        cy,
        KeyModifiers::SHIFT,
    );
    assert_eq!(h.app.diff_hscroll, hbar.max - 16);
    mouse(
        &mut h,
        MouseEventKind::ScrollLeft,
        cx,
        cy,
        KeyModifiers::NONE,
    );
    assert_eq!(h.app.diff_hscroll, hbar.max - 24);
    // Drag the horizontal bar back to its start.
    h.draw();
    let t = hbar.track;
    mouse(
        &mut h,
        MouseEventKind::Down(MouseButton::Left),
        t.x + t.width / 2,
        t.y,
        KeyModifiers::NONE,
    );
    mouse(
        &mut h,
        MouseEventKind::Drag(MouseButton::Left),
        t.x,
        t.y,
        KeyModifiers::NONE,
    );
    mouse(
        &mut h,
        MouseEventKind::Up(MouseButton::Left),
        t.x,
        t.y,
        KeyModifiers::NONE,
    );
    assert_eq!(h.app.diff_hscroll, 0);

    // Vertical bar: press at the bottom, drag to the top.
    let t = vbar.track;
    mouse(
        &mut h,
        MouseEventKind::Down(MouseButton::Left),
        t.x,
        t.bottom() - 1,
        KeyModifiers::NONE,
    );
    assert_eq!(h.app.diff_scroll, vbar.max);
    mouse(
        &mut h,
        MouseEventKind::Drag(MouseButton::Left),
        t.x,
        t.y + t.height / 2,
        KeyModifiers::NONE,
    );
    let mid = h.app.diff_scroll;
    assert!(mid > 0 && mid < vbar.max, "{mid}");
    mouse(
        &mut h,
        MouseEventKind::Drag(MouseButton::Left),
        t.x,
        0,
        KeyModifiers::NONE,
    );
    mouse(
        &mut h,
        MouseEventKind::Up(MouseButton::Left),
        t.x,
        0,
        KeyModifiers::NONE,
    );
    assert_eq!(h.app.diff_scroll, 0);
    assert!(h.app.drag.is_none());

    // Pane border: drag it right, then nudge with keys.
    h.draw();
    let div = h.app.divider.expect("divider");
    let start = div.left;
    let (gx, gy) = (div.grip.x, div.grip.y + 3);
    mouse(
        &mut h,
        MouseEventKind::Down(MouseButton::Left),
        gx,
        gy,
        KeyModifiers::NONE,
    );
    mouse(
        &mut h,
        MouseEventKind::Drag(MouseButton::Left),
        gx + 20,
        gy,
        KeyModifiers::NONE,
    );
    mouse(
        &mut h,
        MouseEventKind::Up(MouseButton::Left),
        gx + 20,
        gy,
        KeyModifiers::NONE,
    );
    assert_eq!(h.app.state.tui_split, Some(start + 20));
    h.draw();
    assert_eq!(h.app.divider.unwrap().left, start + 20);
    h.app
        .on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
    key(&mut h, KeyCode::Char('-'));
    assert_eq!(h.app.state.tui_split, Some(start + 12));
    h.draw();
    // It can't squeeze the diff below its minimum.
    mouse(
        &mut h,
        MouseEventKind::Down(MouseButton::Left),
        start + 11,
        gy,
        KeyModifiers::NONE,
    );
    mouse(
        &mut h,
        MouseEventKind::Drag(MouseButton::Left),
        119,
        gy,
        KeyModifiers::NONE,
    );
    mouse(
        &mut h,
        MouseEventKind::Up(MouseButton::Left),
        119,
        gy,
        KeyModifiers::NONE,
    );
    assert_eq!(h.app.state.tui_split, Some(120 - crate::app::MIN_RIGHT));
    // The same width carries over to the other tabs.
    key(&mut h, KeyCode::Char('4'));
    h.draw();
    assert_eq!(h.app.divider.unwrap().left, 120 - crate::app::MIN_RIGHT);

    // Help is taller than 30 rows: it scrolls instead of being cut off.
    key(&mut h, KeyCode::Char('?'));
    let s = h.screen();
    assert!(!s.contains("Ctrl+C"), "{s}");
    for _ in 0..20 {
        key(&mut h, KeyCode::Down);
    }
    let s = h.screen();
    assert!(s.contains("Ctrl+C"), "{s}");
    assert!(matches!(h.app.modal, Some(Modal::Help)));
    key(&mut h, KeyCode::Char('x'));
    assert!(h.app.modal.is_none());
}

#[test]
fn auto_fetch_on_open_and_one_sync_button() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("remote.git");
    git2::Repository::init_bare(&remote).unwrap();
    let url = remote.to_str().unwrap();
    let a = repo(&tmp.path().join("a"));
    git2::Repository::open(&a)
        .unwrap()
        .remote("origin", url)
        .unwrap();
    git_ops::push(&a, &|_| {}).unwrap();
    let b = tmp.path().join("b");
    let r = git2::Repository::clone(url, &b).unwrap();
    let mut cfg = r.config().unwrap();
    cfg.set_str("user.name", "B").unwrap();
    cfg.set_str("user.email", "b@example.com").unwrap();
    // A moves on after B cloned; B doesn't know yet.
    fs::write(a.join("new.txt"), "x\n").unwrap();
    commit(&a, &["new.txt".into()], "from a", false).unwrap();
    git_ops::push(&a, &|_| {}).unwrap();

    let mut h = Harness::new(AppState::default());
    // Windows Terminal's default size: the header must still fit.
    h.term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    // GITRUST_DUMP_DIR=… also writes the screens as HTML.
    let dump = std::env::var("GITRUST_DUMP_DIR").ok().map(PathBuf::from);
    let shot = |h: &mut Harness, name: &str| {
        h.draw();
        if let Some(dir) = &dump {
            fs::create_dir_all(dir).unwrap();
            fs::write(
                dir.join(format!("{name}.html")),
                to_html(h.term.backend().buffer()),
            )
            .unwrap();
        }
    };
    h.app.open_repo(b.clone());
    // Opening the repo fetches in the background: ↓1 shows without a click.
    h.wait("auto fetch", |a| {
        a.snapshot.as_ref().is_some_and(|s| s.behind == 1)
    });
    assert!(h.screen().lines().next().unwrap().contains("Pull ↓1"));
    assert!(!h.screen().lines().next().unwrap().contains(" Fetch "));

    // Local commit too: the button now pulls and pushes in one go.
    fs::write(b.join("mine.txt"), "y\n").unwrap();
    commit(&b, &["mine.txt".into()], "from b", false).unwrap();
    h.app.do_action(Action::Refresh);
    h.wait("ahead", |a| {
        a.snapshot.as_ref().is_some_and(|s| s.ahead == 1)
    });
    assert!(
        h.screen()
            .lines()
            .next()
            .unwrap()
            .contains("Pull ↓1 · Push ↑1")
    );
    assert!(
        h.screen().lines().next().unwrap().contains(" ? "),
        "header fits"
    );
    shot(&mut h, "tui-sync-button");
    h.click(|a| *a == Action::Sync);
    h.wait("sync", |a| {
        a.busy.is_none()
            && a.snapshot
                .as_ref()
                .is_some_and(|s| s.ahead == 0 && s.behind == 0)
    });
    assert!(b.join("new.txt").exists());
    let head = git2::Repository::open(&b).unwrap().head().unwrap().target();
    let remote_head = git2::Repository::open(&remote)
        .unwrap()
        .head()
        .unwrap()
        .target();
    assert_eq!(head, remote_head, "pushed after pulling");

    // ▾ opens the single steps; Esc closes.
    h.click(|a| *a == Action::SyncMenu);
    assert!(matches!(h.app.modal, Some(Modal::SyncMenu { .. })));
    let s = h.screen();
    for item in ["Fetch", "Pull", "Push", "Sync (pull, then push)"] {
        assert!(s.contains(item), "{item} missing:\n{s}");
    }
    shot(&mut h, "tui-sync-menu");
    key(&mut h, KeyCode::Esc);
    assert!(h.app.modal.is_none());
    // Picking Fetch from the menu runs it.
    h.click(|a| *a == Action::SyncMenu);
    h.click(|a| *a == Action::Activate(ListId::Modal, 0));
    assert!(h.app.modal.is_none());
    h.wait("fetch", |a| a.busy.is_none());
    assert!(
        h.app
            .status
            .as_ref()
            .is_some_and(|(m, err, _)| !err && m.contains("Fetched"))
    );
}

#[test]
fn header_names_switch_repo_and_open_branches() {
    let tmp = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for name in ["alpha", "beta"] {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir).unwrap();
        paths.push(gitrust_core::state::normalize(&repo(&dir)));
    }
    let (alpha, beta) = (paths[0].clone(), paths[1].clone());
    let gone = tmp.path().join("gone");
    let mut state = AppState::default();
    for p in [&alpha, &beta, &gone] {
        state.add_repo(p);
    }
    let mut h = Harness::new(state);
    h.term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    let dump = std::env::var("GITRUST_DUMP_DIR").ok().map(PathBuf::from);
    let shot = |h: &mut Harness, name: &str| {
        h.draw();
        if let Some(dir) = &dump {
            fs::create_dir_all(dir).unwrap();
            fs::write(
                dir.join(format!("{name}.html")),
                to_html(h.term.backend().buffer()),
            )
            .unwrap();
        }
    };
    h.app.open_repo(alpha.clone());
    h.wait("snapshot", |a| a.snapshot.is_some());

    // The branch name itself (header row, not the tab) opens Branches.
    let branch = h.app.snapshot.as_ref().unwrap().head_desc.clone();
    let top = h.screen().lines().next().unwrap().to_string();
    assert!(top.contains("alpha ▾"), "{top}");
    let at = top[..top.find(&branch).unwrap()].chars().count() as u16;
    let left = MouseEventKind::Down(MouseButton::Left);
    mouse(&mut h, left, at, 0, KeyModifiers::NONE);
    assert_eq!(h.app.tab, Tab::Branches);
    shot(&mut h, "tui-branch-name");

    // The repo name drops the list down; picking the current repo keeps
    // the draft message, clicking outside closes.
    let row = |h: &Harness, p: &Path| match &h.app.modal {
        Some(Modal::RepoMenu { repos }) => repos.iter().position(|r| r.path == p).unwrap(),
        m => panic!("no repo menu: {m:?}"),
    };
    h.app.commit_msg.insert_str("draft");
    mouse(&mut h, left, 2, 0, KeyModifiers::NONE);
    shot(&mut h, "tui-repo-menu");
    let i = row(&h, &alpha);
    h.click(|a| *a == Action::Activate(ListId::Modal, i));
    assert!(h.app.modal.is_none());
    assert_eq!(h.app.commit_msg.value, "draft");
    h.click(|a| *a == Action::RepoMenu);
    h.draw();
    mouse(&mut h, left, 110, 25, KeyModifiers::NONE);
    assert!(h.app.modal.is_none());

    // A deleted repo says so and leaves the current one open.
    h.click(|a| *a == Action::RepoMenu);
    let i = row(&h, &gone);
    h.click(|a| *a == Action::Activate(ListId::Modal, i));
    assert_eq!(h.app.repo.as_deref(), Some(alpha.as_path()));
    assert!(h.app.status.as_ref().is_some_and(|(_, err, _)| *err));

    // One click on another repo switches to it.
    h.click(|a| *a == Action::RepoMenu);
    let i = row(&h, &beta);
    h.click(|a| *a == Action::Activate(ListId::Modal, i));
    assert_eq!(h.app.repo.as_deref(), Some(beta.as_path()));
    h.wait("beta", |a| a.snapshot.is_some());
    assert!(h.screen().lines().next().unwrap().contains("beta ▾"));

    // More repos than rows: the wheel scrolls the menu. Keys work too.
    for i in 0..60 {
        h.app.state.add_repo(&tmp.path().join(format!("r{i:02}")));
    }
    // Both were opened within the same second; make the order certain.
    let entry = h.app.state.repos.iter_mut().find(|r| r.path == beta);
    entry.unwrap().last_opened += 60;
    key(&mut h, KeyCode::Char('o'));
    h.draw();
    mouse(&mut h, MouseEventKind::ScrollDown, 5, 5, KeyModifiers::NONE);
    h.draw();
    assert!(h.app.modal_sel.offset > 0);
    key(&mut h, KeyCode::Down);
    key(&mut h, KeyCode::Enter);
    assert_eq!(h.app.repo.as_deref(), Some(alpha.as_path()));
}

/// Switching repos back and forth leaves uncommitted work alone in both.
#[test]
fn switching_repos_keeps_uncommitted_files() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = AppState::default();
    let mut roots = Vec::new();
    for name in ["alpha", "beta"] {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir).unwrap();
        let root = gitrust_core::state::normalize(&repo(&dir));
        // One staged edit, a further unstaged edit, a new file.
        fs::write(root.join("a.txt"), format!("{name} staged\n")).unwrap();
        let r = git2::Repository::open(&root).unwrap();
        let mut index = r.index().unwrap();
        index.add_path(Path::new("a.txt")).unwrap();
        index.write().unwrap();
        fs::write(root.join("a.txt"), format!("{name} edited\n")).unwrap();
        fs::write(root.join("new.txt"), format!("{name} new\n")).unwrap();
        state.add_repo(&root);
        roots.push(root);
    }
    let work = |root: &Path| {
        let r = git2::Repository::open(root).unwrap();
        let staged = r.index().unwrap().get_path(Path::new("a.txt"), 0).unwrap();
        (
            fs::read(root.join("a.txt")).unwrap(),
            fs::read(root.join("new.txt")).unwrap(),
            staged.id,
            r.head().unwrap().target(),
        )
    };
    let before: Vec<_> = roots.iter().map(|r| work(r)).collect();

    let mut h = Harness::new(state);
    h.app.open_repo(roots[0].clone());
    for target in [&roots[1], &roots[0], &roots[1], &roots[0]] {
        h.wait("snapshot", |a| a.snapshot.is_some());
        h.click(|a| *a == Action::RepoMenu);
        let i = match &h.app.modal {
            Some(Modal::RepoMenu { repos }) => {
                repos.iter().position(|r| r.path == *target).unwrap()
            }
            m => panic!("no repo menu: {m:?}"),
        };
        h.click(|a| *a == Action::Activate(ListId::Modal, i));
        assert_eq!(h.app.repo.as_ref(), Some(target));
    }
    h.wait("changes listed again", |a| {
        a.snapshot.as_ref().is_some_and(|s| s.changes.len() == 2)
    });
    let after: Vec<_> = roots.iter().map(|r| work(r)).collect();
    assert_eq!(before, after);
}
