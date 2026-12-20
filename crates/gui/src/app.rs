use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, FontId, Key, Layout, Panel, RichText, ScrollArea, Sense, Stroke, Ui,
    vec2,
};
use serde::{Deserialize, Serialize};

use crate::theme;
use gitrust_core::git_ops::{ChangeKind, FileDiff, LineKind, Snapshot};
use gitrust_core::worker::{Event, Job, Op, Worker};

const STORAGE_KEY: &str = "gitrust-state";
const AUTO_REFRESH: Duration = Duration::from_secs(10);

#[derive(Serialize, Deserialize, Default)]
struct Persisted {
    repos: Vec<PathBuf>,
    current: Option<usize>,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Popup {
    None,
    Repos,
    Branches,
}

struct Toast {
    text: String,
    error: bool,
    at: Instant,
}

pub struct GitrustApp {
    persisted: Persisted,
    worker: Worker,

    snapshot: Option<Snapshot>,
    snap_gen: u64,
    snap_inflight: bool,
    snap_error: Option<String>,
    last_refresh: Instant,
    was_focused: bool,

    /// Files the user unchecked. Everything else is included in the commit.
    excluded: HashSet<String>,
    selected_file: Option<String>,
    diff: Option<FileDiff>,
    diff_width: f32,
    diff_gen: u64,
    diff_loading: bool,

    summary: String,
    description: String,

    busy: Option<Op>,
    progress: Option<String>,
    toast: Option<Toast>,

