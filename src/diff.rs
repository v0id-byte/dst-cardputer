//! Line diffs for the edit approval preview and the `+N -M path` card.
//!
//! A small LCS diff written against `std`: the common prefix and suffix are
//! trimmed first (an edit usually touches a few lines of a long file), and the
//! remaining middle is diffed with a bounded dynamic-programming table. When
//! the middle is too large for the device's memory budget the diff degrades to
//! "remove the old middle, add the new middle", which is still correct, just
//! less minimal.

/// Upper bound for the DP table (cells). 1.5 M cells of `u32` = 6 MB.
const MAX_CELLS: usize = 1_500_000;

/// One line of an edit script: `' '` context, `'-'` removed, `'+'` added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Op {
    pub tag: char,
    pub text: String,
}

/// What a write would do to one file, ready for the approval panel.
#[derive(Clone, Debug)]
pub struct Preview {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    /// The file does not exist yet.
    pub new_file: bool,
    /// Rendered unified-diff lines: (tag, text). Tag `'@'` is a hunk header.
    pub lines: Vec<(char, String)>,
}

impl Preview {
    /// `+N -M path` — the one-line card shown after a write settles.
    pub fn stat_line(&self) -> String {
        format!("+{} -{} {}", self.added, self.removed, self.path)
    }
}

/// Full edit script between two texts, line by line.
pub fn diff_lines(old: &str, new: &str) -> Vec<Op> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let am = &a[pre..a.len() - suf];
    let bm = &b[pre..b.len() - suf];
    let mut ops: Vec<Op> = a[..pre].iter().map(|l| op(' ', l)).collect();
    let (n, m) = (am.len(), bm.len());
    if n > 0 && m > 0 && (n + 1).saturating_mul(m + 1) <= MAX_CELLS {
        // lcs[i][j] = LCS length of am[i..] and bm[j..].
        let w = m + 1;
        let mut lcs = vec![0u32; (n + 1) * w];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[i * w + j] = if am[i] == bm[j] {
                    lcs[(i + 1) * w + j + 1] + 1
                } else {
                    lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n && j < m {
            if am[i] == bm[j] {
                ops.push(op(' ', am[i]));
                i += 1;
                j += 1;
            } else if lcs[(i + 1) * w + j] >= lcs[i * w + j + 1] {
                ops.push(op('-', am[i]));
                i += 1;
            } else {
                ops.push(op('+', bm[j]));
                j += 1;
            }
        }
        ops.extend(am[i..].iter().map(|l| op('-', l)));
        ops.extend(bm[j..].iter().map(|l| op('+', l)));
    } else {
        ops.extend(am.iter().map(|l| op('-', l)));
        ops.extend(bm.iter().map(|l| op('+', l)));
    }
    ops.extend(a[a.len() - suf..].iter().map(|l| op(' ', l)));
    ops
}

fn op(tag: char, text: &str) -> Op {
    Op { tag, text: text.to_string() }
}

/// Collapse an edit script into hunks with `ctx` lines of context. Hunk
/// headers are `('@', "@@ -a,b +c,d @@")`; unchanged runs outside the context
/// window are dropped.
pub fn hunks(ops: &[Op], ctx: usize) -> Vec<(char, String)> {
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, o)| o.tag != ' ')
        .map(|(i, _)| i)
        .collect();
    if changed.is_empty() {
        return Vec::new();
    }
    // Group change indices whose context windows touch.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for &i in &changed {
        let lo = i.saturating_sub(ctx);
        let hi = (i + ctx + 1).min(ops.len());
        match groups.last_mut() {
            Some((_, end)) if lo <= *end => *end = hi.max(*end),
            _ => groups.push((lo, hi)),
        }
    }
    // Line numbers before each op (1-based) in old and new files.
    let mut old_no = vec![0usize; ops.len() + 1];
    let mut new_no = vec![0usize; ops.len() + 1];
    let (mut o, mut n) = (1usize, 1usize);
    for (k, op) in ops.iter().enumerate() {
        old_no[k] = o;
        new_no[k] = n;
        if op.tag != '+' {
            o += 1;
        }
        if op.tag != '-' {
            n += 1;
        }
    }
    let mut out = Vec::new();
    for (lo, hi) in groups {
        let slice = &ops[lo..hi];
        let old_len = slice.iter().filter(|o| o.tag != '+').count();
        let new_len = slice.iter().filter(|o| o.tag != '-').count();
        out.push((
            '@',
            format!("@@ -{},{} +{},{} @@", old_no[lo], old_len, new_no[lo], new_len),
        ));
        for op in slice {
            out.push((op.tag, op.text.clone()));
        }
    }
    out
}

/// Added and removed line counts of an edit script.
pub fn stats(ops: &[Op]) -> (usize, usize) {
    let added = ops.iter().filter(|o| o.tag == '+').count();
    let removed = ops.iter().filter(|o| o.tag == '-').count();
    (added, removed)
}

/// Build a preview for two complete texts.
pub fn preview(path: &str, old: &str, new: &str, new_file: bool) -> Preview {
    let ops = diff_lines(old, new);
    let (added, removed) = stats(&ops);
    Preview {
        path: path.to_string(),
        added,
        removed,
        new_file,
        lines: hunks(&ops, 2),
    }
}

