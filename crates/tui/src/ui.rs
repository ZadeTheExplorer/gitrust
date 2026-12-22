//! Rendering. Every clickable thing registers a hit region (`Cx::hit`) and
//! every scrollable area a scroll region, so the mouse works everywhere the
//! keyboard does.

use gitrust_core::accounts::{AccountStatus, Provider};
use gitrust_core::branch_list::BranchRow;
use gitrust_core::compare::Comparison;
use gitrust_core::conflicts::{ConflictKind, ConflictState};
use gitrust_core::filter::{KindFilter, PickFilter};
use gitrust_core::git_ops::CommitInfo;
use gitrust_core::git_ops::{ChangeKind, FileDiff, LineKind};
use gitrust_core::ide;
use gitrust_core::partial::{Check, Selection};
use gitrust_core::rebase::Action as PlanAction;
use gitrust_core::state::{NoRepoAction, RepoEntry, default_path};
use gitrust_core::sync::SyncAction;
use gitrust_core::text::{ago, plural, split_path};
use gitrust_core::worker::Op;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    Wrap,
};

use crate::app::{
    Action, App, Axis, Bar, CompareView, Divider, Drag, Focus, HistPane, ListId, MIN_LEFT,
    MIN_RIGHT, Modal, RemoteState, Screen, ScrollId, Sel, Side, Tab, display_path,
};
use crate::input::TextInput;
use crate::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Btn {
    Normal,
    Primary,
    Active,
    Disabled,
}

struct Cx {
    hits: Vec<(Rect, Action)>,
    scrolls: Vec<(Rect, ScrollId)>,
    bars: Vec<Bar>,
    divider: Option<Divider>,
    /// The file pane width the user chose (`AppState::tui_split`).
    split: Option<u16>,
    hover: Option<Position>,
    cursor: Option<Position>,
}

impl Cx {
    fn hit(&mut self, r: Rect, a: Action) {
        if r.width > 0 && r.height > 0 {
            self.hits.push((r, a));
        }
    }
    fn scroll(&mut self, r: Rect, id: ScrollId) {
        self.scrolls.push((r, id));
    }
    fn hovered(&self, r: Rect) -> bool {
        self.hover.is_some_and(|p| r.contains(p))
    }

    /// Draws a vertical scrollbar on the right column of `area` (a pane's
    /// border or a list's last column) and makes it draggable.
    #[allow(clippy::too_many_arguments)]
    fn vbar(
        &mut self,
        f: &mut Frame,
        area: Rect,
        id: ScrollId,
        len: usize,
        view: usize,
        pos: usize,
        thumb: Style,
    ) {
        if len <= view || area.width == 0 {
            return;
        }
        let max = len - view;
        let mut sb = ScrollbarState::new(max).position(pos.min(max));
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .thumb_style(thumb)
                .track_style(Style::default().fg(theme::SURFACE)),
            area,
            &mut sb,
        );
        self.bars.push(Bar {
            track: Rect {
                x: area.right() - 1,
                width: 1,
                ..area
            },
            id,
            axis: Axis::Vertical,
            max,
        });
    }

    /// Draws ` label ` at (x, y) if it fits before `max_x`; returns width used.
    #[allow(clippy::too_many_arguments)]
    fn button(
        &mut self,
        f: &mut Frame,
        x: u16,
        y: u16,
        max_x: u16,
        label: &str,
        action: Action,
        kind: Btn,
    ) -> u16 {
        let text = format!(" {label} ");
        let w = text.chars().count() as u16;
        if x + w > max_x {
            return 0;
        }
        let r = Rect::new(x, y, w, 1);
        let hov = self.hovered(r) && kind != Btn::Disabled;
        let style = match (kind, hov) {
            (Btn::Disabled, _) => Style::default().fg(theme::TEXT_DIM).bg(theme::PANEL),
            (Btn::Primary, false) => Style::default()
                .fg(theme::BG)
                .bg(theme::ACCENT)
                .add_modifier(Modifier::BOLD),
            (Btn::Primary, true) => Style::default()
                .fg(theme::BG)
                .bg(theme::ACCENT_HI)
                .add_modifier(Modifier::BOLD),
            (Btn::Active, _) => Style::default()
                .fg(theme::TEXT)
                .bg(theme::BORDER)
                .add_modifier(Modifier::BOLD),
            (Btn::Normal, false) => Style::default().fg(theme::TEXT).bg(theme::SURFACE_HI),
            (Btn::Normal, true) => Style::default().fg(theme::TEXT).bg(theme::BORDER),
        };
        f.render_widget(Paragraph::new(Span::styled(text, style)), r);
        if kind != Btn::Disabled {
            self.hit(r, action);
        }
        w
    }

    /// Lays buttons out left to right (or right-aligned), one cell apart.
    fn buttons(
        &mut self,
        f: &mut Frame,
        area: Rect,
        items: &[(&str, Action, Btn)],
        right: bool,
    ) -> u16 {
        let total: u16 = items
            .iter()
            .map(|(l, _, _)| l.chars().count() as u16 + 3)
            .sum();
        let mut x = if right {
            area.x + area.width.saturating_sub(total)
        } else {
            area.x
        };
        let max_x = area.x + area.width;
        for (label, action, kind) in items {
            let w = self.button(f, x, area.y, max_x, label, action.clone(), *kind);
            if w == 0 {
                break;
            }
            x += w + 1;
        }
        x
    }
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '·' } else { c })
        .collect()
}

fn pane(title: impl Into<Line<'static>>, focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused { theme::FOCUS } else { theme::BORDER }))
        .title(title)
        .style(Style::default().bg(theme::PANEL).fg(theme::TEXT))
}

fn truncate(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n <= w {
        s.to_string()
    } else if w <= 1 {
        "…".chars().take(w).collect()
    } else {
        // Keep the end of paths: the file name matters most.
        let tail: String = s.chars().skip(n - (w - 1)).collect();
        format!("…{tail}")
    }
}

/// "name folder": the file name in full ink, its folder dimmed after it,
/// both clipped to `room` columns. Matches the desktop app's file rows.
fn file_spans(path: &str, kind: ChangeKind, room: usize) -> Vec<Span<'static>> {
    let path = clean(path);
    let (dir, file) = split_path(&path);
    let name = truncate(file, room);
    let left = room.saturating_sub(name.chars().count() + 1);
    let name_style = if kind == ChangeKind::Deleted {
        theme::dim()
    } else {
        Style::default().fg(theme::TEXT)
    };
    let dir = dir.trim_end_matches('/');
    let mut spans = vec![Span::styled(name, name_style)];
    if !dir.is_empty() && left > 1 {
        spans.push(Span::styled(
            format!(" {}", truncate(dir, left)),
            theme::dim(),
        ));
    }
    spans
}

/// Renders a selectable list; returns the (row rect, item index) pairs
/// drawn so callers can add finer hit regions (e.g. checkboxes).
fn list(
    f: &mut Frame,
    cx: &mut Cx,
    area: Rect,
    rows: Vec<Line<'static>>,
    sel: &mut Sel,
    id: ListId,
    active: bool,
) -> Vec<(Rect, usize)> {
    let h = area.height as usize;
    let len = rows.len();
    if h == 0 {
        return Vec::new();
    }
    if sel.follow {
        if sel.selected < sel.offset {
            sel.offset = sel.selected;
        } else if sel.selected >= sel.offset + h {
            sel.offset = sel.selected + 1 - h;
        }
        sel.follow = false;
    }
    sel.offset = sel.offset.min(len.saturating_sub(h));
    cx.scroll(area, ScrollId::List(id));
    let mut out = Vec::new();
    for (row, (i, line)) in rows
        .into_iter()
        .enumerate()
        .skip(sel.offset)
        .take(h)
        .enumerate()
    {
        let r = Rect::new(area.x, area.y + row as u16, area.width, 1);
        let mut style = Style::default();
        if i == sel.selected {
            style = if active {
                Style::default()
                    .bg(theme::SURFACE_HI)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().bg(theme::SURFACE)
            };
        } else if cx.hovered(r) {
            style = Style::default().bg(theme::SURFACE);
        }
        f.render_widget(Paragraph::new(line).style(style), r);
        cx.hit(r, Action::Select(id, i));
        out.push((r, i));
    }
    cx.vbar(
        f,
        area,
        ScrollId::List(id),
        len,
        h,
        sel.offset,
        Style::default().fg(theme::ACCENT_DIM),
    );
    out
}

/// Line picking for the work-tree diff.
#[derive(Clone, Copy)]
struct Pick<'a> {
    sel: &'a Selection,
    /// Highlighted row while the diff has keyboard focus.
    cursor: Option<usize>,
}

#[allow(clippy::too_many_arguments)]
fn diff_view(
    f: &mut Frame,
    cx: &mut Cx,
    area: Rect,
    diff: Option<&Result<FileDiff, String>>,
    scroll: &mut usize,
    hscroll: &mut usize,
    id: ScrollId,
    empty: &str,
    pick: Option<Pick>,
) -> usize {
    let title = match diff {
        Some(Ok(d)) => {
            let path = clean(&d.path);
            let (dir, file) = split_path(&path);
            let mut spans = vec![
                Span::raw(" "),
                Span::styled(dir.to_string(), theme::dim()),
                Span::styled(file.to_string(), theme::title()),
            ];
            if !d.binary {
                let (a, r) = d.stats();
                spans.push(Span::styled(
                    format!("  +{a}"),
                    Style::default().fg(theme::ADDED),
                ));
                spans.push(Span::styled(
                    format!(" −{r}"),
                    Style::default().fg(theme::REMOVED),
                ));
            }
            spans.push(Span::raw(" "));
            Line::from(spans)
        }
        _ => Line::styled(" Diff ", theme::title()),
    };
    let focused = pick.is_some_and(|p| p.cursor.is_some());
    let mut block = pane(title, focused);
    let mut hint_w = 0;
    if pick.is_some() {
        let hint = if focused {
            " space line · a hunk · [ ] jump · esc back "
        } else {
            " → pick lines "
        };
        hint_w = hint.chars().count() as u16;
        block = block.title_bottom(Line::styled(hint, theme::dim()).right_aligned());
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    cx.scroll(inner, id);
    let msg = |f: &mut Frame, m: &str, s: Style| {
        f.render_widget(Paragraph::new(Line::styled(m.to_string(), s)), inner);
    };
    let Some(diff) = diff else {
        msg(f, empty, theme::dim());
        return inner.height as usize;
    };
    let d = match diff {
        Ok(d) => d,
        Err(e) => {
            msg(f, &format!("Could not load diff: {e}"), theme::error());
            return inner.height as usize;
        }
    };
    if d.binary {
        msg(f, "Binary file changed", theme::dim());
        return inner.height as usize;
    }
    let h = inner.height as usize;
    *scroll = (*scroll).min(d.lines.len().saturating_sub(1));
    let mut lines = Vec::with_capacity(h);
    // Checkbox column when lines can be picked.
    let cb_w: u16 = if pick.is_some() { 4 } else { 0 };
    // The code column: one leading space, then the line from `hscroll` on.
    let text_x = inner.x + 13 + cb_w;
    let width = inner.width.saturating_sub(13 + cb_w) as usize;
    let code_w = width.saturating_sub(1);
    let max_h = d.max_line_len.saturating_sub(code_w);
    *hscroll = (*hscroll).min(max_h);
    for (row_i, l) in d.lines.iter().skip(*scroll).take(h).enumerate() {
        let idx = *scroll + row_i;
        let check = pick.and_then(|p| match l.kind {
            LineKind::Hunk => Some(p.sel.hunk_state(d, idx)),
            _ => l.line_ref().map(|r| {
                if p.sel.line_included(&d.path, r) {
                    Check::All
                } else {
                    Check::None
                }
            }),
        });
        let is_cursor = pick.is_some_and(|p| p.cursor == Some(idx));
        if pick.is_some() {
            let r = Rect {
                y: inner.y + row_i as u16,
                height: 1,
                ..inner
            };
            match check {
                Some(_) => {
                    let a = if l.kind == LineKind::Hunk {
                        Action::ToggleHunk(idx)
                    } else {
                        Action::ToggleLine(idx)
                    };
                    cx.hit(Rect { width: cb_w, ..r }, a);
                    cx.hit(
                        Rect {
                            x: r.x + cb_w,
                            width: r.width.saturating_sub(cb_w),
                            ..r
                        },
                        Action::DiffCursor(idx),
                    );
                }
                None => cx.hit(r, Action::DiffCursor(idx)),
            }
        }
        let left_out = check == Some(Check::None) && l.kind != LineKind::Hunk;
        let num = |n: Option<u32>| {
            n.map(|n| format!("{n:>5}"))
                .unwrap_or_else(|| "     ".into())
        };
        // Code keeps its normal ink; the coloured sign and the row tint
        // say added/removed. Left-out lines lose both and go dim.
        let (sign, sign_style, style) = match l.kind {
            LineKind::Added if left_out => ("+", theme::dim(), theme::dim()),
            LineKind::Removed if left_out => ("-", theme::dim(), theme::dim()),
            LineKind::Added => (
                "+",
                Style::default().fg(theme::ADDED).bg(theme::ADDED_BG),
                Style::default().fg(theme::TEXT).bg(theme::ADDED_BG),
            ),
            LineKind::Removed => (
                "-",
                Style::default().fg(theme::REMOVED).bg(theme::REMOVED_BG),
                Style::default().fg(theme::TEXT).bg(theme::REMOVED_BG),
            ),
            LineKind::Hunk => {
                let st = Style::default().fg(theme::RENAMED).bg(theme::HUNK_BG);
                (" ", st, st)
            }
            LineKind::Meta => (" ", theme::dim(), theme::dim()),
            LineKind::Context => (" ", Style::default(), Style::default().fg(theme::TEXT)),
        };
        let gutter = if l.kind == LineKind::Hunk {
            "           ".to_string()
        } else {
            format!("{} {}", num(l.old_no), num(l.new_no))
        };
        let mut text = code_window(&l.text, *hscroll, code_w);
        // Pad so the background colour spans the whole row.
        let n = text.chars().count();
        if n < width {
            text.push_str(&" ".repeat(width - n));
        }
        let mut spans = Vec::with_capacity(4);
        if pick.is_some() {
            // The commit rail: picked lines get an amber bar that joins up
            // across consecutive rows; a left-out line breaks it with a dot.
            // Hunk headers keep a tri-state box for the whole hunk.
            let (cb, st) = match (l.kind, check) {
                (LineKind::Hunk, Some(c)) => (
                    format!("{} ", c.boxed()),
                    if c == Check::None {
                        theme::dim()
                    } else {
                        theme::accent()
                    },
                ),
                (_, Some(Check::None)) => (" ·  ".to_string(), theme::dim()),
                (_, Some(_)) => (" ▌  ".to_string(), theme::accent()),
                (_, None) => ("    ".to_string(), theme::dim()),
            };
            spans.push(Span::styled(cb, st));
        }
        let gutter_style = if is_cursor {
            Style::default()
                .fg(theme::BG)
                .bg(theme::FOCUS)
                .add_modifier(Modifier::BOLD)
        } else {
            theme::dim()
        };
        spans.push(Span::styled(gutter, gutter_style));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(sign, sign_style));
        spans.push(Span::styled(text, style));
        lines.push(Line::from(spans));
    }
    if d.truncated && *scroll + h >= d.lines.len() {
        lines.push(Line::styled("… diff truncated", theme::dim()));
    }
    f.render_widget(Paragraph::new(lines), inner);
    cx.vbar(
        f,
        area,
        id,
        d.lines.len(),
        h,
        *scroll,
        Style::default().fg(theme::TEXT_DIM),
    );
    // Sideways bar on the bottom border, under the code column and clear
    // of the hint text.
    let bar_w = (area.right().saturating_sub(1 + hint_w)).saturating_sub(text_x);
    if max_h > 0 && bar_w >= 4 && area.height >= 3 {
        let track = Rect::new(text_x, area.bottom() - 1, bar_w, 1);
        let mut sb = ScrollbarState::new(max_h).position(*hscroll);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::HorizontalBottom)
                .begin_symbol(None)
                .end_symbol(None)
                .thumb_symbol("■")
                .thumb_style(Style::default().fg(theme::TEXT_DIM))
                .track_style(Style::default().fg(theme::SURFACE)),
            track,
            &mut sb,
        );
        cx.bars.push(Bar {
            track,
            id,
            axis: Axis::Horizontal,
            max: max_h,
        });
    }
    h
}

