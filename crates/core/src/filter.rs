//! Filters for the Changes list, shared by both UIs.
//!
//! A filter is two independent parts: which kinds of change to show
//! (added, modified, …) and how the file stands in the next commit
//! (included, partly included, left out). An empty kind set shows every
//! kind, so the default filter shows everything.

use crate::git_ops::{ChangeKind, FileChange};
use crate::partial::{Check, Selection};

/// A kind chip. `Modified` also covers type changes (file ↔ symlink).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KindFilter {
    Added,
    Modified,
    Deleted,
    Renamed,
    Conflicted,
}

impl KindFilter {
    pub const ALL: [KindFilter; 5] = [
        KindFilter::Added,
        KindFilter::Modified,
        KindFilter::Deleted,
        KindFilter::Renamed,
        KindFilter::Conflicted,
    ];

    pub fn of(kind: ChangeKind) -> KindFilter {
        match kind {
            ChangeKind::Added => KindFilter::Added,
            ChangeKind::Modified | ChangeKind::TypeChange => KindFilter::Modified,
            ChangeKind::Deleted => KindFilter::Deleted,
            ChangeKind::Renamed => KindFilter::Renamed,
            ChangeKind::Conflicted => KindFilter::Conflicted,
        }
    }

    /// The `ChangeKind` whose letter and colour the chip uses.
    pub fn kind(self) -> ChangeKind {
        match self {
            KindFilter::Added => ChangeKind::Added,
            KindFilter::Modified => ChangeKind::Modified,
            KindFilter::Deleted => ChangeKind::Deleted,
            KindFilter::Renamed => ChangeKind::Renamed,
            KindFilter::Conflicted => ChangeKind::Conflicted,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            KindFilter::Added => "Added",
            KindFilter::Modified => "Modified",
            KindFilter::Deleted => "Deleted",
            KindFilter::Renamed => "Renamed",
            KindFilter::Conflicted => "Conflicted",
        }
    }

    fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// How a file stands in the next commit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PickFilter {
    #[default]
    Any,
    /// Fully or partly in the commit.
    Included,
    /// Only some lines picked.
    Partly,
    /// Left out of the commit.
    Excluded,
}

