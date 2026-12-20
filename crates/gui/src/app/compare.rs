//! Compare tab: pick a base and a compare branch, see commits on each side,
//! changed files with line counts, and each file's diff. Same data as the
//! TUI's Compare tab (`gitrust_core::compare`), computed on the worker.
//!
//! Colours follow the shared tokens: green/red for line counts, the change
//! kind colours for file letters, neutral ink for selection. Nothing here is
//! unshared local work, so the accent colour is not used.

use super::*;
use gitrust_core::compare::{self, Comparison};

/// Which list the left panel shows.
#[derive(Default, PartialEq, Eq, Clone, Copy)]
pub(super) enum CompareList {
    #[default]
    Files,
    Commits,
}

#[derive(Default)]
pub(super) struct CompareState {
    base: Option<String>,
    head: Option<String>,
    /// Head was picked by hand; otherwise it follows the checked-out branch.
    head_pinned: bool,
    generation: u64,
    loading: bool,
    /// (base, head, HEAD oid) of the last request, so the comparison is
    /// re-run when either side or the checkout changes, and not every frame.
    requested_for: Option<(String, String, Option<String>)>,
    started: Option<Instant>,
    took: Option<Duration>,
    result: Option<Result<Comparison, String>>,
    list: CompareList,
    selected_file: Option<String>,
    selected_commit: Option<String>,
    diff: Option<FileDiff>,
    diff_gen: u64,
    diff_loading: Option<Instant>,
    filter: String,
}

/// Selected rows use neutral ink, not the theme's violet selection, which
/// is kept for unshared work and text selection.
fn neutral_selection(ui: &mut Ui) {
    let v = ui.visuals_mut();
    v.selection.bg_fill = theme::SURFACE_HI;
    v.selection.stroke = Stroke::new(1.0, theme::TEXT);
}

/// One row of the commits list: a side heading or a commit.
enum CommitRow<'a> {
    Heading(String),
    Commit(&'a CommitInfo),
    More,
}

const FILE_ROW: f32 = 28.0;
const COMMIT_ROW: f32 = 44.0;

impl GitrustApp {
    /// Compare `head` against the current branch (branch list's context menu).
    pub(super) fn open_compare(&mut self, head: String) {
        let current = self.snapshot.as_ref().and_then(|s| s.head_branch.clone());
        if let Some(cur) = current
            && cur != head
        {
            self.cmp.base = Some(cur);
        }
        self.cmp.head = Some(head);
        self.cmp.head_pinned = true;
        self.cmp.list = CompareList::Files;
        self.tab = Tab::Compare;
        self.compare_tick();
    }

    /// Forget the last result's key so the next frame re-runs the
    /// comparison (after fetch, pull, merge, commit…).
    pub(super) fn compare_invalidate(&mut self) {
        self.cmp.requested_for = None;
    }

    /// Fills in default sides and requests a comparison when they changed.
    /// Called every frame while the Compare tab is open; cheap when idle.
    pub(super) fn compare_tick(&mut self) {
        let Some(snap) = &self.snapshot else { return };
        if self.cmp.base.is_none() {
            self.cmp.base =
                compare::default_base_among(snap.branches.iter().map(|b| b.name.as_str()));
        }
        if !self.cmp.head_pinned {
            self.cmp.head = Some(snap.head_branch.clone().unwrap_or_else(|| "HEAD".into()));
        }
        let (Some(base), Some(head)) = (self.cmp.base.clone(), self.cmp.head.clone()) else {
            return;
        };
        if base == head {
            return;
        }
        let key = (base.clone(), head.clone(), snap.head_oid.clone());
        if self.cmp.requested_for.as_ref() == Some(&key) {
            return;
        }
        let Some(repo) = self.current_repo().map(Path::to_path_buf) else {
            return;
        };
        self.cmp.requested_for = Some(key);
        self.cmp.generation += 1;
        self.cmp.loading = true;
        self.cmp.started = Some(Instant::now());
        self.worker.run(Job::Compare {
            generation: self.cmp.generation,
            repo,
            base,
            head,
        });
    }