/// The visible slice of a diff line, `skip` chars in and `w` chars wide,
/// after a one-cell lead. `‹` and `›` mark text cut off at either side.
fn code_window(text: &str, skip: usize, w: usize) -> String {
    let mut out = String::with_capacity(w + 1);
    out.push(if skip > 0 { '‹' } else { ' ' });
    let mut chars = text
        .chars()
        .skip(skip)
        .map(|c| if c.is_control() { '·' } else { c });
    let mut n = 0;
    while let Some(c) = chars.next() {
        if n + 1 == w && chars.clone().next().is_some() {
            out.push('›');
            break;
        }
        out.push(c);
        n += 1;
        if n == w {
            break;
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn input_field(
    f: &mut Frame,
    cx: &mut Cx,
    area: Rect,
    input: &TextInput,
    placeholder: &str,
    focused: bool,
    masked: bool,
    action: Option<Action>,
) {
    let w = area.width as usize;
    let style = Style::default()
        .bg(if focused {
            theme::SURFACE_HI
        } else {
            theme::SURFACE
        })
        .fg(theme::TEXT);
    if input.value.is_empty() && !focused {
        f.render_widget(
            Paragraph::new(Span::styled(placeholder.to_string(), theme::dim())).style(style),
            area,
        );
    } else {
        let (shown, cur) = input.view(w.saturating_sub(1));
        let shown = if masked {
            "•".repeat(shown.chars().count())
        } else {
            shown
        };
        let line = if input.value.is_empty() {
            Line::styled(placeholder.to_string(), theme::dim())
        } else {
            Line::raw(shown)
        };
        f.render_widget(Paragraph::new(line).style(style), area);
        if focused {
            cx.cursor = Some(Position::new(area.x + cur as u16, area.y));
        }
    }
    if let Some(a) = action {
        cx.hit(area, a);
    }
}

// ---------------------------------------------------------------------------

pub fn draw(f: &mut Frame, app: &mut App) {
    let mut cx = Cx {
        hits: Vec::new(),
        scrolls: Vec::new(),
        bars: Vec::new(),
        divider: None,
        split: app.state.tui_split,
        hover: app.hover,
        cursor: None,
    };
    let area = f.area();
    f.render_widget(Block::default().style(theme::base()), area);
    let [main, status] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
    match app.screen {
        Screen::Repos => draw_repos(f, &mut cx, main, app),
        Screen::Repo => draw_repo(f, &mut cx, main, app),
    }
    draw_status(f, &mut cx, status, app);
    if let Some(div) = cx.divider {
        let dragging = matches!(app.drag, Some(Drag::Split(_)));
        if dragging || cx.hovered(div.grip) {
            // Light up the border being grabbed.
            let x = div.grip.x;
            for y in div.grip.y..div.grip.bottom() {
                f.buffer_mut()[(x, y)].set_fg(theme::FOCUS);
            }
        }
    }
    if app.modal.is_some() {
        // A modal captures the mouse: nothing behind it is clickable.
        cx.hits.clear();
        cx.scrolls.clear();
        cx.bars.clear();
        cx.divider = None;
        cx.cursor = None;
        draw_modal(f, &mut cx, area, app);
    }
    if let Some(p) = cx.cursor {
        f.set_cursor_position(p);
    }
    app.hits = cx.hits;
    app.scrolls = cx.scrolls;
    app.bars = cx.bars;
    app.divider = cx.divider;
}

fn draw_status(f: &mut Frame, cx: &mut Cx, area: Rect, app: &App) {
    f.render_widget(
        Block::default().style(Style::default().bg(theme::PANEL)),
        area,
    );
    let hints = match (app.screen, app.focus) {
        (_, Focus::Commit | Focus::Description) => {
            " Enter commit · Tab summary/description · Esc cancel "
        }
        (_, Focus::RepoFilter) => " type to filter · Enter open · Esc clear ",
        (_, Focus::ChangeFilter) => {
            " a m d r c kinds · i in · p partly · o out · 0 clear · Esc done "
        }
        (_, Focus::BranchFilter) => " type to search · ↑ ↓ pick · Enter check out · Esc clear ",
        (Screen::Repos, _) => " Enter open · / filter · , settings · ? help · q quit ",
        (Screen::Repo, _) => match app.tab {
            Tab::Changes => {
                " c commit · / filter · x discard · S stash · z stashes · A amend · u undo · ? help · q quit "
            }
            Tab::History => " ← → commits/files · J K scroll diff · u undo · ? help · q quit ",
            _ => " 1-4 tabs · r refresh · e open in IDE · w web · b repos · ? help · q quit ",
        },
    };
    let hint_w = hints.chars().count() as u16;
    let left_w = area.width.saturating_sub(hint_w + 1);
    let left = if let Some(p) = &app.progress {
        Line::from(vec![
            Span::styled(" ⟳ ", theme::dim()),
            Span::styled(clean(p), theme::dim()),
        ])
    } else if let Some((m, err, _)) = &app.status {
        Line::styled(
            format!(" {}", clean(m)),
            if *err {
                theme::error()
            } else {
                Style::default().fg(theme::ADDED)
            },
        )
    } else {
        Line::raw("")
    };
    f.render_widget(Paragraph::new(left), Rect::new(area.x, area.y, left_w, 1));
    if area.width > hint_w {
        let r = Rect::new(area.x + area.width - hint_w, area.y, hint_w, 1);
        f.render_widget(Paragraph::new(Span::styled(hints, theme::dim())), r);
        cx.hit(r, Action::Help);
    }
}

// ------------------------------------------------------------------- repos

fn draw_repos(f: &mut Frame, cx: &mut Cx, area: Rect, app: &mut App) {
    let [header, filter, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(area);
    f.render_widget(
        Block::default().style(Style::default().bg(theme::PANEL)),
        header,
    );
    let title = Line::from(vec![
        Span::styled(" gitrust ", theme::title()),
        Span::styled("Repositories", theme::bold()),
    ]);
    f.render_widget(Paragraph::new(title), header);
    let has = !app.filtered_repos().is_empty();
    let en = |b: bool| if b { Btn::Normal } else { Btn::Disabled };
    let mut items = vec![
        (
            "Open",
            Action::OpenSelectedRepo,
            if has { Btn::Primary } else { Btn::Disabled },
        ),
        ("Add…", Action::AddRepo, Btn::Normal),
        ("Import folder…", Action::ScanFolder, Btn::Normal),
        ("Clone URL…", Action::CloneUrl, Btn::Normal),
        ("Clone from account…", Action::CloneFromAccount, Btn::Normal),
        ("IDE", Action::OpenIdeRepo, en(has)),
        ("Remove", Action::RemoveRepo, en(has)),
        ("Settings", Action::Settings, Btn::Normal),
        ("?", Action::Help, Btn::Normal),
        ("Quit", Action::Quit, Btn::Normal),
    ];
    if app.repo.is_some() {
        items.insert(0, ("◂ Back to repo", Action::BackToRepo, Btn::Normal));
    }
    let bx = header.x + 24;
    cx.buttons(
        f,
        Rect {
            x: bx,
            width: header.width.saturating_sub(24),
            ..header
        },
        &items,
        true,
    );

    // Filter row
    let label = " Filter ";
    f.render_widget(
        Paragraph::new(Span::styled(label, theme::dim())),
        Rect { width: 8, ..filter },
    );
    let field = Rect {
        x: filter.x + 8,
        width: filter.width.saturating_sub(9).min(60),
        ..filter
    };
    input_field(
        f,
        cx,
        field,
        &app.repo_filter,
        "click or press / to filter",
        app.focus == Focus::RepoFilter,
        false,
        Some(Action::FocusRepoFilter),
    );

    let repos = app.filtered_repos();
    let block = pane(
        Line::from(vec![Span::styled(
            format!(" {} repositories ", repos.len()),
            theme::title(),
        )]),
        true,
    );
    let inner = block.inner(body);
    f.render_widget(block, body);
    if app.state.repos.is_empty() {
        let lines = vec![
            Line::raw(""),
            Line::styled("  No repositories yet.", theme::bold()),
            Line::raw(""),
            Line::styled(
                "  Add one you already have, import a whole folder of repos,",
                theme::dim(),
            ),
            Line::styled(
                "  or clone one from a URL or your GitHub / GitLab account.",
                theme::dim(),
            ),
        ];
        f.render_widget(Paragraph::new(lines), inner);
        let y = inner.y + 6;
        if y < inner.y + inner.height {
            cx.buttons(
                f,
                Rect::new(inner.x + 2, y, inner.width.saturating_sub(2), 1),
                &[
                    ("Add existing…", Action::AddRepo, Btn::Primary),
                    ("Import folder…", Action::ScanFolder, Btn::Normal),
                    ("Clone URL…", Action::CloneUrl, Btn::Normal),
                    ("Clone from account…", Action::CloneFromAccount, Btn::Normal),
                ],
                false,
            );
        }
        return;
    }
    let current = app.repo.clone();
    let name_w = repos
        .iter()
        .map(|r| r.name().chars().count())
        .max()
        .unwrap_or(10)
        .clamp(10, 32);
    let rows: Vec<Line> = repos
        .iter()
        .map(|r| {
            let missing = !r.path.exists();
            let is_cur = current.as_deref() == Some(r.path.as_path());
            let marker = if is_cur { "● " } else { "  " };
            let path = display_path(&r.path);
            let path_w = (inner.width as usize).saturating_sub(name_w + 18);
            Line::from(vec![
                Span::styled(marker, theme::title()),
                Span::styled(
                    format!("{:<name_w$}", truncate(&r.name(), name_w)),
                    if missing {
                        theme::error()
                    } else {
                        theme::bold()
                    },
                ),
                Span::raw("  "),
                Span::styled(
                    format!("{:<path_w$}", truncate(&path, path_w)),
                    theme::dim(),
                ),
                Span::styled(
                    format!(
                        "{:>12}",
                        if missing {
                            "missing".into()
                        } else {
                            ago(r.last_opened)
                        }
                    ),
                    theme::dim(),
                ),
            ])
        })
        .collect();
    let mut sel = app.repos_sel;
    list(f, cx, inner, rows, &mut sel, ListId::Repos, true);
    app.repos_sel = sel;
}

// -------------------------------------------------------------------- repo

fn draw_repo(f: &mut Frame, cx: &mut Cx, area: Rect, app: &mut App) {
    let [header, tabs, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(area);
    f.render_widget(
        Block::default().style(Style::default().bg(theme::PANEL)),
        header,
    );

    let name = app
        .repo
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The names are links: repo → dropdown of repos, branch → Branches tab.
    let link = |cx: &mut Cx, x: u16, text: String, action: Action| {
        let span = Span::styled(text, theme::title());
        let r = Rect::new(x, header.y, span.width() as u16, 1).intersection(header);
        let hov = cx.hovered(r);
        cx.hit(r, action);
        if hov {
            span.bg(theme::SURFACE_HI).underlined()
        } else {
            span
        }
    };
    let width = |spans: &[Span]| spans.iter().map(|s| s.width() as u16).sum::<u16>();
    let mut spans = vec![Span::raw(" ")];
    let x = header.x + width(&spans);
    spans.push(link(cx, x, format!("{} ▾", clean(&name)), Action::RepoMenu));
    let (mut has_remote, mut has_web) = (false, false);
    if let Some(s) = &app.snapshot {
        spans.push(Span::styled(" / ", theme::dim()));
        let x = header.x + width(&spans);
        spans.push(link(
            cx,
            x,
            clean(&s.head_desc),
            Action::SetTab(Tab::Branches),
        ));
        if s.upstream.is_some() {
            spans.push(Span::styled(
                format!(" ↑{} ↓{}", s.ahead, s.behind),
                theme::dim(),
            ));
        }
        if let Some(n) = &s.state_note {
            spans.push(Span::styled(
                format!("  {n}"),
                Style::default().fg(theme::CONFLICT),
            ));
        }
        has_remote = s.has_remote;
        has_web = s.web_url.is_some();
    }
    if app.repo.is_some() && app.auto_fetch.running() == app.repo.as_deref() {
        spans.push(Span::styled("  checking remote…", theme::dim()));
    }
    let left_w = width(&spans);
    f.render_widget(Paragraph::new(Line::from(spans)), header);
    // One sync button (fetch → pull → push as needed) plus ▾ for the
    // single steps.
    let action = app
        .snapshot
        .as_ref()
        .map(SyncAction::for_snapshot)
        .unwrap_or(SyncAction::NoRemote);
    let sync_label = match app.busy {
        Some(op @ (Op::Fetch | Op::Pull | Op::Push | Op::Sync)) => format!("{}…", op.label()),
        _ => action.label(),
    };
    let sync_btn = if !has_remote || app.busy.is_some() {
        Btn::Disabled
    } else if action.shares() {
        Btn::Primary
    } else {
        Btn::Normal
    };
    let menu_btn = if !has_remote || app.busy.is_some() {
        Btn::Disabled
    } else {
        Btn::Normal
    };
    let items = [
        ("Repos", Action::GoRepos, Btn::Normal),
        ("Refresh", Action::Refresh, Btn::Normal),
        (sync_label.as_str(), Action::Sync, sync_btn),
        ("▾", Action::SyncMenu, menu_btn),
        ("Open in IDE", Action::OpenIdeRepo, Btn::Normal),
        (
            "Web",
            Action::OpenWeb,
            if has_web { Btn::Normal } else { Btn::Disabled },
        ),
        ("?", Action::Help, Btn::Normal),
    ];
    let bx = header.x + left_w + 2;
    cx.buttons(
        f,
        Rect {
            x: bx,
            width: header.width.saturating_sub(left_w + 2),
            ..header
        },
        &items,
        true,
    );
    if let Some((r, _)) = cx.hits.iter().find(|(_, a)| *a == Action::SyncMenu) {
        app.sync_menu_x = r.x;
    }

    // Tabs
    let mut x = tabs.x + 1;
    for t in Tab::ALL {
        let count = match (t, &app.snapshot) {
            (Tab::Changes, Some(s)) => format!(" {}", s.changes.len()),
            (Tab::Branches, Some(s)) => format!(" {}", s.branches.len()),
            _ => String::new(),
        };
        let label = format!(" {}{count} ", t.label());
        let w = label.chars().count() as u16;
        if x + w > tabs.x + tabs.width {
            break;
        }
        let r = Rect::new(x, tabs.y, w, 1);
        let style = if app.tab == t {
            Style::default()
                .fg(theme::TEXT)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else if cx.hovered(r) {
            Style::default().fg(theme::TEXT).bg(theme::SURFACE)
        } else {
            theme::dim()
        };
        f.render_widget(Paragraph::new(Span::styled(label, style)), r);
        cx.hit(r, Action::SetTab(t));
        x += w + 1;
    }

    if let Some(e) = &app.snapshot_error {
        f.render_widget(
            Paragraph::new(Line::styled(
                format!(" Could not read repository: {e}"),
                theme::error(),
            )),
            body,
        );
        return;
    }
    let body = match app.snapshot.as_ref().and_then(|s| s.in_progress.clone()) {
        Some(state) => {
            let h = (state.files.len().min(6) as u16 + 3).min(body.height / 2);
            let [bar, rest] =
                Layout::vertical([Constraint::Length(h), Constraint::Min(1)]).areas(body);
            draw_conflicts(f, cx, bar, app, &state);
            rest
        }
        None => body,
    };
    match app.tab {
        Tab::Changes => draw_changes(f, cx, body, app),
        Tab::Branches => draw_branches(f, cx, body, app),
        Tab::Compare => draw_compare(f, cx, body, app),
        Tab::History => draw_history(f, cx, body, app),
    }
}

/// Merge / rebase / cherry-pick stopped: conflicted files (click to open in
/// the IDE), Continue and Abort. Shown above every tab.
fn draw_conflicts(f: &mut Frame, cx: &mut Cx, area: Rect, app: &App, state: &ConflictState) {
    let unresolved = state.unresolved();
    let title = if state.files.is_empty() {
        format!(" {} paused ", state.op.label())
    } else if unresolved == 0 {
        format!(" {}: all conflicts resolved ", state.op.label())
    } else {
        format!(
            " {}: {} ",
            state.op.label(),
            plural(unresolved, "conflicted file")
        )
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::CONFLICT))
        .title(Line::styled(
            title,
            Style::default()
                .fg(theme::CONFLICT)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 {
        return;
    }
    let idle = app.busy.is_none();
    let x = cx.buttons(
        f,
        row(inner, 0),
        &[
            (
                "Continue F6",
                Action::ContinueOp,
                if idle && unresolved == 0 {
                    Btn::Primary
                } else {
                    Btn::Disabled
                },
            ),
            (
                "Abort… F7",
                Action::AbortOp,
                if idle { Btn::Normal } else { Btn::Disabled },
            ),
        ],
        false,
    );
    let hint = if unresolved > 0 {
        "Click a file to open it in your editor, fix and save, then Continue."
    } else {
        "Ready: Continue stages the resolved files and carries on."
    };
    let r = row(inner, 0);
    if x + 2 < r.x + r.width {
        f.render_widget(
            Paragraph::new(Span::styled(hint, theme::dim())),
            Rect::new(x + 1, r.y, r.x + r.width - x - 1, 1),
        );
    }
    let max_rows = inner.height.saturating_sub(1) as usize;
    for (i, file) in state.files.iter().enumerate().take(max_rows) {
        let r = row(inner, i as u16 + 1);
        let (mark, style) = if file.resolved {
            ("✔ ", Style::default().fg(theme::ADDED))
        } else {
            ("! ", Style::default().fg(theme::CONFLICT))
        };
        let more = if i + 1 == max_rows && state.files.len() > max_rows {
            format!(
                "   …and {} more (Changes tab)",
                state.files.len() - max_rows
            )
        } else {
            String::new()
        };
        let bg = if cx.hovered(r) {
            theme::SURFACE
        } else {
            theme::BG
        };
        let kind = if file.kind == ConflictKind::DeletedByOne {
            "  (deleted on one side)"
        } else {
            ""
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(mark, style.add_modifier(Modifier::BOLD)),
                Span::raw(truncate(&file.path, (r.width as usize).saturating_sub(60))),
                Span::styled(kind, theme::dim()),
                Span::styled("  open in editor", theme::dim()),
                Span::styled(more, theme::dim()),
            ]))
            .style(Style::default().bg(bg)),
            r,
        );
        cx.hit(r, Action::OpenConflict(i));
        if !file.resolved {
            let label = "Mark resolved";
            let bw = label.chars().count() as u16 + 2;
            if r.width > bw + 30 {
                cx.button(
                    f,
                    r.x + r.width - bw,
                    r.y,
                    r.x + r.width,
                    label,
                    Action::MarkResolved(i),
                    if idle { Btn::Normal } else { Btn::Disabled },
                );
            }
        }
    }
}

/// Splits a body into the file pane and the diff pane. The border between
/// them can be dragged (or moved with Ctrl+← →, - +); the width sticks.
fn split_lr(cx: &mut Cx, area: Rect) -> [Rect; 2] {
    let auto = (area.width * 36 / 100).clamp(28.min(area.width), 60);
    let left = match cx.split {
        Some(w) if area.width >= MIN_LEFT + MIN_RIGHT => w.clamp(MIN_LEFT, area.width - MIN_RIGHT),
        _ => auto,
    };
    let [l, r] = Layout::horizontal([Constraint::Length(left), Constraint::Min(1)]).areas(area);
    if left > 0 && r.width > 0 {
        cx.divider = Some(Divider {
            grip: Rect::new(l.right() - 1, area.y, 2, area.height),
            area,
            left,
        });
    }
    [l, r]
}

/// Chip row above the Changes list: kind chips (with counts), then how the
/// file stands in the commit. Click a chip, or press / then its letter.
fn draw_change_filter(f: &mut Frame, cx: &mut Cx, area: Rect, app: &App) {
    let filter = app.change_filter;
    let focused = app.focus == Focus::ChangeFilter;
    let mut x = area.x;
    let end = area.x + area.width;
    let mut put =
        |f: &mut Frame, cx: &mut Cx, text: String, style: Style, action: Option<Action>| {
            let w = text.chars().count() as u16;
            if x + w > end {
                return false;
            }
            let r = Rect::new(x, area.y, w, 1);
            // Hover tints only chips that are off; an "on" chip keeps its fill.
            let hovered = action.is_some() && style.bg.is_none() && cx.hovered(r);
            let style = if hovered {
                style.bg(theme::SURFACE)
            } else {
                style
            };
            f.render_widget(Paragraph::new(Span::styled(text, style)), r);
            if let Some(a) = action {
                cx.hit(r, a);
            }
            x += w;
            true
        };
    put(
        f,
        cx,
        if focused { "/ ".into() } else { "  ".into() },
        if focused {
            theme::title()
        } else {
            theme::dim()
        },
        Some(Action::FocusChangeFilter),
    );
    for k in KindFilter::ALL {
        let n = app.kind_count(k);
        let on = filter.kind_on(k);
        if n == 0 && !on {
            continue;
        }
        let color = theme::kind_color(k.kind());
        let style = if on {
            Style::default()
                .fg(theme::BG)
                .bg(color)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(color)
        };
        put(
            f,
            cx,
            format!(" {} {n} ", k.kind().letter()),
            style,
            Some(Action::ToggleKindFilter(k)),
        );
    }
    put(f, cx, " │".into(), theme::dim(), None);
    for (p, label) in [
        (PickFilter::Included, "in"),
        (PickFilter::Partly, "partly"),
        (PickFilter::Excluded, "out"),
    ] {
        let style = if filter.picks == p {
            Style::default()
                .fg(theme::BG)
                .bg(theme::FOCUS)
                .add_modifier(Modifier::BOLD)
        } else {
            theme::dim()
        };
        put(
            f,
            cx,
            format!(" {label} "),
            style,
            Some(Action::PickFilter(p)),
        );
    }
    if filter.is_active() {
        let clear = Some(Action::ClearChangeFilter);
        // Just "×" when the pane is narrow (120-column terminals).
        if !put(f, cx, " × clear".into(), theme::dim(), clear.clone()) {
            put(f, cx, " ×".into(), theme::dim(), clear);
        }
    }
}

fn draw_changes(f: &mut Frame, cx: &mut Cx, area: Rect, app: &mut App) {
    let [left, right] = split_lr(cx, area);
    let [files_area, commit_area] =
        Layout::vertical([Constraint::Min(4), Constraint::Length(6)]).areas(left);

    let changes = app
        .snapshot
        .as_ref()
        .map(|s| s.changes.clone())
        .unwrap_or_default();
    let rows_idx = app.file_rows().to_vec();
    let filtered = app.change_filter.is_active();
    let included = app.sel.included_count(&changes);
    let partial = app.sel.partial_count();
    let block = pane(
        Line::styled(" Changes ", theme::title()),
        app.focus == Focus::None,
    );
    let inner = block.inner(files_area);
    f.render_widget(block, files_area);
    if inner.height == 0 {
        return;
    }
    let has_bar = !changes.is_empty() || filtered;
    let [head, bar, rows_area, actions] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(u16::from(has_bar)),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(inner);
    if has_bar {
        draw_change_filter(f, cx, bar, app);
    }
    let n_stash = app.snapshot.as_ref().map_or(0, |s| s.stashes.len());
    let idle = app.busy.is_none();
    let has = !changes.is_empty();
    let en = |b: bool| if b { Btn::Normal } else { Btn::Disabled };
    let stash_label = format!("Stashes ({n_stash})");
    let mut items = vec![
        ("Stash", Action::Stash, en(has && idle)),
        ("Discard…", Action::DiscardSelected, en(has && idle)),
        ("Discard all…", Action::DiscardAll, en(has && idle)),
    ];
    if n_stash > 0 {
        items.insert(1, (stash_label.as_str(), Action::OpenStashes, Btn::Normal));
    }
    cx.buttons(f, actions, &items, false);
    let all = if filtered {
        app.sel.files_state(rows_idx.iter().map(|&i| &changes[i]))
    } else {
        app.sel.all_state(&changes)
    }
    .boxed();
    let mut partly = if partial > 0 {
        format!(" ({partial} partly)")
    } else {
        String::new()
    };
    if filtered {
        partly.push_str(&format!(" · {} shown", rows_idx.len()));
    }
    let mut summary = format!(
        "{included} of {} will be committed{partly}",
        plural(changes.len(), "file")
    );
    if summary.chars().count() + 4 > head.width as usize {
        // Short form for narrow panes.
        summary = format!("{included}/{} to commit{partly}", changes.len());
    }
    let head_line = Line::from(vec![
        Span::styled(format!("{all} "), theme::accent()),
        Span::styled(summary, theme::dim()),
    ]);
    f.render_widget(Paragraph::new(head_line), head);
    cx.hit(Rect { width: 4, ..head }, Action::ToggleAll);

    if rows_idx.is_empty() {
        let msg = if app.snapshot.is_none() {
            "Loading…"
        } else if !changes.is_empty() {
            "No changes match the filter (/ then 0 clears it)"
        } else {
            "No local changes"
        };
        f.render_widget(Paragraph::new(Line::styled(msg, theme::dim())), rows_area);
    } else {
        let w = rows_area.width as usize;
        let rows: Vec<Line> = rows_idx
            .iter()
            .map(|&i| &changes[i])
            .map(|c| {
                let check = app.sel.file(&c.path);
                let checked = check != Check::None;
                let mut spans = vec![
                    Span::styled(
                        format!("{} ", check.boxed()),
                        if checked {
                            theme::accent()
                        } else {
                            theme::dim()
                        },
                    ),
                    Span::styled(
                        format!("{} ", c.kind.letter()),
                        Style::default()
                            .fg(theme::kind_color(c.kind))
                            .add_modifier(Modifier::BOLD),
                    ),
                ];
                spans.extend(file_spans(&c.path, c.kind, w.saturating_sub(7)));
                Line::from(spans)
            })
            .collect();
        let mut sel = app.files_sel;
        let drawn = list(f, cx, rows_area, rows, &mut sel, ListId::Files, true);
        app.files_sel = sel;
        for (r, i) in drawn {
            cx.hit(Rect { width: 4, ..r }, Action::ToggleFile(i));
        }
    }

    // Commit box
    let branch = app
        .snapshot
        .as_ref()
        .and_then(|s| s.head_branch.clone())
        .unwrap_or_else(|| "HEAD".into());
    let focused = matches!(app.focus, Focus::Commit | Focus::Description);
    let title = if app.amend {
        " Amend last commit ".to_string()
    } else {
        format!(" Commit to {} ", clean(&branch))
    };
    let block = pane(Line::styled(title, theme::title()), focused);
    let inner = block.inner(commit_area);
    f.render_widget(block, commit_area);
    if inner.height >= 4 {
        input_field(
            f,
            cx,
            row(inner, 0),
            &app.commit_msg,
            "Summary (click or press c)",
            app.focus == Focus::Commit,
            false,
            Some(Action::FocusCommit),
        );
        input_field(
            f,
            cx,
            row(inner, 1),
            &app.commit_desc,
            "Description (optional, press d)",
            app.focus == Focus::Description,
            false,
            Some(Action::FocusDescription),
        );
        let can_rewrite = app.can_rewrite_head();
        let opts = row(inner, 2);
        if can_rewrite {
            let check = format!(
                "{} Amend last commit",
                if app.amend { "[x]" } else { "[ ]" }
            );
            let w = check.chars().count() as u16;
            let r = Rect {
                width: w.min(opts.width),
                ..opts
            };
            f.render_widget(
                Paragraph::new(Span::styled(
                    check,
                    if app.amend {
                        theme::accent()
                    } else {
                        theme::dim()
                    },
                )),
                r,
            );
            cx.hit(r, Action::ToggleAmend);
            cx.buttons(
                f,
                Rect {
                    x: opts.x + w + 2,
                    width: opts.width.saturating_sub(w + 2),
                    ..opts
                },
                &[(
                    "Undo last commit",
                    Action::Undo,
                    if app.busy.is_none() {
                        Btn::Normal
                    } else {
                        Btn::Disabled
                    },
                )],
                false,
            );
        } else if app.snapshot.as_ref().is_some_and(|s| s.head_pushed) {
            f.render_widget(
                Paragraph::new(Span::styled(
                    "Last commit is pushed (no amend/undo)",
                    theme::dim(),
                )),
                opts,
            );
        }
        let label = if app.amend {
            if included > 0 {
                format!(
                    "Amend (+{included} file{})",
                    if included == 1 { "" } else { "s" }
                )
            } else {
                "Amend last commit".to_string()
            }
        } else {
            format!(
                "Commit {included} file{}",
                if included == 1 { "" } else { "s" }
            )
        };
        let ready = (included > 0 || app.amend)
            && !app.commit_msg.value.trim().is_empty()
            && app.busy.is_none();
        let kind = if ready { Btn::Primary } else { Btn::Normal };
        cx.buttons(
            f,
            row(inner, 3),
            &[
                (label.as_str(), Action::Commit, kind),
                ("Open file in IDE", Action::OpenIdeSelected, Btn::Normal),
            ],
            false,
        );
    }

    let pick = app.can_pick_lines().then_some(Pick {
        sel: &app.sel,
        cursor: app.diff_focus.then_some(app.diff_cursor),
    });
    let h = diff_view(
        f,
        cx,
        right,
        app.diff.as_ref(),
        &mut app.diff_scroll,
        &mut app.diff_hscroll,
        ScrollId::Diff,
        "Select a file to see its diff",
        pick,
    );
    app.diff_height = h;
}

fn draw_branches(f: &mut Frame, cx: &mut Cx, area: Rect, app: &mut App) {
    let [left, right] = split_lr(cx, area);
    let branches = app
        .snapshot
        .as_ref()
        .map(|s| s.branches.clone())
        .unwrap_or_default();
    let rows = app.branch_rows();
    let shown = rows.iter().filter(|r| r.branch().is_some()).count();
    let title = if app.branch_filter.value.is_empty() {
        format!(" Branches {} ", branches.len())
    } else {
        format!(" Branches {shown} of {} ", branches.len())
    };
    let block = pane(Line::styled(title, theme::title()), true);
    let inner = block.inner(left);
    f.render_widget(block, left);
    let [search, list_area] =
        Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).areas(inner);
    input_field(
        f,
        cx,
        Rect {
            height: 1,
            ..search
        },
        &app.branch_filter,
        "/ search branches",
        app.focus == Focus::BranchFilter,
        false,
        Some(Action::FocusBranchFilter),
    );

    // Name on the left, last commit time right-aligned, one space for the
    // scroll bar.
    let w = list_area.width as usize;
    let when_w = 9;
    let name_w = w.saturating_sub(2 + when_w + 1);
    let lines: Vec<Line> = rows
        .iter()
        .map(|row| match *row {
            BranchRow::Header { section, count } => Line::from(vec![
                Span::styled(section.label().to_uppercase(), theme::title()),
                Span::styled(format!(" {count}"), theme::dim()),
            ]),
            BranchRow::Branch(i) => {
                let b = &branches[i];
                let style = if b.is_head {
                    theme::title()
                } else {
                    Style::default()
                };
                let name = truncate_end(&clean(&b.name), name_w);
                let when = b.commit_time.map(ago).unwrap_or_default();
                Line::from(vec![
                    Span::styled(if b.is_head { "● " } else { "  " }, theme::title()),
                    Span::styled(format!("{name:<name_w$}"), style),
                    Span::styled(format!("{when:>when_w$}"), theme::dim()),
                ])
            }
        })
        .collect();
    if lines.is_empty() && !branches.is_empty() {
        f.render_widget(
            Paragraph::new(Line::styled(
                format!("No branch matches “{}”", clean(&app.branch_filter.value)),
                theme::dim(),
            )),
            Rect {
                height: 1,
                ..list_area
            },
        );
    }
    let mut sel = app.branches_sel;
    list(f, cx, list_area, lines, &mut sel, ListId::Branches, true);
    app.branches_sel = sel;

    let selected = app.selected_branch();
    let block = pane(Line::styled(" Branch ", theme::title()), false);
    let inner = block.inner(right);
    f.render_widget(block, right);
    let Some(b) = selected.as_ref() else {
        f.render_widget(
            Paragraph::new(Line::styled(
                if branches.is_empty() {
                    "No branches yet (make a first commit)"
                } else {
                    "Pick a branch on the left"
                },
                theme::dim(),
            )),
            inner,
        );
        return;
    };
    let mut lines = vec![
        Line::styled(clean(&b.name), theme::title()),
        Line::styled(
            if b.is_remote {
                "Remote-tracking branch"
            } else {
                "Local branch"
            },
            theme::dim(),
        ),
    ];
    if let Some(u) = &b.upstream {
        lines.push(Line::styled(format!("Tracks {u}"), theme::dim()));
    }
    let mut when = Vec::new();
    if let Some(t) = b.commit_time {
        when.push(format!("Last commit {}", ago(t)));
    }
    if b.is_head {
        when.push("checked out now".into());
    } else if let Some(t) = b.last_checkout {
        when.push(format!("checked out {}", ago(t)));
    }
    if !when.is_empty() {
        lines.push(Line::styled(when.join(" · "), theme::dim()));
    }
    f.render_widget(Paragraph::new(lines), inner);
    let y = inner.y + 5;
    let idle = app.busy.is_none();
    let can_combine = !b.is_head
        && idle
        && app
            .snapshot
            .as_ref()
            .is_some_and(|s| s.head_branch.is_some() && s.state_note.is_none());
    let en = |ok: bool| if ok { Btn::Normal } else { Btn::Disabled };
    if y < inner.y + inner.height {
        let checkout = if b.is_head || !idle {
            Btn::Disabled
        } else {
            Btn::Primary
        };
        cx.buttons(
            f,
            Rect::new(inner.x, y, inner.width, 1),
            &[
                (
                    if b.is_remote {
                        "Check out as local"
                    } else {
                        "Check out"
                    },
                    Action::CheckoutSelected,
                    checkout,
                ),
                (
                    "Compare with current",
                    Action::CompareSelected,
                    en(!b.is_head),
                ),
                ("New branch…", Action::NewBranch, Btn::Normal),
            ],
            false,
        );
    }
    let y = y + 2;
    if y < inner.y + inner.height {
        cx.buttons(
            f,
            Rect::new(inner.x, y, inner.width, 1),
            &[
                ("Merge into current", Action::MergeSelected, en(can_combine)),
                (
                    "Rebase current onto this…",
                    Action::RebaseSelected,
                    en(can_combine),
                ),
            ],
            false,
        );
    }
    let y = y + 2;
    if y < inner.y + inner.height {
        cx.buttons(
            f,
            Rect::new(inner.x, y, inner.width, 1),
            &[
                ("Rename…", Action::RenameSelected, en(!b.is_remote && idle)),
                (
                    "Delete…",
                    Action::DeleteSelected,
                    en(!b.is_remote && !b.is_head && idle),
                ),
            ],
            false,
        );
    }
    let y = y + 2;
    if y < inner.y + inner.height {
        f.render_widget(
            Paragraph::new(Line::styled(
                "Double-click to check out · m merge · R rebase · F2 rename · D delete",
                theme::dim(),
            )),
            Rect::new(inner.x, y, inner.width, 1),
        );
    }
}

fn commit_rows(commits: &[CommitInfo], width: usize) -> Vec<Line<'static>> {
    commits
        .iter()
        .map(|c| {
            let author_w = 16;
            let when_w = 9;
            let sum_w = width.saturating_sub(8 + author_w + when_w + 3);
            let summary: String = clean(&c.summary).chars().take(sum_w).collect();
            Line::from(vec![
                Span::styled(format!("{} ", &c.id[..7.min(c.id.len())]), theme::dim()),
                Span::raw(format!("{summary:<sum_w$} ")),
                Span::styled(
                    format!("{:<author_w$} ", truncate(&clean(&c.author), author_w)),
                    theme::dim(),
                ),
                Span::styled(format!("{:>when_w$}", ago(c.time)), theme::dim()),
            ])
        })
        .collect()
}

fn stat_bar(add: usize, del: usize, width: usize) -> Vec<Span<'static>> {
    let total = add + del;
    if total == 0 || width == 0 {
        return vec![Span::raw(" ".repeat(width))];
    }
    let scale = |n: usize| {
        if total <= width {
            n
        } else {
            (n * width).div_ceil(total)
        }
    };
    let a = scale(add).min(width);
    let d = scale(del).min(width - a);
    vec![
        Span::styled("■".repeat(a), Style::default().fg(theme::ADDED)),
        Span::styled("■".repeat(d), Style::default().fg(theme::REMOVED)),
        Span::styled(
            "·".repeat(width - a - d),
            Style::default().fg(theme::SURFACE_HI),
        ),
    ]
}

fn draw_compare(f: &mut Frame, cx: &mut Cx, area: Rect, app: &mut App) {
    let [bar, sub, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(area);
    let base = app.cmp_base.clone().unwrap_or_else(|| "choose…".into());
    let head = app.cmp_head.clone().unwrap_or_else(|| "choose…".into());
    let mut x = bar.x + 1;
    let max = bar.x + bar.width;
    f.render_widget(
        Paragraph::new(Span::styled(" base", theme::dim())),
        Rect::new(x, bar.y, 5, 1),
    );
    x += 6;
    x += cx.button(
        f,
        x,
        bar.y,
        max,
        &format!("{} ▾", clean(&base)),
        Action::PickSide(Side::Base),
        Btn::Normal,
    ) + 1;
    x += cx.button(f, x, bar.y, max, "⇄", Action::SwapSides, Btn::Normal) + 1;
    if x + 8 < max {
        f.render_widget(
            Paragraph::new(Span::styled("compare", theme::dim())),
            Rect::new(x, bar.y, 7, 1),
        );
    }
    x += 8;
    x += cx.button(
        f,
        x,
        bar.y,
        max,
        &format!("{} ▾", clean(&head)),
        Action::PickSide(Side::Head),
        Btn::Normal,
    ) + 2;

    let summary: Vec<Span> = match &app.comparison {
        _ if app.cmp_loading => vec![Span::styled("comparing…", theme::dim())],
        Some(Ok(c)) => vec![
            Span::styled(
                format!(
                    "↑{}{} ahead ",
                    c.ahead.len(),
                    if c.ahead_truncated { "+" } else { "" }
                ),
                Style::default().fg(theme::ADDED),
            ),
            Span::styled(
                format!(
                    "↓{}{} behind",
                    c.behind.len(),
                    if c.behind_truncated { "+" } else { "" }
                ),
                Style::default().fg(theme::REMOVED),
            ),
            Span::styled(format!("  ·  {} files  ", c.files.len()), theme::dim()),
            Span::styled(
                format!("+{}", c.additions),
                Style::default().fg(theme::ADDED),
            ),
            Span::raw(" "),
            Span::styled(
                format!("−{}", c.deletions),
                Style::default().fg(theme::REMOVED),
            ),
            Span::styled(
                if c.renames_exact_only {
                    "  ·  exact renames only"
                } else {
                    ""
                },
                theme::dim(),
            ),
        ],
        _ => vec![],
    };
    if x < max {
        f.render_widget(
            Paragraph::new(Line::from(summary)),
            Rect::new(x, bar.y, max - x, 1),
        );
    }

    let (nf, na, nb) = match &app.comparison {
        Some(Ok(c)) => (c.files.len(), c.ahead.len(), c.behind.len()),
        _ => (0, 0, 0),
    };
    let fl = format!("Files ({nf})");
    let cl = format!("Commits (↑{na} ↓{nb})");
    let view_btn = |v| {
        if app.cmp_view == v {
            Btn::Active
        } else {
            Btn::Normal
        }
    };
    cx.buttons(
        f,
        Rect {
            x: sub.x + 1,
            width: sub.width.saturating_sub(1),
            ..sub
        },
        &[
            (
                fl.as_str(),
                Action::SetCompareView(CompareView::Files),
                view_btn(CompareView::Files),
            ),
            (
                cl.as_str(),
                Action::SetCompareView(CompareView::Commits),
                view_btn(CompareView::Commits),
            ),
            ("Open file in IDE", Action::OpenIdeSelected, Btn::Normal),
        ],
        false,
    );

    let cmp: Option<Comparison> = match &app.comparison {
        Some(Ok(c)) => Some(c.clone()),
        Some(Err(e)) => {
            f.render_widget(
                Paragraph::new(Line::styled(format!(" {}", clean(e)), theme::error())),
                body,
            );
            return;
        }
        None => None,
    };
    let Some(cmp) = cmp else {
        let msg = if app.cmp_base.is_none() || app.cmp_head.is_none() {
            " Pick a base and a compare branch above."
        } else {
            " Loading comparison…"
        };
        f.render_widget(Paragraph::new(Line::styled(msg, theme::dim())), body);
        return;
    };

    match app.cmp_view {
        CompareView::Files => {
            let [left, right] = split_lr(cx, body);
            let block = pane(Line::styled(" Changed files ", theme::title()), true);
            let inner = block.inner(left);
            f.render_widget(block, left);
            if cmp.files.is_empty() {
                f.render_widget(
                    Paragraph::new(Line::styled("No file differences", theme::dim())),
                    inner,
                );
            } else {
                let w = inner.width as usize;
                let max_change = cmp
                    .files
                    .iter()
                    .map(|s| s.additions + s.deletions)
                    .max()
                    .unwrap_or(1)
                    .max(1);
                let rows: Vec<Line> = cmp
                    .files
                    .iter()
                    .map(|s| {
                        let counts = if s.binary {
                            "   bin".to_string()
                        } else {
                            format!("+{} −{}", s.additions, s.deletions)
                        };
                        let bar_w = 6usize;
                        let path_w = w.saturating_sub(3 + counts.chars().count() + bar_w + 3);
                        let path = match &s.old_path {
                            Some(o) => format!("{} → {}", o, s.path),
                            None => s.path.clone(),
                        };
                        let mut spans = vec![
                            Span::styled(
                                format!("{} ", s.kind.letter()),
                                Style::default()
                                    .fg(theme::kind_color(s.kind))
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::raw(format!("{:<path_w$} ", truncate(&clean(&path), path_w))),
                            Span::styled(counts, theme::dim()),
                            Span::raw(" "),
                        ];
                        // Bars are relative to the biggest file so hot spots stand out.
                        let scaled = ((s.additions + s.deletions) * bar_w).div_ceil(max_change);
                        let total = (s.additions + s.deletions).max(1);
                        let a = (s.additions * scaled).div_ceil(total).min(scaled);
                        spans.extend(stat_bar(a, scaled - a, bar_w));
                        Line::from(spans)
                    })
                    .collect();
                let mut sel = app.cmp_files_sel;
                list(f, cx, inner, rows, &mut sel, ListId::CompareFiles, true);
                app.cmp_files_sel = sel;
            }
            let h = diff_view(
                f,
                cx,
                right,
                app.cmp_diff.as_ref(),
                &mut app.cmp_diff_scroll,
                &mut app.cmp_diff_hscroll,
                ScrollId::CompareDiff,
                "Select a file",
                None,
            );
            app.diff_height = h;
        }
        CompareView::Commits => {
            let [top, bottom] =
                Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .areas(body);
            let head_n = clean(&cmp.head);
            let base_n = clean(&cmp.base);
            for (area, title, commits, id) in [
                (
                    top,
                    format!(
                        " ↑ {} commits on {head_n} not on {base_n} ",
                        cmp.ahead.len()
                    ),
                    &cmp.ahead,
                    ListId::Ahead,
                ),
                (
                    bottom,
                    format!(
                        " ↓ {} commits on {base_n} not on {head_n} ",
                        cmp.behind.len()
                    ),
                    &cmp.behind,
                    ListId::Behind,
                ),
            ] {
                let block = pane(Line::styled(title, theme::title()), false);
                let inner = block.inner(area);
                f.render_widget(block, area);
                if commits.is_empty() {
                    f.render_widget(Paragraph::new(Line::styled("None", theme::dim())), inner);
                    continue;
                }
                let rows = commit_rows(commits, inner.width as usize);
                let mut sel = if id == ListId::Ahead {
                    app.ahead_sel
                } else {
                    app.behind_sel
                };
                list(f, cx, inner, rows, &mut sel, id, true);
                if id == ListId::Ahead {
                    app.ahead_sel = sel;
                } else {
                    app.behind_sel = sel;
                }
            }
        }
    }
}

fn draw_history(f: &mut Frame, cx: &mut Cx, area: Rect, app: &mut App) {
    let [left, right] = split_lr(cx, area);
    let commits_active = app.hist_pane == HistPane::Commits;
    let unpushed = app.snapshot.as_ref().map(|s| &s.unpushed);
    let n_unpushed = unpushed.map_or(0, |u| u.ids.len());
    let mut title = vec![Span::styled(" History ", theme::title())];
    if n_unpushed > 0 {
        let plus = if unpushed.is_some_and(|u| u.capped) {
            "+"
        } else {
            ""
        };
        // With an upstream the marks mean "not on that branch".
        let remote = app
            .snapshot
            .as_ref()
            .and_then(|s| s.upstream.as_deref())
            .or_else(|| unpushed.and_then(|u| u.remote.as_deref()))
            .unwrap_or("remote");
        // Long form when it fits beside the "Squash/reorder" button.
        let long = format!("↑ {n_unpushed}{plus} not on {} ", clean(remote));
        // Space between " History " and the button (24 wide, 2 from the edge).
        let room = (left.width as usize).saturating_sub(9 + 24 + 2 + 1);
        let short = format!("↑{n_unpushed}{plus} unpushed ");
        let text = if long.chars().count() <= room {
            long
        } else if short.chars().count() <= room {
            short
        } else {
            format!("↑{n_unpushed}{plus} ")
        };
        title.push(Span::styled(text, theme::accent()));
    }
    let block = pane(Line::from(title), commits_active);
    let inner = block.inner(left);
    f.render_widget(block, left);
    // "Edit commits" button on the pane's top border.
    let can_edit = app.busy.is_none()
        && app.snapshot.as_ref().is_some_and(|s| {
            s.head_branch.is_some() && s.state_note.is_none() && s.head_oid.is_some()
        });
    let label = "Squash/reorder/edit… i";
    let bw = label.chars().count() as u16 + 2;
    if left.width > bw + 14 {
        cx.button(
            f,
            left.x + left.width - bw - 2,
            left.y,
            left.x + left.width - 1,
            label,
            Action::OpenRewrite,
            if can_edit { Btn::Normal } else { Btn::Disabled },
        );
    }
    let commits = match &app.history {
        None => {
            f.render_widget(
                Paragraph::new(Line::styled("Loading…", theme::dim())),
                inner,
            );
            return;
        }
        Some(Err(e)) => {
            f.render_widget(
                Paragraph::new(Line::styled(clean(e), theme::error())),
                inner,
            );
            return;
        }
        Some(Ok(h)) if h.is_empty() => {
            f.render_widget(
                Paragraph::new(Line::styled("No commits yet", theme::dim())),
                inner,
            );
            return;
        }
        Some(Ok(h)) => h,
    };
    let w = inner.width as usize;
    let rows: Vec<Line> = commits
        .iter()
        .map(|c| {
            let when = ago(c.time);
            // "↑" + violet id = not pushed yet (violet is for unshared work).
            let local = unpushed.is_some_and(|u| u.contains(&c.id));
            let sum_w = w.saturating_sub(11 + when.chars().count() + 1);
            Line::from(vec![
                if local {
                    Span::styled("↑ ", theme::accent())
                } else {
                    Span::raw("  ")
                },
                Span::styled(
                    format!("{} ", &c.id[..7.min(c.id.len())]),
                    if local { theme::accent() } else { theme::dim() },
                ),
                Span::raw(format!(
                    "{:<sum_w$} ",
                    truncate_end(&clean(&c.summary), sum_w)
                )),
                Span::styled(when, theme::dim()),
            ])
        })
        .collect();
    let mut sel = app.history_sel;
    list(
        f,
        cx,
        inner,
        rows,
        &mut sel,
        ListId::History,
        commits_active,
    );
    app.history_sel = sel;

    let Some(c) = app.selected_commit().cloned() else {
        return;
    };
    let nfiles = match &app.hist_files {
        Some(Ok(f)) => f.len(),
        _ => 1,
    };
    let body: Vec<&str> = c
        .message
        .lines()
        .skip(1)
        .map(str::trim_end)
        .skip_while(|l| l.trim().is_empty())
        .collect();
    let body_rows = body.len().min(4) as u16;
    // Details (summary, author, body, buttons) + file list, then the diff.
    let top_h = (5 + body_rows + nfiles.min(12) as u16 + 2)
        .min(right.height.saturating_mul(55) / 100)
        .max(8.min(right.height));
    let [top, bottom] =
        Layout::vertical([Constraint::Length(top_h), Constraint::Min(1)]).areas(right);
    let files_active = app.hist_pane == HistPane::Files;
    let block = pane(
        Line::styled(
            format!(" Commit {} ", &c.id[..8.min(c.id.len())]),
            theme::title(),
        ),
        files_active,
    );
    let inner = block.inner(top);
    f.render_widget(block, top);
    if inner.height == 0 {
        return;
    }
    let mut lines = vec![
        Line::styled(clean(&c.summary), theme::bold()),
        Line::from(vec![
            Span::styled(clean(&c.author), Style::default().fg(theme::TEXT)),
            Span::styled(format!(" <{}>", clean(&c.email)), theme::dim()),
            Span::styled(format!(" · {}", ago(c.time)), theme::dim()),
            Span::styled(
                if c.parents > 1 { " · merge" } else { "" },
                Style::default().fg(theme::RENAMED),
            ),
        ]),
    ];
    for l in body.iter().take(body_rows as usize) {
        lines.push(Line::styled(clean(l), theme::dim()));
    }
    if body.len() > body_rows as usize {
        lines.push(Line::styled("…", theme::dim()));
    }
    let head_rows = lines.len() as u16;
    f.render_widget(
        Paragraph::new(lines),
        Rect {
            height: head_rows.min(inner.height),
            ..inner
        },
    );
    let is_head = app.snapshot.as_ref().and_then(|s| s.head_oid.as_deref()) == Some(c.id.as_str());
    let btn_y = inner.y + head_rows;
    if btn_y < inner.y + inner.height {
        let mut items = vec![("Open file in IDE", Action::OpenIdeSelected, Btn::Normal)];
        if is_head && app.can_rewrite_head() {
            items.insert(
                0,
                (
                    "Undo this commit",
                    Action::Undo,
                    if app.busy.is_none() {
                        Btn::Normal
                    } else {
                        Btn::Disabled
                    },
                ),
            );
        }
        cx.buttons(f, Rect::new(inner.x, btn_y, inner.width, 1), &items, false);
    }
    let files_area = Rect {
        y: btn_y + 1,
        height: (inner.y + inner.height).saturating_sub(btn_y + 1),
        ..inner
    };
    if files_area.height > 0 {
        match &app.hist_files {
            None => f.render_widget(
                Paragraph::new(Line::styled("Loading files…", theme::dim())),
                files_area,
            ),
            Some(Err(e)) => f.render_widget(
                Paragraph::new(Line::styled(clean(e), theme::error())),
                files_area,
            ),
            Some(Ok(files)) if files.is_empty() => f.render_widget(
                Paragraph::new(Line::styled("No file changes", theme::dim())),
                files_area,
            ),
            Some(Ok(files)) => {
                let w = files_area.width as usize;
                let rows: Vec<Line> = files
                    .iter()
                    .map(|fc| {
                        let mut spans = vec![Span::styled(
                            format!("{} ", fc.kind.letter()),
                            Style::default()
                                .fg(theme::kind_color(fc.kind))
                                .add_modifier(Modifier::BOLD),
                        )];
                        spans.extend(file_spans(&fc.path, fc.kind, w.saturating_sub(3)));
                        Line::from(spans)
                    })
                    .collect();
                let mut sel = app.hist_files_sel;
                list(
                    f,
                    cx,
                    files_area,
                    rows,
                    &mut sel,
                    ListId::HistoryFiles,
                    files_active,
                );
                app.hist_files_sel = sel;
            }
        }
    }
    let h = diff_view(
        f,
        cx,
        bottom,
        app.hist_diff.as_ref(),
        &mut app.hist_diff_scroll,
        &mut app.hist_diff_hscroll,
        ScrollId::HistoryDiff,
        "Select a file to see what this commit changed",
        None,
    );
    app.diff_height = h;
}

/// Like `truncate` but keeps the start (for commit summaries).
fn truncate_end(s: &str, w: usize) -> String {
    if s.chars().count() <= w {
        s.to_string()
    } else if w == 0 {
        String::new()
    } else {
        let mut t: String = s.chars().take(w - 1).collect();
        t.push('…');
        t
    }
}

// ------------------------------------------------------------------ modals

/// Greedy word wrap; explicit newlines start a new line.
fn wrap_text(s: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out = Vec::new();
    for para in s.split('\n') {
        let mut line = String::new();
        for word in para.split_whitespace() {
            let len = line.chars().count();
            if len > 0 && len + 1 + word.chars().count() > width {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        out.push(line);
    }
    out
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

fn modal_box(f: &mut Frame, area: Rect, title: &str) -> Rect {
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::FOCUS))
        .title(Line::styled(format!(" {title} "), theme::title()))
        .style(Style::default().bg(theme::SURFACE).fg(theme::TEXT));
    let inner = block.inner(area);
    f.render_widget(block, area);
    Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(2),
        ..inner
    }
}

fn row(r: Rect, i: u16) -> Rect {
    Rect::new(r.x, r.y + i, r.width, 1).intersection(r)
}

fn draw_modal(f: &mut Frame, cx: &mut Cx, area: Rect, app: &mut App) {
    let Some(modal) = app.modal.clone() else {
        return;
    };
    match modal {
        Modal::Input {
            kind,
            title,
            hint,
            input,
        } => {
            let w = if hint.len() > 70 { 90 } else { 72 };
            let w = w.min(area.width.saturating_sub(2));
            let lines = wrap_text(&hint, w.saturating_sub(4) as usize);
            let n = lines.len() as u16;
            let b = centered(area, w, n + 7);
            let inner = modal_box(f, b, &title);
            f.render_widget(
                Paragraph::new(
                    lines
                        .into_iter()
                        .map(|l| Line::styled(l, theme::dim()))
                        .collect::<Vec<_>>(),
                ),
                Rect { height: n, ..inner },
            );
            input_field(
                f,
                cx,
                row(inner, n + 1),
                &input,
                "",
                true,
                kind.masked(),
                None,
            );
            cx.buttons(
                f,
                row(inner, n + 3),
                &[
                    ("OK", Action::ModalOk, Btn::Primary),
                    ("Cancel", Action::ModalCancel, Btn::Normal),
                ],
                false,
            );
        }
        Modal::NoRepo {
            cwd,
            last,
            remember,
        } => {
            let b = centered(area, 76, 10);
            let inner = modal_box(f, b, "Not a git repository");
            f.render_widget(
                Paragraph::new(vec![
                    Line::from(vec![
                        Span::styled(display_path(&cwd), theme::bold()),
                        Span::raw(" is not inside a git repository."),
                    ]),
                    Line::styled("Where do you want to go?", theme::dim()),
                ]),
                Rect { height: 2, ..inner },
            );
            let last_label = last
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| format!("Open last repo: {}", n.to_string_lossy()))
                .unwrap_or_else(|| "No last repo".into());
            cx.buttons(
                f,
                row(inner, 3),
                &[
                    (
                        last_label.as_str(),
                        Action::NoRepoLast,
                        if last.is_some() {
                            Btn::Primary
                        } else {
                            Btn::Disabled
                        },
                    ),
                    (
                        "Repo browser",
                        Action::NoRepoBrowser,
                        if last.is_some() {
                            Btn::Normal
                        } else {
                            Btn::Primary
                        },
                    ),
                    ("git init here", Action::NoRepoInit, Btn::Normal),
                ],
                false,
            );
            let check = format!(
                "{} Remember my choice (change later in Settings)",
                if remember { "[x]" } else { "[ ]" }
            );
            let r = row(inner, 5);
            f.render_widget(
                Paragraph::new(Span::styled(
                    check,
                    if remember {
                        theme::accent()
                    } else {
                        theme::dim()
                    },
                )),
                r,
            );
            cx.hit(r, Action::ToggleRemember);
            f.render_widget(
                Paragraph::new(Line::styled(
                    "keys: l last · b browser · i init · space remember",
                    theme::dim(),
                )),
                row(inner, 7),
            );
        }
        Modal::Remote {
            filter,
            state,
            ssh,
            accounts,
            current,
        } => {
            let b = centered(
                area,
                area.width.saturating_sub(8).min(110),
                area.height.saturating_sub(4).min(34),
            );
            let title = match accounts.get(current) {
                Some(a) => format!("Clone from {}", a.label()),
                None => "Clone from account".into(),
            };
            let inner = modal_box(f, b, &title);
            let multi = accounts.len() > 1;
            let [acct_row, top, opts, body, foot] = Layout::vertical([
                Constraint::Length(if multi { 2 } else { 0 }),
                Constraint::Length(1),
                Constraint::Length(2),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .areas(inner);
            if multi {
                let labels: Vec<String> = accounts.iter().map(|a| clean(&a.label())).collect();
                let btns: Vec<(&str, Action, Btn)> = labels
                    .iter()
                    .enumerate()
                    .map(|(i, l)| {
                        (
                            l.as_str(),
                            Action::PickAccount(i),
                            if i == current {
                                Btn::Active
                            } else {
                                Btn::Normal
                            },
                        )
                    })
                    .collect();
                cx.buttons(f, row(acct_row, 0), &btns, false);
            }
            input_field(f, cx, top, &filter, "type to filter", true, false, None);
            let x = cx.buttons(
                f,
                row(opts, 0),
                &[
                    (
                        "HTTPS",
                        Action::GhToggleProtocol,
                        if ssh { Btn::Normal } else { Btn::Active },
                    ),
                    (
                        "SSH",
                        Action::GhToggleProtocol,
                        if ssh { Btn::Active } else { Btn::Normal },
                    ),
                ],
                false,
            );
            let root = display_path(&app.state.clone_root());
            let o = row(opts, 0);
            if x < o.x + o.width {
                f.render_widget(
                    Paragraph::new(Line::styled(format!(" → {root}/<name>"), theme::dim())),
                    Rect {
                        x,
                        width: o.x + o.width - x,
                        ..o
                    },
                );
            }
            match state {
                RemoteState::Loading => f.render_widget(
                    Paragraph::new(Line::styled("Loading your repositories…", theme::dim())),
                    body,
                ),
                RemoteState::NoAccount | RemoteState::Error(_) => {
                    let mut lines = Vec::new();
                    if let RemoteState::Error(e) = &state {
                        for l in wrap_text(&clean(e), body.width as usize) {
                            lines.push(Line::styled(l, theme::error()));
                        }
                        lines.push(Line::raw(""));
                    }
                    lines.extend([
                        Line::styled("Sign in to list the repositories you can clone.", theme::bold()),
                        Line::raw("  GitHub: uses your `gh auth login` or GITHUB_TOKEN if present, else asks for a token."),
                        Line::raw("  GitLab (gitlab.com or your company's server): asks for the address, then a token,"),
                        Line::raw("  unless `glab` is already signed in there."),
                        Line::raw(""),
                        Line::styled("Tokens are kept in your OS keychain, never in gitrust's files. Cloning tries", theme::dim()),
                        Line::styled("ssh-agent and your git credential helper first, then the account's token.", theme::dim()),
                    ]);
                    let n = lines.len() as u16;
                    f.render_widget(Paragraph::new(lines), body);
                    let mut btns = vec![
                        (
                            "Sign in to GitHub…",
                            Action::SignIn(Provider::GitHub),
                            Btn::Primary,
                        ),
                        (
                            "Sign in to GitLab…",
                            Action::SignIn(Provider::GitLab),
                            Btn::Normal,
                        ),
                        ("Clone URL…", Action::CloneUrl, Btn::Normal),
                    ];
                    if matches!(state, RemoteState::Error(_)) {
                        btns.insert(0, ("New token…", Action::ModalOk, Btn::Primary));
                        btns[1].2 = Btn::Normal;
                    }
                    cx.buttons(f, row(body, n + 1), &btns, false);
                }
                RemoteState::Loaded(_) => {
                    let repos = app.filtered_remote();
                    let w = body.width as usize;
                    let rows: Vec<Line> = repos
                        .iter()
                        .map(|r| {
                            let name_w = 40.min(w / 2);
                            let mut tags = String::new();
                            if r.private {
                                tags.push_str(" private");
                            }
                            if r.fork {
                                tags.push_str(" fork");
                            }
                            let desc_w = w.saturating_sub(name_w + tags.len() + 2);
                            Line::from(vec![
                                Span::styled(
                                    format!("{:<name_w$}", truncate(&clean(&r.full_name), name_w)),
                                    theme::bold(),
                                ),
                                Span::styled(tags, theme::accent()),
                                Span::raw("  "),
                                Span::styled(
                                    clean(r.description.as_deref().unwrap_or(""))
                                        .chars()
                                        .take(desc_w)
                                        .collect::<String>(),
                                    theme::dim(),
                                ),
                            ])
                        })
                        .collect();
                    if rows.is_empty() {
                        f.render_widget(
                            Paragraph::new(Line::styled("No matching repositories", theme::dim())),
                            body,
                        );
                    }
                    let mut sel = app.modal_sel;
                    list(f, cx, body, rows, &mut sel, ListId::Modal, true);
                    app.modal_sel = sel;
                }
            }
            let x = cx.buttons(
                f,
                foot,
                &[
                    ("Clone", Action::ModalOk, Btn::Primary),
                    ("Cancel", Action::ModalCancel, Btn::Normal),
                ],
                false,
            );
            let keys = if multi {
                "  Enter clones · Tab HTTPS/SSH · Shift+Tab next account"
            } else {
                "  Enter clones · Tab switches HTTPS/SSH"
            };
            if x < foot.x + foot.width {
                f.render_widget(
                    Paragraph::new(Span::styled(keys, theme::dim())),
                    Rect {
                        x,
                        width: foot.x + foot.width - x,
                        ..foot
                    },
                );
            }
        }
        Modal::BranchPicker { side, filter } => {
            let b = centered(area, 64, area.height.saturating_sub(6).min(26));
            let inner = modal_box(
                f,
                b,
                if side == Side::Base {
                    "Base branch"
                } else {
                    "Compare branch"
                },
            );
            let [top, body, foot] = Layout::vertical([
                Constraint::Length(2),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .areas(inner);
            input_field(
                f,
                cx,
                row(top, 0),
                &filter,
                "type to filter (any ref or sha works)",
                true,
                false,
                None,
            );
            let rows: Vec<Line> = app
                .filtered_branches()
                .into_iter()
                .map(|b| Line::raw(clean(&b)))
                .collect();
            let mut sel = app.modal_sel;
            list(f, cx, body, rows, &mut sel, ListId::Modal, true);
            app.modal_sel = sel;
            cx.buttons(
                f,
                foot,
                &[
                    ("Use", Action::ModalOk, Btn::Primary),
                    ("Cancel", Action::ModalCancel, Btn::Normal),
                ],
                false,
            );
        }
        Modal::Settings { accounts } => {
            let n_acct = accounts.as_ref().map_or(1, |a| a.len().max(1)) as u16;
            let b = centered(area, 90, 19 + n_acct);
            let inner = modal_box(f, b, "Settings");
            let label = |f: &mut Frame, r: Rect, s: &str| {
                f.render_widget(
                    Paragraph::new(Span::styled(format!("{s:<22}"), theme::dim())),
                    Rect {
                        width: 22.min(r.width),
                        ..r
                    },
                );
            };
            let after = |r: Rect| Rect {
                x: r.x + 22,
                width: r.width.saturating_sub(22),
                ..r
            };

            let r = row(inner, 0);
            label(f, r, "Folder isn't a repo");
            let cur = app.state.no_repo_action;
            let st = |a| if cur == a { Btn::Active } else { Btn::Normal };
            cx.buttons(
                f,
                after(r),
                &[
                    (
                        "Ask",
                        Action::ChooseNoRepo(NoRepoAction::Ask),
                        st(NoRepoAction::Ask),
                    ),
                    (
                        "Repo browser",
                        Action::ChooseNoRepo(NoRepoAction::Browser),
                        st(NoRepoAction::Browser),
                    ),
                    (
                        "Last repo",
                        Action::ChooseNoRepo(NoRepoAction::LastRepo),
                        st(NoRepoAction::LastRepo),
                    ),
                ],
                false,
            );

            let r = row(inner, 2);
            label(f, r, "Editor / IDE");
            let editor = match &app.state.editor {
                Some(e) => e.clone(),
                None => match ide::KNOWN_GUI_EDITORS
                    .iter()
                    .find(|e| ide::which(e).is_some())
                {
                    Some(e) => format!("auto: {e}"),
                    None => "auto: system default app".into(),
                },
            };
            let x = cx.buttons(
                f,
                after(r),
                &[
                    ("Change…", Action::EditEditor, Btn::Normal),
                    ("Auto-detect", Action::AutoEditor, Btn::Normal),
                ],
                false,
            );
            f.render_widget(
                Paragraph::new(Span::raw(format!(" {}", clean(&editor)))),
                Rect {
                    x,
                    width: (r.x + r.width).saturating_sub(x),
                    ..r
                },
            );

            let r = row(inner, 4);
            label(f, r, "Clone folder");
            let x = cx.buttons(
                f,
                after(r),
                &[("Change…", Action::EditCloneRoot, Btn::Normal)],
                false,
            );
            f.render_widget(
                Paragraph::new(Span::raw(format!(
                    " {}",
                    display_path(&app.state.clone_root())
                ))),
                Rect {
                    x,
                    width: (r.x + r.width).saturating_sub(x),
                    ..r
                },
            );

            let r = row(inner, 6);
            label(f, r, "Accounts");
            // One account per provider: signing in again switches it.
            let has = |p| {
                accounts
                    .iter()
                    .flatten()
                    .any(|s: &AccountStatus| s.account.provider == p)
            };
            cx.buttons(
                f,
                after(r),
                &[
                    (
                        if has(Provider::GitHub) {
                            "Switch GitHub account…"
                        } else {
                            "Sign in to GitHub…"
                        },
                        Action::SignIn(Provider::GitHub),
                        Btn::Normal,
                    ),
                    (
                        if has(Provider::GitLab) {
                            "Switch GitLab account…"
                        } else {
                            "Sign in to GitLab…"
                        },
                        Action::SignIn(Provider::GitLab),
                        Btn::Normal,
                    ),
                ],
                false,
            );
            match &accounts {
                None => f.render_widget(
                    Paragraph::new(Span::styled("checking…", theme::dim())),
                    after(row(inner, 7)),
                ),
                Some(list) if list.is_empty() => f.render_widget(
                    Paragraph::new(Span::styled("not signed in", theme::dim())),
                    after(row(inner, 7)),
                ),
                Some(list) => {
                    for (i, st) in list.iter().enumerate() {
                        let r = after(row(inner, 7 + i as u16));
                        let x = cx.buttons(
                            f,
                            r,
                            &[("Sign out", Action::SignOut(i), Btn::Normal)],
                            false,
                        );
                        let status = match st.source {
                            Some(src) => format!("token from {}", src.label(st.account.provider)),
                            None => "token missing: sign in again".into(),
                        };
                        f.render_widget(
                            Paragraph::new(Line::from(vec![
                                Span::raw(format!(" {}", clean(&st.account.label()))),
                                Span::styled(
                                    format!("  {status}"),
                                    if st.source.is_some() {
                                        theme::dim()
                                    } else {
                                        theme::error()
                                    },
                                ),
                            ])),
                            Rect {
                                x,
                                width: (r.x + r.width).saturating_sub(x),
                                ..r
                            },
                        );
                    }
                }
            }

            let notes = vec![
                Line::styled(
                    "Security: gitrust stores no passwords or tokens in its own files. Tokens come from",
                    theme::dim(),
                ),
                Line::styled(
                    "env vars, the gh/glab CLI, or the OS keychain. Git tries ssh-agent and your credential",
                    theme::dim(),
                ),
                Line::styled(
                    "helper first; an account's token is only used for HTTPS to that account's server.",
                    theme::dim(),
                ),
                Line::raw(""),
                Line::styled(
                    format!(
                        "Settings file: {}",
                        default_path()
                            .map(|p| display_path(&p))
                            .unwrap_or_else(|| "(none)".into())
                    ),
                    theme::dim(),
                ),
            ];
            f.render_widget(
                Paragraph::new(notes),
                Rect {
                    y: inner.y + 8 + n_acct,
                    height: inner.height.saturating_sub(9 + n_acct),
                    ..inner
                },
            );
            cx.buttons(
                f,
                row(inner, inner.height.saturating_sub(1)),
                &[("Close", Action::ModalCancel, Btn::Primary)],
                false,
            );
        }
        Modal::Confirm {
            title, lines, ok, ..
        } => {
            let h = lines.len() as u16 + 5;
            let b = centered(area, 76, h);
            let inner = modal_box(f, b, &title);
            let text: Vec<Line> = lines
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    if i == 0 {
                        Line::styled(clean(l), theme::bold())
                    } else {
                        Line::styled(clean(l), theme::dim())
                    }
                })
                .collect();
            f.render_widget(Paragraph::new(text), inner);
            cx.buttons(
                f,
                row(inner, inner.height.saturating_sub(1)),
                &[
                    (ok.as_str(), Action::ModalOk, Btn::Primary),
                    ("Cancel", Action::ModalCancel, Btn::Normal),
                ],
                false,
            );
        }
        Modal::Stashes => {
            let stashes = app.stashes();
            let b = centered(area, 84, (stashes.len() as u16 + 7).clamp(9, 24));
            let inner = modal_box(f, b, "Stashed changes");
            f.render_widget(
                Paragraph::new(Line::styled(
                    "Restore puts the changes back in your working tree and removes the stash.",
                    theme::dim(),
                )),
                row(inner, 0),
            );
            let list_area = Rect {
                y: inner.y + 2,
                height: inner.height.saturating_sub(4),
                ..inner
            };
            if stashes.is_empty() {
                f.render_widget(
                    Paragraph::new(Line::styled("No stashes", theme::dim())),
                    list_area,
                );
            } else {
                let w = list_area.width as usize;
                let rows: Vec<Line> = stashes
                    .iter()
                    .map(|s| {
                        let tag = format!("stash@{{{}}} ", s.index);
                        let mw = w.saturating_sub(tag.chars().count());
                        Line::from(vec![
                            Span::styled(tag, theme::accent()),
                            Span::raw(truncate_end(&clean(&s.message), mw)),
                        ])
                    })
                    .collect();
                let mut sel = app.modal_sel;
                list(f, cx, list_area, rows, &mut sel, ListId::Modal, true);
                app.modal_sel = sel;
            }
            let picked = stashes.get(app.modal_sel.selected).map(|s| s.index);
            let en = |b: bool| if b { Btn::Normal } else { Btn::Disabled };
            cx.buttons(
                f,
                row(inner, inner.height.saturating_sub(1)),
                &[
                    (
                        "Restore",
                        Action::StashRestore(picked.unwrap_or(0)),
                        if picked.is_some() && app.busy.is_none() {
                            Btn::Primary
                        } else {
                            Btn::Disabled
                        },
                    ),
                    (
                        "Discard…",
                        Action::StashDrop(picked.unwrap_or(0)),
                        en(picked.is_some() && app.busy.is_none()),
                    ),
                    ("Close", Action::ModalCancel, Btn::Normal),
                ],
                false,
            );
            let hint = "Enter restore · d discard · Esc close";
            let hw = hint.chars().count() as u16;
            let r = row(inner, inner.height.saturating_sub(1));
            if r.width > hw + 40 {
                f.render_widget(
                    Paragraph::new(Span::styled(hint, theme::dim())),
                    Rect::new(r.x + r.width - hw, r.y, hw, 1),
                );
            }
        }
        Modal::SyncMenu { x } => {
            // Click anywhere outside closes it.
            cx.hit(area, Action::ModalCancel);
            let items = app.sync_menu_items();
            let w = items
                .iter()
                .map(|(l, _, _)| l.chars().count() as u16)
                .max()
                .unwrap_or(10)
                + 6;
            let h = items.len() as u16 + 2;
            let x = x.saturating_add(3).saturating_sub(w).max(area.x);
            let b = Rect::new(x, area.y + 1, w, h).intersection(area);
            f.render_widget(Clear, b);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(theme::FOCUS))
                .style(Style::default().bg(theme::SURFACE).fg(theme::TEXT));
            let inner = block.inner(b);
            f.render_widget(block, b);
            for (i, (label, _, enabled)) in items.iter().enumerate() {
                let r = row(inner, i as u16);
                let style = if !enabled {
                    theme::dim()
                } else if i == app.modal_sel.selected || cx.hovered(r) {
                    Style::default()
                        .fg(theme::TEXT)
                        .bg(theme::PANEL)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme::TEXT)
                };
                f.render_widget(
                    Paragraph::new(Span::styled(format!(" {label}"), style)).style(style),
                    r,
                );
                if *enabled {
                    cx.hit(r, Action::Activate(ListId::Modal, i));
                }
            }
        }
        Modal::RepoMenu { repos } => {
            // Click anywhere outside closes it.
            cx.hit(area, Action::ModalCancel);
            let widest = |f: &dyn Fn(&RepoEntry) -> usize| repos.iter().map(f).max().unwrap_or(0);
            let name_w = widest(&|r| r.name().chars().count()).clamp(8, 32);
            let path_w = widest(&|r| display_path(&r.path).chars().count());
            // Borders, marker, gap and a scrollbar column around the text.
            let w = ((name_w + path_w + 7) as u16).min(area.width.saturating_sub(2));
            // Leave the status line visible.
            let h = (repos.len() as u16 + 2).min(area.height.saturating_sub(2));
            let b = Rect::new(area.x, area.y + 1, w, h).intersection(area);
            f.render_widget(Clear, b);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(theme::FOCUS))
                .style(Style::default().bg(theme::PANEL).fg(theme::TEXT));
            let inner = block.inner(b);
            f.render_widget(block, b);
            let path_w = (inner.width as usize).saturating_sub(name_w + 5);
            let rows = repos
                .iter()
                .map(|r| {
                    let current = app.repo.as_deref() == Some(r.path.as_path());
                    Line::from(vec![
                        Span::styled(if current { "● " } else { "  " }, theme::title()),
                        Span::raw(format!(
                            "{:<name_w$}  ",
                            truncate(&clean(&r.name()), name_w)
                        )),
                        Span::styled(
                            truncate(&clean(&display_path(&r.path)), path_w),
                            theme::dim(),
                        ),
                    ])
                })
                .collect();
            let drawn = list(f, cx, inner, rows, &mut app.modal_sel, ListId::Modal, true);
            // One click opens, like any dropdown.
            for (r, i) in drawn {
                cx.hit(r, Action::Activate(ListId::Modal, i));
            }
        }
        Modal::Rewrite => draw_rewrite(f, cx, area, app),
        Modal::Help => {
            let b = centered(area, 80, 40);
            let inner = modal_box(f, b, "gitrust TUI: mouse and keys");
            let k = |key: &str, what: &str| {
                Line::from(vec![
                    Span::styled(format!("{key:<18}"), theme::title()),
                    Span::raw(what.to_string()),
                ])
            };
            let lines = vec![
                Line::styled(
                    "Everything is clickable. Wheel scrolls lists and diffs. Double-click opens.",
                    theme::bold(),
                ),
                Line::raw("Drag scrollbars and the border between panes to resize."),
                Line::raw(""),
                k("1 2 3 4 / Tab", "Changes, Branches, Compare, History"),
                k("↑ ↓ j k", "move selection"),
                k("PgUp PgDn J K", "scroll the diff"),
                k(
                    "Shift+← →  < >",
                    "scroll the diff sideways (also Shift+wheel)",
                ),
                k(
                    "Ctrl+← →  - +",
                    "narrow / widen the file pane (or drag its border)",
                ),
                k("space / a", "include file in commit / toggle all"),
                k("→ l", "Changes: pick lines in the diff (← h Esc to leave)"),
                k(
                    "space a [ ]",
                    "in the diff: include line / hunk, jump between hunks",
                ),
                k("c  d", "write commit summary / description (Enter commits)"),
                k(
                    "A  u",
                    "amend last commit / undo last commit (unpushed only)",
                ),
                k(
                    "/",
                    "Changes: filter (a m d r c kinds · i in · p partly · o out · 0 clear)",
                ),
                k("x  X", "discard selected file / all changes (asks first)"),
                k(
                    "S  z",
                    "stash all changes / list stashes (restore, discard)",
                ),
                k("← → h l", "History: move between commits and their files"),
                k("↑ (violet)", "History: commit not pushed to the remote yet"),
                k(
                    "i",
                    "History: squash, reorder, reword or drop unpushed commits",
                ),
                k(
                    "F6  F7",
                    "continue / abort a merge or rebase stopped on conflicts",
                ),
                k(
                    "y  Y",
                    "sync (fetch, pull if behind, push if ahead) / sync menu",
                ),
                k("f  p  P", "fetch, pull, push on their own"),
                k("r  F5", "refresh"),
                k("e  /  E", "open selected file / repo in your IDE"),
                k("w", "view the repository on GitHub / GitLab in the browser"),
                k("Enter", "open repo · check out branch · open file"),
                k("n  F2  D", "Branches: new, rename, delete branch"),
                k("/", "Branches: search (Esc clears)"),
                k(
                    "m  R",
                    "Branches: merge into current / rebase current onto it",
                ),
                k("c", "compare selected branch with current (Branches)"),
                k(
                    "s  v  B  H",
                    "Compare: swap, files/commits, pick base, pick compare",
                ),
                k("o", "switch repository (or click its name, top left)"),
                k("b  Esc", "repository browser"),
                k(
                    "a s c g d /",
                    "Repos: add, import folder, clone URL, from account, remove, filter",
                ),
                k(",", "settings"),
                k("q  Ctrl+C", "quit"),
                Line::styled(
                    match &app.log_dir {
                        Some(d) => format!("Performance log: {}", d.display()),
                        None => "Performance log: off".to_string(),
                    },
                    theme::dim(),
                ),
            ];
            // Default-size terminals (30 rows) can't show it all: scroll.
            let view = Rect {
                height: inner.height.saturating_sub(2),
                ..inner
            };
            let len = lines.len();
            let h = view.height as usize;
            app.help_scroll = app.help_scroll.min(len.saturating_sub(h));
            let top = app.help_scroll;
            let text = Rect {
                width: view.width.saturating_sub(u16::from(len > h)),
                ..view
            };
            f.render_widget(Paragraph::new(lines).scroll((top as u16, 0)), text);
            cx.scroll(view, ScrollId::Help);
            cx.vbar(
                f,
                view,
                ScrollId::Help,
                len,
                h,
                top,
                Style::default().fg(theme::TEXT_DIM),
            );
            let foot = if len > h {
                "↑ ↓ PgUp PgDn scroll · any other key closes"
            } else {
                "Press any key or click Close."
            };
            let fr = row(inner, inner.height.saturating_sub(1));
            f.render_widget(
                Paragraph::new(Line::styled(foot, theme::dim()).right_aligned()),
                fr,
            );
            cx.buttons(
                f,
                row(inner, inner.height.saturating_sub(1)),
                &[("Close", Action::ModalCancel, Btn::Primary)],
                false,
            );
        }
    }
}

/// The "squash, reorder or edit commits" modal. Oldest commit first, the
/// order git applies them in; each row has its own action buttons.
fn draw_rewrite(f: &mut Frame, cx: &mut Cx, area: Rect, app: &mut App) {
    let n = app.rewrite.plan.as_ref().map_or(0, |p| p.items.len()) as u16;
    let b = centered(area, 100, (n + 9).clamp(12, 34));
    let inner = modal_box(f, b, "Squash, reorder or edit commits");
    let footer = row(inner, inner.height.saturating_sub(1));
    if app.rewrite.loading {
        f.render_widget(
            Paragraph::new(Line::styled("Loading…", theme::dim())),
            inner,
        );
        return;
    }
    if let Some(e) = &app.rewrite.error {
        f.render_widget(
            Paragraph::new(Line::styled(clean(e), theme::error())),
            inner,
        );
        cx.buttons(
            f,
            footer,
            &[("Close", Action::ModalCancel, Btn::Primary)],
            false,
        );
        return;
    }
    let Some(plan) = app.rewrite.plan.clone() else {
        return;
    };
    let changed = app.rewrite.changed();
    f.render_widget(
        Paragraph::new(vec![
            Line::styled(
                format!(
                    "{} on {}, oldest first. Squash folds into the kept commit above. Loaded in {} ms.",
                    plural(plan.items.len(), "unpushed commit"),
                    clean(&plan.branch),
                    plan.load_ms
                ),
                theme::dim(),
            ),
            Line::styled(
                plan.limit_note.clone().unwrap_or_default(),
                Style::default().fg(theme::MODIFIED),
            ),
        ])
        .wrap(Wrap { trim: true }),
        Rect { height: 2, ..inner },
    );
    let list_area = Rect {
        y: inner.y + 2,
        height: inner.height.saturating_sub(5),
        ..inner
    };
    if plan.items.is_empty() {
        f.render_widget(
            Paragraph::new(Line::styled(
                "Nothing to edit: no unpushed commits",
                theme::dim(),
            )),
            list_area,
        );
    }
    // Rows are drawn by hand (not `list`) because each has buttons.
    let rows = list_area.height as usize;
    let mut sel = app.modal_sel;
    sel.clamp(plan.items.len());
    if sel.follow {
        if sel.selected < sel.offset {
            sel.offset = sel.selected;
        } else if rows > 0 && sel.selected >= sel.offset + rows {
            sel.offset = sel.selected + 1 - rows;
        }
        sel.follow = false;
    }
    sel.offset = sel.offset.min(plan.items.len().saturating_sub(rows.max(1)));
    app.modal_sel = sel;
    cx.scroll(list_area, ScrollId::List(ListId::Modal));
    let reword = app.rewrite.reword.clone();
    for (vis, (i, item)) in plan
        .items
        .iter()
        .enumerate()
        .skip(sel.offset)
        .take(rows)
        .enumerate()
    {
        let r = row(list_area, vis as u16);
        let selected = i == sel.selected;
        if selected {
            f.render_widget(
                Block::default().style(Style::default().bg(theme::SURFACE_HI)),
                r,
            );
        }
        cx.hit(r, Action::Select(ListId::Modal, i));
        let mut x = r.x;
        let max_x = r.x + r.width;
        for a in [PlanAction::Pick, PlanAction::Squash, PlanAction::Drop] {
            let kind = if item.action == a {
                Btn::Active
            } else {
                Btn::Normal
            };
            x += cx.button(f, x, r.y, max_x, a.label(), Action::RewriteSet(i, a), kind) + 1;
        }
        x += cx.button(
            f,
            x,
            r.y,
            max_x,
            "↑",
            Action::RewriteMove(i, true),
            if i > 0 { Btn::Normal } else { Btn::Disabled },
        ) + 1;
        x += cx.button(
            f,
            x,
            r.y,
            max_x,
            "↓",
            Action::RewriteMove(i, false),
            if i + 1 < plan.items.len() {
                Btn::Normal
            } else {
                Btn::Disabled
            },
        ) + 2;
        if x >= max_x {
            continue;
        }
        let rest = Rect::new(x, r.y, max_x - x, 1);
        if let Some((ri, input)) = &reword
            && *ri == i
        {
            input_field(f, cx, rest, input, "Commit summary", true, false, None);
            continue;
        }
        let mut style = Style::default().fg(theme::TEXT);
        if item.action != PlanAction::Pick {
            style = theme::dim();
        }
        if item.action == PlanAction::Drop {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        if item.action == PlanAction::Pick && item.message != item.original {
            style = theme::accent();
        }
        let w = rest.width as usize;
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(format!("{} ", item.short_id()), theme::dim()),
                Span::styled(
                    truncate_end(&clean(item.summary()), w.saturating_sub(8)),
                    style,
                ),
            ])),
            rest,
        );
    }
    let invalid = plan.validate().err();
    let note = match &invalid {
        Some(e) => Line::styled(clean(e), theme::error()),
        None => Line::styled(
            "Rewrites these commits. Uncommitted changes are stashed and put back.",
            theme::dim(),
        ),
    };
    f.render_widget(
        Paragraph::new(note),
        row(inner, inner.height.saturating_sub(2)),
    );
    let can_apply = changed && invalid.is_none() && app.busy.is_none();
    let x = cx.buttons(
        f,
        footer,
        &[
            (
                if app.busy.is_some() {
                    "Rewriting…"
                } else {
                    "Apply"
                },
                Action::RewriteApply,
                if can_apply {
                    Btn::Primary
                } else {
                    Btn::Disabled
                },
            ),
            (
                "Reset",
                Action::RewriteReset,
                if changed { Btn::Normal } else { Btn::Disabled },
            ),
            ("Cancel", Action::ModalCancel, Btn::Normal),
        ],
        false,
    );
    let hint = if reword.is_some() {
        "Enter save · Esc cancel"
    } else {
        "p s d pick/squash/drop · J K or Shift+↑↓ move · r or double-click reword · Enter apply"
    };
    let hw = hint.chars().count() as u16;
    if footer.x + footer.width > x + hw + 1 {
        f.render_widget(
            Paragraph::new(Span::styled(hint, theme::dim())),
            Rect::new(footer.x + footer.width - hw, footer.y, hw, 1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::code_window;

    #[test]
    fn code_window_marks_cut_ends() {
        assert_eq!(code_window("hello", 0, 10), " hello");
        assert_eq!(code_window("hello world", 0, 5), " hell›");
        assert_eq!(code_window("hello world", 6, 5), "‹world");
        assert_eq!(code_window("hello world", 3, 4), "‹lo ›");
        assert_eq!(code_window("a\tb", 0, 5), " a·b");
        assert_eq!(code_window("abc", 9, 5), "‹");
    }
}