    popup: Popup,
    branch_filter: String,
    new_branch: String,
    add_path: String,
    confirm_discard: Option<Vec<String>>,
}

impl GitrustApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);
        let persisted: Persisted = cc
            .storage
            .and_then(|s| eframe::get_value(s, STORAGE_KEY))
            .unwrap_or_default();
        let mut app = Self {
            persisted,
            worker: {
                let ctx = cc.egui_ctx.clone();
                Worker::new(move || ctx.request_repaint())
            },
            snapshot: None,
            snap_gen: 0,
            snap_inflight: false,
            snap_error: None,
            last_refresh: Instant::now(),
            was_focused: true,
            excluded: HashSet::new(),
            selected_file: None,
            diff: None,
            diff_width: 0.0,
            diff_gen: 0,
            diff_loading: false,
            summary: String::new(),
            description: String::new(),
            busy: None,
            progress: None,
            toast: None,
            popup: Popup::None,
            branch_filter: String::new(),
            new_branch: String::new(),
            add_path: String::new(),
            confirm_discard: None,
        };
        // Allow `gitrust <path>` to open/add a repository directly.
        if let Some(arg) = std::env::args().nth(1) {
            app.worker.run(Job::AddRepo {
                path: PathBuf::from(arg),
                init: false,
            });
        }
        app.refresh();
        app
    }

    fn current_repo(&self) -> Option<&Path> {
        self.persisted
            .current
            .and_then(|i| self.persisted.repos.get(i))
            .map(PathBuf::as_path)
    }

    fn repo_name(p: &Path) -> String {
        p.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.display().to_string())
    }

    // ---------------------------------------------------------------- jobs

    fn refresh(&mut self) {
        let Some(repo) = self.current_repo().map(Path::to_path_buf) else {
            return;
        };
        self.snap_gen += 1;
        self.snap_inflight = true;
        self.last_refresh = Instant::now();
        self.worker.run(Job::Snapshot {
            generation: self.snap_gen,
            repo,
        });
    }

    fn request_diff(&mut self) {
        let (Some(repo), Some(file)) = (
            self.current_repo().map(Path::to_path_buf),
            self.selected_file.clone(),
        ) else {
            return;
        };
        self.diff_gen += 1;
        self.diff_loading = true;
        self.worker.run(Job::Diff {
            generation: self.diff_gen,
            repo,
            file,
        });
    }

    fn start_op(&mut self, op: Op, job: Job) {
        if op.exclusive() && self.busy.is_some() {
            return;
        }
        if op.exclusive() {
            self.busy = Some(op);
            self.progress = Some(format!("{}…", op.label()));
        }
        self.worker.run(job);
    }

    fn switch_repo(&mut self, idx: usize) {
        self.persisted.current = Some(idx);
        self.snapshot = None;
        self.snap_error = None;
        self.selected_file = None;
        self.diff = None;
        self.excluded.clear();
        self.summary.clear();
        self.description.clear();
        self.popup = Popup::None;
        self.refresh();
    }

    fn add_repo(&mut self, path: PathBuf) {
        if let Some(i) = self.persisted.repos.iter().position(|p| *p == path) {
            self.switch_repo(i);
        } else {
            self.persisted.repos.push(path);
            self.switch_repo(self.persisted.repos.len() - 1);
        }
    }

    fn notify(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            error,
            at: Instant::now(),
        });
    }

    fn handle_events(&mut self) {
        while let Ok(ev) = self.worker.rx.try_recv() {
            match ev {
                Event::Snapshot { generation, result } => {
                    if generation != self.snap_gen {
                        continue; // stale
                    }
                    self.snap_inflight = false;
                    match result {
                        Ok(snap) => {
                            let paths: HashSet<&str> =
                                snap.changes.iter().map(|c| c.path.as_str()).collect();
                            self.excluded.retain(|p| paths.contains(p.as_str()));
                            match &self.selected_file {
                                Some(sel) if !paths.contains(sel.as_str()) => {
                                    self.selected_file = None;
                                    self.diff = None;
                                }
                                _ => {}
                            }
                            if self.selected_file.is_none() {
                                self.selected_file = snap.changes.first().map(|c| c.path.clone());
                            }
                            self.snapshot = Some(snap);
                            self.snap_error = None;
                            self.request_diff();
                        }
                        Err(e) => self.snap_error = Some(e),
                    }
                }
                Event::Diff { generation, result } => {
                    if generation != self.diff_gen {
                        continue;
                    }
                    self.diff_loading = false;
                    match result {
                        Ok(d) => {
                            let max_chars = d.lines.iter().map(|l| l.text.len()).max().unwrap_or(0);
                            self.diff_width = max_chars as f32;
                            self.diff = Some(d);
                        }
                        Err(e) => {
                            self.diff = None;
                            self.notify(format!("Diff failed: {e}"), true);
                        }
                    }
                }
                Event::Progress(p) => self.progress = Some(p),
                Event::OpDone { op, result } => {
                    if op.exclusive() {
                        self.busy = None;
                        self.progress = None;
                    }
                    match result {
                        Ok(msg) => {
                            if op == Op::Commit {
                                self.summary.clear();
                                self.description.clear();
                            }
                            self.notify(msg, false);
                        }
                        Err(e) => self.notify(e, true),
                    }
                    self.refresh();
                }
                Event::RepoAdded(result) => match result {
                    Ok(path) => self.add_repo(path),
                    Err(e) => self.notify(format!("Not a git repository: {e}"), true),
                },
                // Compare / log / clone are only requested by the TUI so far.
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------------ UI

    fn toolbar(&mut self, ui: &mut Ui) {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let repo_label = self
                .current_repo()
                .map(Self::repo_name)
                .unwrap_or_else(|| "Choose a repository".into());
            if toolbar_button(
                ui,
                "Repository",
                &repo_label,
                260.0,
                self.popup == Popup::Repos,
            )
            .clicked()
            {
                self.popup = if self.popup == Popup::Repos {
                    Popup::None
                } else {
                    Popup::Repos
                };
            }
            ui.separator();

            let Some(snap) = &self.snapshot else { return };
            let branch_label = snap.head_desc.clone();
            if toolbar_button(
                ui,
                "Branch",
                &branch_label,
                240.0,
                self.popup == Popup::Branches,
            )
            .clicked()
            {
                self.popup = if self.popup == Popup::Branches {
                    Popup::None
                } else {
                    Popup::Branches
                };
                self.branch_filter.clear();
            }
            ui.separator();

            let (caption, label, action) = sync_action(snap);
            let busy_net = matches!(self.busy, Some(Op::Fetch | Op::Pull | Op::Push));
            let label = if busy_net {
                self.busy
                    .map(|b| format!("{}…", b.label()))
                    .unwrap_or_default()
            } else {
                label
            };
            let resp = toolbar_button(ui, caption, &label, 240.0, false);
            if resp.clicked()
                && !busy_net
                && self.busy.is_none()
                && let (Some(action), Some(repo)) =
                    (action, self.current_repo().map(Path::to_path_buf))
            {
                let job = match action {
                    Op::Pull => Job::Pull { repo },
                    Op::Push => Job::Push { repo },
                    _ => Job::Fetch { repo },
                };
                self.start_op(action, job);
            }
            if action.is_some() && action != Some(Op::Fetch) && !busy_net {
                ui.add_space(4.0);
                if ui
                    .add_enabled(self.busy.is_none(), egui::Button::new("⟳ Fetch"))
                    .on_hover_text("Fetch from remote")
                    .clicked()
                    && let Some(repo) = self.current_repo().map(Path::to_path_buf)
                {
                    self.start_op(Op::Fetch, Job::Fetch { repo });
                }
            }
            if busy_net {
                ui.add_space(8.0);
                ui.spinner();
            }
        });
    }

    fn repo_popup(&mut self, ctx: &egui::Context) {
        let mut open_idx = None;
        let mut remove_idx = None;
        let mut pick = None::<bool>;
        let resp = egui::Window::new("repos")
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .fixed_pos(egui::pos2(8.0, 58.0))
            .default_width(380.0)
            .show(ctx, |ui| {
                ui.set_width(380.0);
                ui.label(RichText::new("Repositories").strong());
                ui.separator();
                if self.persisted.repos.is_empty() {
                    ui.label(RichText::new("No repositories yet.").color(theme::TEXT_DIM));
                }
                ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                    for (i, p) in self.persisted.repos.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let sel = self.persisted.current == Some(i);
                            let r = ui
                                .selectable_label(sel, Self::repo_name(p))
                                .on_hover_text(p.display().to_string());
                            if r.clicked() {
                                open_idx = Some(i);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .small_button("✕")
                                    .on_hover_text("Remove from list")
                                    .clicked()
                                {
                                    remove_idx = Some(i);
                                }
                            });
                        });
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Add existing…").clicked() {
                        pick = Some(false);
                    }
                    if ui.button("Create new…").clicked() {
                        pick = Some(true);
                    }
                });
                ui.horizontal(|ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.add_path)
                            .hint_text("or paste a folder path")
                            .desired_width(290.0),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if (ui.button("Add").clicked() || enter) && !self.add_path.trim().is_empty() {
                        let path = PathBuf::from(self.add_path.trim());
                        self.add_path.clear();
                        self.start_op(Op::AddRepo, Job::AddRepo { path, init: false });
                    }
                });
            });

        if let Some(i) = open_idx {
            self.switch_repo(i);
        }
        if let Some(i) = remove_idx {
            self.persisted.repos.remove(i);
            match self.persisted.current {
                Some(c) if c == i => {
                    self.persisted.current = None;
                    self.snapshot = None;
                    self.diff = None;
                    self.selected_file = None;
                }
                Some(c) if c > i => self.persisted.current = Some(c - 1),
                _ => {}
            }
        }
        if let Some(init) = pick {
            // The native dialog is modal anyway; running it here is fine.
            if let Some(path) = rfd::FileDialog::new().pick_folder() {
                self.start_op(Op::AddRepo, Job::AddRepo { path, init });
            }
        }
        if let Some(r) = resp
            && r.response.clicked_elsewhere()
            && pointer_below_toolbar(ctx)
        {
            self.popup = Popup::None;
        }
    }

    fn branch_popup(&mut self, ctx: &egui::Context) {
        let Some(snap) = &self.snapshot else { return };
        let mut checkout: Option<(String, bool)> = None;
        let mut create: Option<String> = None;
        let filter = self.branch_filter.to_lowercase();
        let resp = egui::Window::new("branches")
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .fixed_pos(egui::pos2(270.0, 58.0))
            .show(ctx, |ui| {
                ui.set_width(360.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.branch_filter)
                        .hint_text("Filter branches")
                        .desired_width(f32::INFINITY),
                )
                .request_focus();
                ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                    for remote in [false, true] {
                        let items: Vec<_> = snap
                            .branches
                            .iter()
                            .filter(|b| b.is_remote == remote)
                            .filter(|b| {
                                filter.is_empty() || b.name.to_lowercase().contains(&filter)
                            })
                            .collect();
                        if items.is_empty() {
                            continue;
                        }
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(if remote { "REMOTE" } else { "LOCAL" })
                                .small()
                                .color(theme::TEXT_DIM),
                        );
                        for b in items {
                            let text = if b.is_head {
                                RichText::new(format!("✔ {}", b.name)).color(theme::ACCENT)
                            } else {
                                RichText::new(&b.name)
                            };
                            let mut r = ui.selectable_label(b.is_head, text);
                            if let Some(up) = &b.upstream {
                                r = r.on_hover_text(format!("tracks {up}"));
                            }
                            if r.clicked() && !b.is_head {
                                checkout = Some((b.name.clone(), b.is_remote));
                            }
                        }
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.new_branch)
                            .hint_text("new-branch-name")
                            .desired_width(240.0),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let valid = !self.new_branch.trim().is_empty();
                    if ui
                        .add_enabled(valid, egui::Button::new("Create branch"))
                        .clicked()
                        || (enter && valid)
                    {
                        create = Some(self.new_branch.trim().to_string());
                    }
                });
                ui.label(
                    RichText::new(format!("New branches start from {}", snap.head_desc))
                        .small()
                        .color(theme::TEXT_DIM),
                );
            });

        let repo = self.current_repo().map(Path::to_path_buf);
        if let (Some((name, is_remote)), Some(repo)) = (checkout, repo.clone()) {
            self.popup = Popup::None;
            self.start_op(
                Op::Checkout,
                Job::Checkout {
                    repo,
                    name,
                    is_remote,
                },
            );
        }
        if let (Some(name), Some(repo)) = (create, repo) {
            self.popup = Popup::None;
            self.new_branch.clear();
            self.start_op(Op::CreateBranch, Job::CreateBranch { repo, name });
        }
        if let Some(r) = resp
            && r.response.clicked_elsewhere()
            && pointer_below_toolbar(ctx)
        {
            self.popup = Popup::None;
        }
    }

    fn changes_panel(&mut self, ui: &mut Ui) {
        let Some(snap) = &self.snapshot else { return };
        let branch = snap.head_branch.clone().unwrap_or_else(|| "HEAD".into());
        let total = snap.changes.len();
        let included = total - self.excluded.len();
        let state_note = snap.state_note.clone();

        // Commit box pinned to the bottom of the sidebar.
        Panel::bottom("commit_box")
            .resizable(false)
            .frame(egui::Frame::new().fill(theme::PANEL).inner_margin(10.0))
            .show(ui, |ui| {
                if let Some(note) = &state_note {
                    ui.colored_label(theme::CONFLICT, note);
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.summary)
                        .hint_text("Summary (required)")
                        .desired_width(f32::INFINITY),
                );
                ui.add(
                    egui::TextEdit::multiline(&mut self.description)
                        .hint_text("Description")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );
                let can_commit =
                    !self.summary.trim().is_empty() && included > 0 && self.busy.is_none();
                let label = RichText::new(format!("Commit {included} file(s) to {branch}"))
                    .strong()
                    .color(if can_commit {
                        Color32::BLACK
                    } else {
                        theme::TEXT_DIM
                    });
                let btn = egui::Button::new(label)
                    .fill(if can_commit {
                        theme::ACCENT
                    } else {
                        theme::SURFACE
                    })
                    .min_size(vec2(ui.available_width(), 32.0));
                let shortcut =
                    ui.input(|i| i.modifiers.command && i.key_pressed(Key::Enter)) && can_commit;
                if ui
                    .add_enabled(can_commit, btn)
                    .on_hover_text("Ctrl/⌘ + Enter")
                    .clicked()
                    || shortcut
                {
                    let include: Vec<String> = self
                        .snapshot
                        .as_ref()
                        .map(|s| s.changes.as_slice())
                        .unwrap_or_default()
                        .iter()
                        .filter(|c| !self.excluded.contains(&c.path))
                        .map(|c| c.path.clone())
                        .collect();
                    let mut message = self.summary.trim().to_string();
                    if !self.description.trim().is_empty() {
                        message.push_str("\n\n");
                        message.push_str(self.description.trim());
                    }
                    if let Some(repo) = self.current_repo().map(Path::to_path_buf) {
                        self.start_op(
                            Op::Commit,
                            Job::Commit {
                                repo,
                                include,
                                message,
                            },
                        );
                    }
                }
            });

        // Header with select-all.
        let snap = self.snapshot.as_ref().unwrap();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let mut all = included == total && total > 0;
            if ui.checkbox(&mut all, "").changed() {
                if all {
                    self.excluded.clear();
                } else {
                    self.excluded = snap.changes.iter().map(|c| c.path.clone()).collect();
                }
            }
            ui.label(
                RichText::new(format!(
                    "{total} changed file{}",
                    if total == 1 { "" } else { "s" }
                ))
                .strong(),
            );
            if self.snap_inflight {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.spinner());
            }
        });
        ui.separator();

        if total == 0 {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No local changes").color(theme::TEXT_DIM));
            });
            return;
        }

        // Virtualised list: only visible rows are laid out, so 100k files is fine.
        let row_h = 24.0;
        let mut clicked: Option<String> = None;
        let mut toggled: Option<String> = None;
        let mut discard: Option<Vec<String>> = None;
        let mut copy: Option<String> = None;
        ui.spacing_mut().item_spacing.y = 0.0;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_h, total, |ui, range| {
                for change in &snap.changes[range] {
                    let selected = self.selected_file.as_deref() == Some(change.path.as_str());
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                    let painter = ui.painter_at(rect);
                    if selected {
                        painter.rect_filled(rect, 3.0, theme::SURFACE_HI);
                        painter.rect_filled(
                            egui::Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
                            0.0,
                            theme::ACCENT,
                        );
                    } else if resp.hovered() {
                        painter.rect_filled(rect, 3.0, theme::SURFACE);
                    }
                    // Checkbox area.
                    let cb_rect = egui::Rect::from_center_size(
                        egui::pos2(rect.left() + 16.0, rect.center().y),
                        vec2(14.0, 14.0),
                    );
                    let included = !self.excluded.contains(&change.path);
                    painter.rect_stroke(
                        cb_rect,
                        3.0,
                        Stroke::new(1.0, theme::TEXT_DIM),
                        egui::StrokeKind::Inside,
                    );
                    if included {
                        painter.rect_filled(cb_rect.shrink(3.0), 1.5, theme::ACCENT);
                    }
                    // Path: dir dim, filename bright.
                    let (dir, file) = match change.path.rfind('/') {
                        Some(i) => (&change.path[..=i], &change.path[i + 1..]),
                        None => ("", change.path.as_str()),
                    };
                    let font = FontId::proportional(13.5);
                    let mut x = rect.left() + 32.0;
                    let y = rect.center().y;
                    let r1 = painter.text(
                        egui::pos2(x, y),
                        Align2::LEFT_CENTER,
                        file,
                        font.clone(),
                        theme::TEXT,
                    );
                    x = r1.right() + 6.0;
                    if !dir.is_empty() {
                        painter.text(
                            egui::pos2(x, y),
                            Align2::LEFT_CENTER,
                            dir,
                            FontId::proportional(12.0),
                            theme::TEXT_DIM,
                        );
                    }
                    // Status badge on the right.
                    let color = kind_color(change.kind);
                    let badge = egui::Rect::from_center_size(
                        egui::pos2(rect.right() - 16.0, y),
                        vec2(18.0, 16.0),
                    );
                    painter.rect_filled(badge, 3.0, theme::BG);
                    painter.text(
                        badge.center(),
                        Align2::CENTER_CENTER,
                        change.kind.letter(),
                        FontId::monospace(11.0),
                        color,
                    );

                    if resp.clicked() {
                        let pos = resp.interact_pointer_pos().unwrap_or_default();
                        if pos.x < rect.left() + 30.0 {
                            toggled = Some(change.path.clone());
                        } else {
                            clicked = Some(change.path.clone());
                        }
                    }
                    resp.on_hover_text(&change.path).context_menu(|ui| {
                        if ui.button("Discard changes…").clicked() {
                            discard = Some(vec![change.path.clone()]);
                            ui.close();
                        }
                        if ui.button("Copy path").clicked() {
                            copy = Some(change.path.clone());
                            ui.close();
                        }
                    });
                }
            });

        if let Some(p) = toggled
            && !self.excluded.remove(&p)
        {
            self.excluded.insert(p);
        }
        if let Some(p) = clicked
            && self.selected_file.as_deref() != Some(p.as_str())
        {
            self.selected_file = Some(p);
            self.request_diff();
        }
        if let Some(d) = discard {
            self.confirm_discard = Some(d);
        }
        if let Some(c) = copy {
            ui.ctx().copy_text(c);
        }
    }

    fn diff_view(&mut self, ui: &mut Ui) {
        let Some(diff) = &self.diff else {
            ui.centered_and_justified(|ui| {
                let msg = if self.diff_loading {
                    "Loading diff…"
                } else {
                    "Select a file to see its changes"
                };
                ui.label(RichText::new(msg).color(theme::TEXT_DIM));
            });
            return;
        };

        ui.horizontal(|ui| {
            ui.label(RichText::new(&diff.path).monospace().strong());
            if self.diff_loading {
                ui.spinner();
            }
        });
        ui.separator();

        if diff.binary {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("Binary file changed").color(theme::TEXT_DIM));
            });
            return;
        }
        if diff.truncated {
            ui.colored_label(
                theme::MODIFIED,
                format!(
                    "Diff truncated to the first {} lines.",
                    gitrust_core::git_ops::MAX_DIFF_LINES
                ),
            );
        }

        let font = FontId::monospace(13.0);
        let char_w = ui.fonts_mut(|f| f.glyph_width(&font, 'M'));
        let row_h = 18.0;
        let gutter = 92.0;
        let content_w = (gutter + self.diff_width * char_w + 24.0).max(ui.available_width());

        ui.spacing_mut().item_spacing.y = 0.0;
        ScrollArea::both().auto_shrink([false, false]).show_rows(
            ui,
            row_h,
            diff.lines.len(),
            |ui, range| {
                for line in &diff.lines[range] {
                    let (rect, _) = ui.allocate_exact_size(vec2(content_w, row_h), Sense::hover());
                    let painter = ui.painter();
                    let (bg, fg, sign) = match line.kind {
                        LineKind::Added => (theme::ADDED_BG, theme::ADDED, "+"),
                        LineKind::Removed => (theme::REMOVED_BG, theme::REMOVED, "-"),
                        LineKind::Hunk => (theme::HUNK_BG, theme::RENAMED, ""),
                        LineKind::Meta => (Color32::TRANSPARENT, theme::TEXT_DIM, ""),
                        LineKind::Context => (Color32::TRANSPARENT, theme::TEXT, " "),
                    };
                    if bg != Color32::TRANSPARENT {
                        painter.rect_filled(rect, 0.0, bg);
                    }
                    let y = rect.center().y;
                    let num = |n: Option<u32>| n.map(|n| n.to_string()).unwrap_or_default();
                    let small = FontId::monospace(11.5);
                    painter.text(
                        egui::pos2(rect.left() + 36.0, y),
                        Align2::RIGHT_CENTER,
                        num(line.old_no),
                        small.clone(),
                        theme::TEXT_DIM,
                    );
                    painter.text(
                        egui::pos2(rect.left() + 74.0, y),
                        Align2::RIGHT_CENTER,
                        num(line.new_no),
                        small,
                        theme::TEXT_DIM,
                    );
                    let text_color = if line.kind == LineKind::Context {
                        theme::TEXT
                    } else {
                        fg
                    };
                    painter.text(
                        egui::pos2(rect.left() + 80.0, y),
                        Align2::LEFT_CENTER,
                        sign,
                        font.clone(),
                        fg,
                    );
                    painter.text(
                        egui::pos2(rect.left() + gutter, y),
                        Align2::LEFT_CENTER,
                        &line.text,
                        font.clone(),
                        text_color,
                    );
                }
            },
        );
    }

    fn welcome(&mut self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.25);
            ui.label(
                RichText::new("gitrust")
                    .size(36.0)
                    .strong()
                    .color(theme::ACCENT),
            );
            ui.label(RichText::new("A fast desktop git client").color(theme::TEXT_DIM));
            ui.add_space(24.0);
            if ui
                .add(egui::Button::new("Add an existing repository…").min_size(vec2(260.0, 34.0)))
                .clicked()
                && let Some(path) = rfd::FileDialog::new().pick_folder()
            {
                self.start_op(Op::AddRepo, Job::AddRepo { path, init: false });
            }
            if ui
                .add(egui::Button::new("Create a new repository…").min_size(vec2(260.0, 34.0)))
                .clicked()
                && let Some(path) = rfd::FileDialog::new().pick_folder()
            {
                self.start_op(Op::AddRepo, Job::AddRepo { path, init: true });
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new("Tip: run `gitrust <path>` to open a repository directly")
                    .small()
                    .color(theme::TEXT_DIM),
            );
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal_centered(|ui| {
            if let Some(p) = &self.progress {
                ui.spinner();
                ui.label(RichText::new(p).color(theme::TEXT_DIM));
            } else if let Some(t) = &self.toast {
                let color = if t.error {
                    theme::REMOVED
                } else {
                    theme::ADDED
                };
                ui.label(RichText::new(&t.text).color(color));
            } else if let Some(e) = &self.snap_error {
                ui.label(RichText::new(e).color(theme::REMOVED));
            } else if let Some(p) = self.current_repo() {
                ui.label(
                    RichText::new(p.display().to_string())
                        .small()
                        .color(theme::TEXT_DIM),
                );
            }
        });
    }

    fn discard_dialog(&mut self, ctx: &egui::Context) {
        let Some(paths) = self.confirm_discard.clone() else {
            return;
        };
        let mut close = false;
        egui::Window::new("Discard changes?")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label("This permanently discards your changes to:");
                for p in paths.iter().take(10) {
                    ui.label(RichText::new(p).monospace());
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Discard").color(Color32::BLACK))
                                .fill(theme::REMOVED),
                        )
                        .clicked()
                    {
                        if let Some(repo) = self.current_repo().map(Path::to_path_buf) {
                            self.start_op(
                                Op::Discard,
                                Job::Discard {
                                    repo,
                                    paths: paths.clone(),
                                },
                            );
                        }
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if close || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.confirm_discard = None;
        }
    }
}