/// Largest file the preview reads (larger files get no diff, only the
/// one-line summary the approval panel always shows).
const MAX_PREVIEW_BYTES: u64 = 2 * 1024 * 1024;

/// What a `write_file` / `edit_file` call would change, computed from its
/// arguments before the tool runs. `None` when the call is not a file write
/// or the edit cannot apply (the tool itself will report why).
pub fn for_call(name: &str, args: &crate::json::J) -> Option<Preview> {
    let arg = |k: &str| crate::tool::str_arg(args, k);
    let raw_path = arg("path")?;
    let path = crate::tools::expand_tilde(&raw_path);
    let shown = crate::config::home_shorten(&path);
    if let Ok(m) = std::fs::metadata(&path) {
        if m.len() > MAX_PREVIEW_BYTES {
            return None;
        }
    }
    match name {
        "write_file" => {
            let content = arg("content")?;
            match std::fs::read_to_string(&path) {
                Ok(old) => Some(preview(&shown, &old, &content, false)),
                Err(_) => Some(preview(&shown, "", &content, true)),
            }
        }
        "edit_file" => {
            let old_s = arg("old_string")?;
            let new_s = arg("new_string")?;
            if old_s.is_empty() {
                return None;
            }
            let all = matches!(args.get("replace_all"), Some(crate::json::J::Bool(true)));
            let text = std::fs::read_to_string(&path).ok()?;
            if !text.contains(&old_s) {
                return None;
            }
            let out = if all {
                text.replace(&old_s, &new_s)
            } else {
                text.replacen(&old_s, &new_s, 1)
            };
            Some(preview(&shown, &text, &out, false))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(ops: &[Op]) -> String {
        ops.iter().map(|o| o.tag).collect()
    }

    #[test]
    fn identical_texts_have_no_changes() {
        let ops = diff_lines("a\nb\nc", "a\nb\nc");
        assert_eq!(tags(&ops), "   ");
        assert!(hunks(&ops, 2).is_empty());
        assert_eq!(stats(&ops), (0, 0));
    }

    #[test]
    fn single_line_change_is_minimal() {
        let ops = diff_lines("a\nb\nc\nd", "a\nB\nc\nd");
        assert_eq!(tags(&ops), " -+  ");
        assert_eq!(stats(&ops), (1, 1));
    }

    #[test]
    fn insertion_and_deletion_in_the_middle() {
        let ops = diff_lines("1\n2\n3\n4\n5", "1\n2\nx\n3\n5");
        assert_eq!(stats(&ops), (1, 1));
        let kept: Vec<&str> = ops.iter().filter(|o| o.tag == ' ').map(|o| o.text.as_str()).collect();
        assert_eq!(kept, vec!["1", "2", "3", "5"]);
    }

    #[test]
    fn new_file_is_all_additions() {
        let p = preview("x.txt", "", "one\ntwo\n", true);
        assert_eq!((p.added, p.removed), (2, 0));
        assert!(p.new_file);
        assert_eq!(p.lines[0], ('@', "@@ -1,0 +1,2 @@".to_string()));
        assert_eq!(p.stat_line(), "+2 -0 x.txt");
    }

    #[test]
    fn hunks_keep_context_and_split_far_changes() {
        let old: Vec<String> = (1..=20).map(|i| i.to_string()).collect();
        let mut new = old.clone();
        new[1] = "two".into();
        new[17] = "eighteen".into();
        let ops = diff_lines(&old.join("\n"), &new.join("\n"));
        let h = hunks(&ops, 2);
        let headers: Vec<&String> = h.iter().filter(|(t, _)| *t == '@').map(|(_, s)| s).collect();
        assert_eq!(headers.len(), 2, "{h:?}");
        assert_eq!(headers[0], "@@ -1,4 +1,4 @@");
        assert_eq!(headers[1], "@@ -16,5 +16,5 @@");
        // Context lines stay bounded: 2 before/after each change.
        assert!(h.iter().all(|(_, s)| s != "10"));
    }

    #[test]
    fn huge_middle_falls_back_without_panicking() {
        let old: String = (0..2000).map(|i| format!("a{i}\n")).collect();
        let new: String = (0..2000).map(|i| format!("b{i}\n")).collect();
        let ops = diff_lines(&old, &new);
        assert_eq!(stats(&ops), (2000, 2000));
    }

    #[test]
    fn edit_call_preview_reads_the_file() {
        let dir = std::env::temp_dir().join(format!("dst-diff-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("a.rs");
        std::fs::write(&f, "fn main() {\n    let x = 1;\n}\n").unwrap();
        let args = crate::json::J::o(vec![
            ("path", crate::json::J::s(&f.display().to_string())),
            ("old_string", crate::json::J::s("let x = 1;")),
            ("new_string", crate::json::J::s("let x = 2;\n    let y = 3;")),
        ]);
        let p = for_call("edit_file", &args).expect("preview");
        assert_eq!((p.added, p.removed), (2, 1));
        let missing = crate::json::J::o(vec![
            ("path", crate::json::J::s(&f.display().to_string())),
            ("old_string", crate::json::J::s("nope")),
            ("new_string", crate::json::J::s("x")),
        ]);
        assert!(for_call("edit_file", &missing).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
