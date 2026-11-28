//! Line diffs split into hunks, so the user can accept or reject each change separately.

use serde::Serialize;
use similar::{Algorithm, DiffTag, capture_diff_slices};
use std::ops::Range;

#[derive(Clone, Debug, Serialize)]
pub struct Hunk {
    /// `@@ -old_start,old_len +new_start,new_len @@`
    pub header: String,
    /// Diff lines prefixed with ' ' (context), '-' (removed) or '+' (added); no trailing newline.
    pub lines: Vec<String>,
}

struct Op {
    tag: DiffTag,
    old: Range<usize>,
    new: Range<usize>,
}

pub struct Plan {
    old: Vec<String>,
    new: Vec<String>,
    ops: Vec<Op>,
    /// Range of `ops` indices that make up each hunk.
    hunks: Vec<Range<usize>>,
}

fn lines(s: &str) -> Vec<String> {
    s.split_inclusive('\n').map(String::from).collect()
}

impl Plan {
    pub fn new(old: &str, new: &str) -> Self {
        let (o, n) = (lines(old), lines(new));
        let ops: Vec<Op> = capture_diff_slices(Algorithm::Myers, &o, &n)
            .into_iter()
            .map(|op| {
                let (tag, old, new) = op.as_tag_tuple();
                Op { tag, old, new }
            })
            .collect();
        let mut hunks = vec![];
        let mut start = None;
        for (i, op) in ops.iter().enumerate() {
            match (op.tag == DiffTag::Equal, start) {
                (false, None) => start = Some(i),
                (true, Some(s)) => {
                    hunks.push(s..i);
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s) = start {
            hunks.push(s..ops.len());
        }
        Self { old: o, new: n, ops, hunks }
    }

    pub fn views(&self, context: usize) -> Vec<Hunk> {
        let strip = |s: &str| s.trim_end_matches(['\n', '\r']).to_string();
        self.hunks
            .iter()
            .map(|h| {
                let first = &self.ops[h.start];
                let last = &self.ops[h.end - 1];
                let (os, oe) = (first.old.start, last.old.end);
                let (ns, ne) = (first.new.start, last.new.end);
                let cs = os.saturating_sub(context);
                let ce = (oe + context).min(self.old.len());
                let mut out = vec![];
                for l in &self.old[cs..os] {
                    out.push(format!(" {}", strip(l)));
                }
                for op in &self.ops[h.clone()] {
                    for l in &self.old[op.old.clone()] {
                        out.push(format!("-{}", strip(l)));
                    }
                    for l in &self.new[op.new.clone()] {
                        out.push(format!("+{}", strip(l)));
                    }
                }
                for l in &self.old[oe..ce] {
                    out.push(format!(" {}", strip(l)));
                }
                let header = format!("@@ -{},{} +{},{} @@", os + 1, oe - os, ns + 1, ne - ns);
                Hunk { header, lines: out }
            })
            .collect()
    }

    /// Rebuilds the file taking the new side only for accepted hunks.
    pub fn apply(&self, accepted: &[bool]) -> String {
        let mut owner = vec![None; self.ops.len()];
        for (h, r) in self.hunks.iter().enumerate() {
            for slot in &mut owner[r.clone()] {
                *slot = Some(h);
            }
        }
        let mut out = String::new();
        for (i, op) in self.ops.iter().enumerate() {
            let take_new = owner[i].is_some_and(|h| accepted.get(h).copied().unwrap_or(false));
            let src = if take_new { &self.new[op.new.clone()] } else { &self.old[op.old.clone()] };
            for l in src {
                out.push_str(l);
            }
        }
        out
    }
}

/// Plain-text unified diff for display (approval previews, logs).
pub fn render(hunks: &[Hunk], max_lines: usize) -> String {
    let mut out = vec![];
    for h in hunks {
        out.push(h.header.clone());
        out.extend(h.lines.iter().cloned());
    }
    let n = out.len();
    if n > max_lines {
        out.truncate(max_lines);
        out.push(format!("… ({} more diff lines)", n - max_lines));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_apply() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let new = "a\nB\nc\nd\ne\nf\nG\nh\nextra\n";
        let p = Plan::new(old, new);
        assert_eq!(p.views(0).len(), 3);
        assert_eq!(p.apply(&[true, true, true]), new);
        assert_eq!(p.apply(&[false, false, false]), old);
        assert_eq!(p.apply(&[true, false, false]), "a\nB\nc\nd\ne\nf\ng\nh\n");
        assert_eq!(p.apply(&[false, false, true]), "a\nb\nc\nd\ne\nf\ng\nh\nextra\n");
        let v = p.views(1);
        assert_eq!(v[0].lines, vec![" a", "-b", "+B", " c"]);
        assert!(v[0].header.starts_with("@@ -2,1 +2,1"));
    }

    #[test]
    fn new_file_is_one_hunk() {
        let p = Plan::new("", "x\ny\n");
        assert_eq!(p.views(0).len(), 1);
        assert_eq!(p.apply(&[false]), "");
        assert_eq!(p.apply(&[true]), "x\ny\n");
    }
}
