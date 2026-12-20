//! Small wording helpers shared by both UIs, so the GUI and TUI say the
//! same thing the same way.

/// "1 file", "3 files". `singular` must take a plain "s" plural.
pub fn plural(n: usize, singular: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {singular}s")
    }
}

/// Splits a repo-relative path into (folder with trailing slash, file name).
pub fn split_path(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[..=i], &path[i + 1..]),
        None => ("", path),
    }
}

/// "3d ago" for a time in seconds since the Unix epoch; "never" for 0.
pub fn ago(t: i64) -> String {
    if t <= 0 {
        return "never".into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(t);
    ago_from(t, now)
}

fn ago_from(t: i64, now: i64) -> String {
    let s = (now - t).max(0);
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", s / 60),
        3600..86_400 => format!("{}h ago", s / 3600),
        86_400..2_592_000 => format!("{}d ago", s / 86_400),
        2_592_000..31_536_000 => format!("{}mo ago", s / 2_592_000),
        _ => format!("{}y ago", s / 31_536_000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plurals() {
        assert_eq!(plural(0, "file"), "0 files");
        assert_eq!(plural(1, "file"), "1 file");
        assert_eq!(plural(2, "commit"), "2 commits");
    }

    #[test]
    fn ages() {
        assert_eq!(ago(0), "never");
        assert_eq!(ago_from(1_000, 1_030), "just now");
        assert_eq!(ago_from(0, 3 * 86_400 + 5), "3d ago");
    }

    #[test]
    fn splits() {
        assert_eq!(split_path("a/b/c.rs"), ("a/b/", "c.rs"));
        assert_eq!(split_path("c.rs"), ("", "c.rs"));
    }
}