impl eframe::App for GitrustApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events();

        // Refresh when the window regains focus (the user may have edited
        // files in another app) and periodically while focused.
        let focused = ctx.input(|i| i.focused);
        if focused && !self.was_focused && !self.snap_inflight {
            self.refresh();
        }
        self.was_focused = focused;
        if focused
            && !self.snap_inflight
            && self.busy.is_none()
            && self.last_refresh.elapsed() > AUTO_REFRESH
        {
            self.refresh();
        }
        if ctx.input(|i| i.key_pressed(Key::F5) || (i.modifiers.command && i.key_pressed(Key::R))) {
            self.refresh();
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.popup = Popup::None;
        }
        if let Some(t) = &self.toast
            && t.at.elapsed() > Duration::from_secs(if t.error { 12 } else { 5 })
        {
            self.toast = None;
        }
        // Wake up for the periodic refresh and toast expiry even when idle.
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        Panel::top("toolbar")
            .exact_size(52.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(6, 4)),
            )
            .show(ui, |ui| self.toolbar(ui));

        Panel::bottom("status")
            .exact_size(24.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(10, 2)),
            )
            .show(ui, |ui| self.status_bar(ui));

        if self.current_repo().is_none() {
            egui::CentralPanel::default().show(ui, |ui| self.welcome(ui));
        } else if self.snapshot.is_none() {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    if let Some(e) = &self.snap_error {
                        ui.label(
                            RichText::new(format!("Could not open repository: {e}"))
                                .color(theme::REMOVED),
                        );
                    } else {
                        ui.spinner();
                    }
                });
            });
        } else {
            Panel::left("changes")
                .resizable(true)
                .default_size(340.0)
                .size_range(220.0..=700.0)
                .frame(
                    egui::Frame::new()
                        .fill(theme::PANEL)
                        .inner_margin(egui::Margin::symmetric(6, 0)),
                )
                .show(ui, |ui| self.changes_panel(ui));
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(theme::BG).inner_margin(8.0))
                .show(ui, |ui| self.diff_view(ui));
        }

        match self.popup {
            Popup::Repos => self.repo_popup(&ctx),
            Popup::Branches => self.branch_popup(&ctx),
            Popup::None => {}
        }
        self.discard_dialog(&ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, STORAGE_KEY, &self.persisted);
    }
}