    pub(super) fn on_compare(&mut self, generation: u64, result: Result<Comparison, String>) {
        if generation != self.cmp.generation {
            return;
        }
        self.cmp.loading = false;
        self.cmp.took = self.cmp.started.take().map(|t| t.elapsed());
        // Keep the selected file if it is still in the list.
        let keep = match (&result, &self.cmp.selected_file) {
            (Ok(c), Some(sel)) => c.files.iter().any(|f| &f.path == sel),
            _ => false,
        };
        if !keep {
            self.cmp.selected_file = result
                .as_ref()
                .ok()
                .and_then(|c| c.files.first())
                .map(|f| f.path.clone());
        }
        self.cmp.result = Some(result);
        self.cmp.diff = None;
        self.request_compare_diff();
    }

    pub(super) fn on_compare_diff(&mut self, generation: u64, result: Result<FileDiff, String>) {
        if generation != self.cmp.diff_gen {
            return;
        }
        self.cmp.diff_loading = None;
        match result {
            Ok(d) => self.cmp.diff = Some(d),
            Err(e) => {
                self.cmp.diff = None;
                self.notify(format!("Diff failed: {e}"), true);
            }
        }
    }

    fn request_compare_diff(&mut self) {
        let Some(Ok(c)) = &self.cmp.result else {
            return;
        };
        let Some(f) = self
            .cmp
            .selected_file
            .as_ref()
            .and_then(|p| c.files.iter().find(|f| &f.path == p))
        else {
            return;
        };
        let Some(repo) = self.current_repo().map(Path::to_path_buf) else {
            return;
        };
        self.cmp.diff_gen += 1;
        self.cmp.diff_loading = Some(Instant::now());
        self.worker.run(Job::CompareDiff {
            generation: self.cmp.diff_gen,
            repo,
            base: c.base.clone(),
            head: c.head.clone(),
            path: f.path.clone(),
            old_path: f.old_path.clone(),
        });
    }