impl PickFilter {
    pub const ALL: [PickFilter; 4] = [
        PickFilter::Any,
        PickFilter::Included,
        PickFilter::Partly,
        PickFilter::Excluded,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PickFilter::Any => "Any",
            PickFilter::Included => "In commit",
            PickFilter::Partly => "Partly in",
            PickFilter::Excluded => "Left out",
        }
    }

    /// Next value, for a single key or click that cycles.
    pub fn next(self) -> PickFilter {
        let i = PickFilter::ALL.iter().position(|p| *p == self).unwrap_or(0);
        PickFilter::ALL[(i + 1) % PickFilter::ALL.len()]
    }

    fn matches(self, check: Check) -> bool {
        match self {
            PickFilter::Any => true,
            PickFilter::Included => check != Check::None,
            PickFilter::Partly => check == Check::Partial,
            PickFilter::Excluded => check == Check::None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ChangeFilter {
    kinds: u8,
    pub picks: PickFilter,
}

impl ChangeFilter {
    pub fn is_active(&self) -> bool {
        self.kinds != 0 || self.picks != PickFilter::Any
    }

    pub fn clear(&mut self) {
        *self = ChangeFilter::default();
    }

    /// True when the chip is switched on. With no chip on, every kind shows.
    pub fn kind_on(&self, k: KindFilter) -> bool {
        self.kinds & k.bit() != 0
    }

    pub fn toggle_kind(&mut self, k: KindFilter) {
        self.kinds ^= k.bit();
    }

    pub fn matches(&self, change: &FileChange, sel: &Selection) -> bool {
        (self.kinds == 0 || self.kind_on(KindFilter::of(change.kind)))
            && (self.picks == PickFilter::Any || self.picks.matches(sel.file(&change.path)))
    }

    /// Short text for a status line, e.g. "Added, Deleted · Left out".
    pub fn describe(&self) -> String {
        let kinds: Vec<&str> = KindFilter::ALL
            .iter()
            .filter(|k| self.kind_on(**k))
            .map(|k| k.label())
            .collect();
        match (kinds.is_empty(), self.picks) {
            (true, PickFilter::Any) => "All changes".into(),
            (true, p) => p.label().into(),
            (false, PickFilter::Any) => kinds.join(", "),
            (false, p) => format!("{} · {}", kinds.join(", "), p.label()),
        }
    }
}

/// Rows of the Changes list after filtering, cached until the snapshot,
/// the filter or the picks change. Without a filter it is the identity, so
/// the unfiltered list costs nothing extra.
#[derive(Clone, Debug, Default)]
pub struct FilteredChanges {
    key: Option<(u64, ChangeFilter, usize)>,
    rows: Vec<usize>,
    counts: [usize; 5],
}

impl FilteredChanges {
    /// Call when a new snapshot arrives.
    pub fn invalidate(&mut self) {
        self.key = None;
    }

    /// Indices into `changes` that pass `filter`, in list order.
    pub fn rows(
        &mut self,
        changes: &[FileChange],
        sel: &Selection,
        filter: &ChangeFilter,
    ) -> &[usize] {
        // Picks only matter when the filter looks at them.
        let rev = if filter.picks == PickFilter::Any {
            0
        } else {
            sel.revision()
        };
        let key = (rev, *filter, changes.len());
        if self.key != Some(key) {
            let counts_stale = self.key.is_none_or(|(_, _, n)| n != changes.len());
            self.key = Some(key);
            self.rows.clear();
            if filter.is_active() {
                self.rows.extend(
                    changes
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| filter.matches(c, sel))
                        .map(|(i, _)| i),
                );
            } else {
                self.rows.extend(0..changes.len());
            }
            if counts_stale {
                self.counts = [0; 5];
                for c in changes {
                    self.counts[KindFilter::of(c.kind) as usize] += 1;
                }
            }
        }
        &self.rows
    }

    /// The rows from the last [`Self::rows`] call, without refreshing.
    pub fn cached(&self) -> &[usize] {
        &self.rows
    }

    /// Files of each kind in the whole list (for chip labels). Valid after
    /// [`Self::rows`].
    pub fn count(&self, k: KindFilter) -> usize {
        self.counts[k as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fc(path: &str, kind: ChangeKind) -> FileChange {
        FileChange {
            path: path.into(),
            kind,
        }
    }

    fn sample() -> Vec<FileChange> {
        vec![
            fc("a.rs", ChangeKind::Added),
            fc("b.rs", ChangeKind::Modified),
            fc("c.rs", ChangeKind::Deleted),
            fc("d.rs", ChangeKind::TypeChange),
            fc("e.rs", ChangeKind::Renamed),
        ]
    }

    #[test]
    fn default_filter_shows_everything() {
        let ch = sample();
        let sel = Selection::default();
        let mut fc = FilteredChanges::default();
        let f = ChangeFilter::default();
        assert!(!f.is_active());
        assert_eq!(fc.rows(&ch, &sel, &f), &[0, 1, 2, 3, 4]);
        assert_eq!(f.describe(), "All changes");
    }

    #[test]
    fn kind_chips_combine_and_modified_covers_type_change() {
        let ch = sample();
        let sel = Selection::default();
        let mut cache = FilteredChanges::default();
        let mut f = ChangeFilter::default();
        f.toggle_kind(KindFilter::Modified);
        assert_eq!(cache.rows(&ch, &sel, &f), &[1, 3]);
        f.toggle_kind(KindFilter::Deleted);
        assert_eq!(cache.rows(&ch, &sel, &f), &[1, 2, 3]);
        assert_eq!(cache.count(KindFilter::Modified), 2);
        assert_eq!(f.describe(), "Modified, Deleted");
        f.toggle_kind(KindFilter::Modified);
        f.toggle_kind(KindFilter::Deleted);
        assert!(!f.is_active());
    }

    #[test]
    fn pick_filter_follows_selection_changes() {
        let ch = sample();
        let mut sel = Selection::default();
        let mut cache = FilteredChanges::default();
        let f = ChangeFilter {
            picks: PickFilter::Excluded,
            ..Default::default()
        };
        assert!(cache.rows(&ch, &sel, &f).is_empty());
        sel.toggle_file("b.rs");
        assert_eq!(
            cache.rows(&ch, &sel, &f),
            &[1],
            "cache must see the new pick"
        );
        let inc = ChangeFilter {
            picks: PickFilter::Included,
            ..Default::default()
        };
        assert_eq!(cache.rows(&ch, &sel, &inc), &[0, 2, 3, 4]);
        assert_eq!(PickFilter::Any.next(), PickFilter::Included);
        assert_eq!(PickFilter::Excluded.next(), PickFilter::Any);
    }

    #[test]
    fn toggle_files_only_touches_the_subset() {
        let ch = sample();
        let mut sel = Selection::default();
        let subset = [&ch[1], &ch[3]];
        assert_eq!(sel.files_state(subset), Check::All);
        sel.toggle_files(subset);
        assert_eq!(sel.files_state(subset), Check::None);
        assert_eq!(sel.file("a.rs"), Check::All, "outside the filter stays in");
        assert_eq!(sel.included_count(&ch), 3);
        sel.toggle_files(subset);
        assert_eq!(sel.files_state(subset), Check::All);
    }
}