// ------------------------------------------------------------------ helpers

fn kind_color(k: ChangeKind) -> Color32 {
    match k {
        ChangeKind::Added => theme::ADDED,
        ChangeKind::Modified | ChangeKind::TypeChange => theme::MODIFIED,
        ChangeKind::Deleted => theme::REMOVED,
        ChangeKind::Renamed => theme::RENAMED,
        ChangeKind::Conflicted => theme::CONFLICT,
    }
}

/// Picks the primary sync action for the toolbar, GitHub-Desktop style.
fn sync_action(snap: &Snapshot) -> (&'static str, String, Option<Op>) {
    if !snap.has_remote {
        return ("No remote", "Local only".into(), None);
    }
    if snap.head_branch.is_some() && snap.upstream.is_none() {
        return (
            "Not on remote yet",
            "Publish branch ↑".into(),
            Some(Op::Push),
        );
    }
    if snap.behind > 0 {
        let extra = if snap.ahead > 0 {
            format!("  ↑{}", snap.ahead)
        } else {
            String::new()
        };
        return (
            "Remote has new commits",
            format!("Pull ↓{}{extra}", snap.behind),
            Some(Op::Pull),
        );
    }
    if snap.ahead > 0 {
        return (
            "Ready to share",
            format!("Push ↑{}", snap.ahead),
            Some(Op::Push),
        );
    }
    ("In sync", "Fetch origin".into(), Some(Op::Fetch))
}