    /// Branch picker for one side. Returns the picked name.
    fn branch_combo(&mut self, ui: &mut Ui, id: &str, current: Option<&str>) -> Option<String> {
        let snap = self.snapshot.as_ref()?;
        let mut picked = None;
        let filter = self.cmp.filter.to_lowercase();
        // The combo adds its arrow and padding outside `width`.
        let width = (ui.available_width() - 22.0).max(60.0);
        let label = current.unwrap_or("Pick a branch");
        egui::ComboBox::from_id_salt(id)
            .selected_text(RichText::new(clip(label, ((width - 30.0) / 7.2) as usize)))
            .width(width)
            .height(360.0)
            .show_ui(ui, |ui| {
                neutral_selection(ui);
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.cmp.filter)
                        .hint_text("Filter branches")
                        .desired_width(f32::INFINITY),
                );
                r.request_focus();
                for remote in [false, true] {
                    let mut first = true;
                    for b in snap.branches.iter().filter(|b| {
                        b.is_remote == remote
                            && (filter.is_empty() || b.name.to_lowercase().contains(&filter))
                    }) {
                        if first {
                            ui.label(
                                RichText::new(if remote { "Remote" } else { "Local" })
                                    .size(theme::SIZE_META)
                                    .color(theme::TEXT_DIM),
                            );
                            first = false;
                        }
                        let sel = current == Some(b.name.as_str());
                        let text = if b.is_head {
                            format!("{} (checked out)", b.name)
                        } else {
                            b.name.clone()
                        };
                        if ui.selectable_label(sel, text).clicked() {
                            picked = Some(b.name.clone());
                        }
                    }
                }
            });
        if picked.is_some() {
            self.cmp.filter.clear();
        }
        picked
    }

    /// Left panel of the Compare tab.
    pub(super) fn compare_panel(&mut self, ui: &mut Ui) {
        self.compare_tick();
        ui.add_space(6.0);

        // Sides: base on top, compare below, swap on the right.
        let base = self.cmp.base.clone();
        let head = self.cmp.head.clone();
        let mut new_base = None;
        let mut new_head = None;
        let mut swap = false;
        // Swap button first, from the right, so the pickers get exactly the
        // width that is left and never push the panel wider.
        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            let can_swap = base.is_some() && head.is_some();
            if ui
                .add_enabled(can_swap, egui::Button::new("⇅").min_size(vec2(30.0, 50.0)))
                .on_hover_text("Swap base and compare")
                .clicked()
            {
                swap = true;
            }
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                for (id, caption, side, out) in [
                    ("cmp_base", "Base", base.as_deref(), &mut new_base),
                    ("cmp_head", "Compare", head.as_deref(), &mut new_head),
                ] {
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            vec2(58.0, 22.0),
                            egui::Label::new(
                                RichText::new(caption)
                                    .size(theme::SIZE_META)
                                    .color(theme::TEXT_DIM),
                            ),
                        );
                        *out = self.branch_combo(ui, id, side);
                    });
                }
            });
        });
        let changed = new_base.is_some() || new_head.is_some() || swap;
        if let Some(b) = new_base {
            self.cmp.base = Some(b);
        }
        if let Some(h) = new_head {
            // Picking the checked-out branch goes back to following checkouts.
            let current = self.snapshot.as_ref().and_then(|s| s.head_branch.clone());
            self.cmp.head_pinned = current.as_deref() != Some(h.as_str());
            self.cmp.head = Some(h);
        }
        if swap {
            std::mem::swap(&mut self.cmp.base, &mut self.cmp.head);
            self.cmp.head_pinned = true;
        }
        if changed {
            self.compare_tick();
        }
        ui.add_space(4.0);

        let same = self.cmp.base.is_some() && self.cmp.base == self.cmp.head;
        if same || self.cmp.base.is_none() || self.cmp.head.is_none() {
            ui.add_space(16.0);
            ui.vertical_centered(|ui| {
                let msg = if same {
                    "Base and compare are the same branch. Pick another branch to compare."
                } else {
                    "Pick a base branch to compare against."
                };
                ui.label(RichText::new(msg).color(theme::TEXT_DIM));
            });
            return;
        }

        let c = match &self.cmp.result {
            None => {
                ui.add_space(16.0);
                ui.vertical_centered(|ui| ui.spinner());
                return;
            }
            Some(Err(e)) => {
                ui.add_space(8.0);
                ui.label(RichText::new(e).color(theme::REMOVED));
                return;
            }
            Some(Ok(c)) => c,
        };

        // Summary: commits each way, then files and lines.
        let summary = ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let n = |count: usize, more: bool| format!("{count}{}", if more { "+" } else { "" });
            ui.label(RichText::new(n(c.ahead.len(), c.ahead_truncated)).strong());
            ui.label(RichText::new("ahead,").color(theme::TEXT_DIM));
            ui.label(RichText::new(n(c.behind.len(), c.behind_truncated)).strong());
            ui.label(RichText::new("behind").color(theme::TEXT_DIM));
            if self.cmp.loading {
                ui.spinner();
            }
        });
        let took = self
            .cmp
            .took
            .map(|t| format!("Compared in {} ms", t.as_millis()));
        summary.response.on_hover_text(format!(
            "{} has {} commit(s) that {} doesn't, and is missing {}.{}",
            c.head,
            c.ahead.len(),
            c.base,
            c.behind.len(),
            took.map(|t| format!("\n{t}")).unwrap_or_default()
        ));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(
                RichText::new(format!(
                    "{} file{}",
                    c.files.len(),
                    if c.files.len() == 1 { "" } else { "s" }
                ))
                .color(theme::TEXT_DIM),
            );
            ui.label(RichText::new(format!("+{}", c.additions)).color(theme::ADDED));
            ui.label(RichText::new(format!("−{}", c.deletions)).color(theme::REMOVED));
        });
        if c.renames_exact_only {
            ui.label(RichText::new("Exact renames only").size(theme::SIZE_META).color(theme::TEXT_DIM))
                .on_hover_text("Too many added and deleted files to match edited renames, so only renamed files with unchanged content are shown as renames. git diff does the same.");
        }
        if c.merge_base.is_none() {
            ui.label(
                RichText::new("No shared history, so files are diffed against the base itself.")
                    .size(theme::SIZE_META)
                    .color(theme::TEXT_DIM),
            );
        }
        ui.add_space(4.0);

        // Files | Commits switch.
        let files_n = c.files.len();
        let commits_n = c.ahead.len() + c.behind.len();
        ui.horizontal(|ui| {
            neutral_selection(ui);
            for (list, label) in [
                (CompareList::Files, format!("Files {files_n}")),
                (CompareList::Commits, format!("Commits {commits_n}")),
            ] {
                if ui.selectable_label(self.cmp.list == list, label).clicked() {
                    self.cmp.list = list;
                }
            }
        });
        ui.add(egui::Separator::default().spacing(2.0));

        match self.cmp.list {
            CompareList::Files => self.compare_files(ui),
            CompareList::Commits => self.compare_commits(ui),
        }
    }

    fn compare_files(&mut self, ui: &mut Ui) {
        let Some(Ok(c)) = &self.cmp.result else {
            return;
        };
        if c.files.is_empty() {
            ui.add_space(12.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(format!(
                        "No file changes: {} adds nothing to {}.",
                        c.head, c.base
                    ))
                    .color(theme::TEXT_DIM),
                );
            });
            return;
        }
        let mut clicked = None;
        let mut copy = None;
        let mut open = None;
        ui.spacing_mut().item_spacing.y = 0.0;
        ScrollArea::vertical()
            .id_salt("compare_files")
            .auto_shrink([false, false])
            .show_rows(ui, FILE_ROW, c.files.len(), |ui, range| {
                for f in &c.files[range] {
                    let selected = self.cmp.selected_file.as_deref() == Some(f.path.as_str());
                    let (rect, resp) = ui
                        .allocate_exact_size(vec2(ui.available_width(), FILE_ROW), Sense::click());
                    let painter = ui.painter_at(rect);
                    if selected {
                        painter.rect_filled(rect, 3.0, theme::SURFACE_HI);
                        painter.rect_filled(
                            egui::Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
                            0.0,
                            theme::TEXT,
                        );
                    } else if resp.hovered() {
                        painter.rect_filled(rect, 3.0, theme::SURFACE);
                    }
                    let y = rect.center().y;
                    painter.text(
                        egui::pos2(rect.left() + 10.0, y),
                        Align2::LEFT_CENTER,
                        f.kind.letter(),
                        FontId::monospace(theme::SIZE_CODE),
                        kind_color(f.kind),
                    );
                    // Line counts on the right, then name and folder in what's left.
                    let counts = if f.binary {
                        vec![("binary".to_string(), theme::TEXT_DIM)]
                    } else {
                        vec![
                            (format!("+{}", f.additions), theme::ADDED),
                            (format!("−{}", f.deletions), theme::REMOVED),
                        ]
                    };
                    let mut x = rect.right() - 8.0;
                    for (text, color) in counts.into_iter().rev() {
                        let r = painter.text(
                            egui::pos2(x, y),
                            Align2::RIGHT_CENTER,
                            text,
                            FontId::monospace(theme::SIZE_META),
                            color,
                        );
                        x = r.left() - 6.0;
                    }
                    let (dir, name) = match f.path.rsplit_once('/') {
                        Some((d, n)) => (d, n),
                        None => ("", f.path.as_str()),
                    };
                    let left = rect.left() + 28.0;
                    let room = ((x - left - 4.0) / 7.0).max(4.0) as usize;
                    let name_r = painter.text(
                        egui::pos2(left, y),
                        Align2::LEFT_CENTER,
                        clip(name, room),
                        FontId::proportional(theme::SIZE_BODY),
                        theme::TEXT,
                    );
                    let used = name.chars().count() + 2;
                    if !dir.is_empty() && used < room {
                        painter.text(
                            egui::pos2(name_r.right() + 8.0, y),
                            Align2::LEFT_CENTER,
                            clip(dir, room - used),
                            FontId::proportional(theme::SIZE_META),
                            theme::TEXT_DIM,
                        );
                    }
                    let resp = match &f.old_path {
                        Some(old) => resp.on_hover_text(format!("{old} → {}", f.path)),
                        None => resp.on_hover_text(&f.path),
                    };
                    if resp.clicked() && !selected {
                        clicked = Some(f.path.clone());
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Copy path").clicked() {
                            copy = Some(f.path.clone());
                            ui.close();
                        }
                        if ui.button("Open in editor").clicked() {
                            open = Some(f.path.clone());
                            ui.close();
                        }
                    });
                }
            });
        if let Some(p) = clicked {
            self.cmp.selected_file = Some(p);
            self.request_compare_diff();
        }
        if let Some(p) = copy {
            ui.ctx().copy_text(p);
        }
        if let (Some(p), Some(repo)) = (open, self.current_repo()) {
            let target = repo.join(&p);
            if target.exists() {
                match ide::spawn_detached(ide::plan(None, &target, None)) {
                    Ok(m) => self.notify(m, false),
                    Err(e) => self.notify(e, true),
                }
            } else {
                self.notify(format!("{p} isn't in your working copy"), true);
            }
        }
    }

    fn compare_commits(&mut self, ui: &mut Ui) {
        let Some(Ok(c)) = &self.cmp.result else {
            return;
        };
        let mut rows = Vec::with_capacity(c.ahead.len() + c.behind.len() + 4);
        for (list, more, title) in [
            (
                &c.ahead,
                c.ahead_truncated,
                format!("On {}, not on {}", c.head, c.base),
            ),
            (
                &c.behind,
                c.behind_truncated,
                format!("On {}, not on {}", c.base, c.head),
            ),
        ] {
            rows.push(CommitRow::Heading(format!("{title} ({})", list.len())));
            rows.extend(list.iter().map(CommitRow::Commit));
            if more {
                rows.push(CommitRow::More);
            }
        }
        let mut clicked = None;
        let mut copy = None;
        ui.spacing_mut().item_spacing.y = 0.0;
        ScrollArea::vertical()
            .id_salt("compare_commits")
            .auto_shrink([false, false])
            .show_rows(ui, COMMIT_ROW, rows.len(), |ui, range| {
                for row in &rows[range] {
                    let (rect, resp) = ui.allocate_exact_size(
                        vec2(ui.available_width(), COMMIT_ROW),
                        Sense::click(),
                    );
                    let painter = ui.painter_at(rect);
                    let x = rect.left() + 10.0;
                    let max_chars = ((rect.width() - 20.0) / 7.2).max(8.0) as usize;
                    match row {
                        CommitRow::Heading(t) => {
                            painter.text(
                                egui::pos2(x, rect.bottom() - 10.0),
                                Align2::LEFT_CENTER,
                                clip(t, max_chars),
                                FontId::proportional(theme::SIZE_META),
                                theme::TEXT_DIM,
                            );
                        }
                        CommitRow::More => {
                            painter.text(
                                egui::pos2(x, rect.center().y),
                                Align2::LEFT_CENTER,
                                format!(
                                    "Only the newest {} are listed",
                                    compare::MAX_COMPARE_COMMITS
                                ),
                                FontId::proportional(theme::SIZE_META),
                                theme::TEXT_DIM,
                            );
                        }
                        CommitRow::Commit(ci) => {
                            let selected =
                                self.cmp.selected_commit.as_deref() == Some(ci.id.as_str());
                            if selected {
                                painter.rect_filled(rect, 3.0, theme::SURFACE_HI);
                                painter.rect_filled(
                                    egui::Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
                                    0.0,
                                    theme::TEXT,
                                );
                            } else if resp.hovered() {
                                painter.rect_filled(rect, 3.0, theme::SURFACE);
                            }
                            painter.line_segment(
                                [rect.left_bottom(), rect.right_bottom()],
                                Stroke::new(1.0, theme::BORDER),
                            );
                            painter.text(
                                egui::pos2(x, rect.top() + 14.0),
                                Align2::LEFT_CENTER,
                                clip(&ci.summary, max_chars),
                                FontId::proportional(theme::SIZE_BODY),
                                theme::TEXT,
                            );
                            let meta = format!(
                                "{} · {} · {}",
                                &ci.id[..7.min(ci.id.len())],
                                ci.author,
                                relative_time(ci.time)
                            );
                            painter.text(
                                egui::pos2(x, rect.top() + 31.0),
                                Align2::LEFT_CENTER,
                                clip(&meta, max_chars + 6),
                                FontId::proportional(theme::SIZE_META),
                                theme::TEXT_DIM,
                            );
                            if resp.clicked() {
                                clicked = Some(ci.id.clone());
                            }
                            resp.context_menu(|ui| {
                                if ui.button("Copy SHA").clicked() {
                                    copy = Some(ci.id.clone());
                                    ui.close();
                                }
                            });
                        }
                    }
                }
            });
        if let Some(id) = clicked {
            self.cmp.selected_commit = Some(id);
        }
        if let Some(id) = copy {
            ui.ctx().copy_text(id);
        }
    }

    /// Right side of the Compare tab: the selected file's diff, or the
    /// selected commit's message in the commits list.
    pub(super) fn compare_view(&mut self, ui: &mut Ui) {
        let ready = matches!(&self.cmp.result, Some(Ok(_)))
            && self.cmp.base.is_some()
            && self.cmp.base != self.cmp.head;
        if !ready {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("Pick two branches to compare").color(theme::TEXT_DIM));
            });
            return;
        }
        if self.cmp.list == CompareList::Commits {
            let Some(Ok(c)) = &self.cmp.result else {
                return;
            };
            let commit = self.cmp.selected_commit.as_ref().and_then(|id| {
                c.ahead
                    .iter()
                    .chain(c.behind.iter())
                    .find(|ci| &ci.id == id)
            });
            let Some(ci) = commit else {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new("Select a commit").color(theme::TEXT_DIM));
                });
                return;
            };
            ui.label(RichText::new(&ci.summary).font(theme::semibold(theme::SIZE_TITLE)));
            ui.horizontal(|ui| {
                ui.label(RichText::new(&ci.author).strong())
                    .on_hover_text(&ci.email);
                ui.label(RichText::new(format_time(ci.time)).color(theme::TEXT_DIM));
                ui.label(
                    RichText::new(&ci.id[..10.min(ci.id.len())])
                        .monospace()
                        .color(theme::TEXT_DIM),
                );
                if ui
                    .small_button("Copy")
                    .on_hover_text("Copy full SHA")
                    .clicked()
                {
                    ui.ctx().copy_text(ci.id.clone());
                }
            });
            ui.separator();
            let body = ci
                .message
                .split_once('\n')
                .map(|x| x.1.trim())
                .unwrap_or("");
            ScrollArea::vertical()
                .id_salt("compare_commit_msg")
                .show(ui, |ui| {
                    ui.label(if body.is_empty() {
                        RichText::new("No description").color(theme::TEXT_DIM)
                    } else {
                        RichText::new(body)
                    });
                });
            return;
        }
        draw_diff(
            ui,
            "compare_diff",
            self.cmp.diff.as_ref(),
            self.cmp.diff_loading,
            "Select a file to see its changes",
            None,
        );
    }
}