fn toolbar_button(
    ui: &mut Ui,
    caption: &str,
    value: &str,
    width: f32,
    open: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 44.0), Sense::click());
    let painter = ui.painter_at(rect);
    if open {
        painter.rect_filled(rect, 4.0, theme::SURFACE_HI);
    } else if resp.hovered() {
        painter.rect_filled(rect, 4.0, theme::SURFACE);
    }
    let x = rect.left() + 12.0;
    painter.text(
        egui::pos2(x, rect.top() + 13.0),
        Align2::LEFT_CENTER,
        caption,
        FontId::proportional(11.0),
        theme::TEXT_DIM,
    );
    // Clip long names.
    let max_chars = ((width - 40.0) / 7.5) as usize;
    let shown: String = if value.chars().count() > max_chars {
        let mut s: String = value.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    } else {
        value.to_string()
    };
    painter.text(
        egui::pos2(x, rect.top() + 30.0),
        Align2::LEFT_CENTER,
        shown,
        FontId::proportional(14.5),
        theme::TEXT,
    );
    painter.text(
        egui::pos2(rect.right() - 14.0, rect.center().y),
        Align2::CENTER_CENTER,
        "▾",
        FontId::proportional(12.0),
        theme::TEXT_DIM,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Avoid closing a popup on the same click that opened it from the toolbar.
fn pointer_below_toolbar(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.pointer.interact_pos().is_some_and(|p| p.y > 56.0))
}
