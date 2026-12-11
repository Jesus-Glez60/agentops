//! Stage 1: a unified diff (`git diff -U0`) as the new-side line ranges and
//! added lines of each touched file. Nothing else in the workspace parses
//! diffs; this reads only what the review needs.

/// One file's changes, on the new side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHunks {
    pub path: String,
    /// Inclusive new-side line ranges. A delete-only hunk is the one line
    /// it sits at, so the symbol around a deletion still counts as touched.
    pub ranges: Vec<(i64, i64)>,
    /// Added lines with their new-side line numbers.
    pub added: Vec<(i64, String)>,
}

/// The files `diff` touches, in diff order. Deleted and binary files are
/// left out: there is no new side to review.
pub fn parse(diff: &str) -> Vec<FileHunks> {
    let mut out: Vec<FileHunks> = Vec::new();
    let mut current: Option<FileHunks> = None;
    let mut next_line = 0i64;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            out.extend(current.take());
        } else if let Some(path) = line.strip_prefix("+++ ") {
            current = match path.trim_end() {
                "/dev/null" => None,
                p => Some(FileHunks { path: p.strip_prefix("b/").unwrap_or(p).to_string(), ranges: Vec::new(), added: Vec::new() }),
            };
        } else if let Some(header) = line.strip_prefix("@@ ") {
            let Some(file) = current.as_mut() else { continue };
            let Some((start, count)) = new_side(header) else { continue };
            file.ranges.push(if count == 0 { (start.max(1), start.max(1)) } else { (start, start + count - 1) });
            next_line = start;
        } else if let Some(text) = line.strip_prefix('+') {
            if let Some(file) = current.as_mut() {
                file.added.push((next_line, text.to_string()));
                next_line += 1;
            }
        } else if line.starts_with(' ') {
            next_line += 1;
        }
    }
    out.extend(current);
    out.retain(|f| !f.ranges.is_empty());
    out
}

/// `+c,d` from a hunk header's `-a,b +c,d @@`; `d` defaults to 1.
fn new_side(header: &str) -> Option<(i64, i64)> {
    let plus = header.split_whitespace().find(|t| t.starts_with('+'))?;
    let mut parts = plus[1..].splitn(2, ',');
    let start = parts.next()?.parse().ok()?;
    let count = match parts.next() {
        Some(c) => c.parse().ok()?,
        None => 1,
    };
    Some((start, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ranges_and_added_lines_of_a_u0_diff() {
        let diff = "diff --git a/src/a.rs b/src/a.rs\nindex 1..2 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -3 +3,2 @@ fn x\n-old\n+new one\n+new two\n@@ -10,2 +11,0 @@\n-gone\n-gone too\n";
        let files = parse(diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/a.rs");
        assert_eq!(files[0].ranges, vec![(3, 4), (11, 11)]);
        assert_eq!(files[0].added, vec![(3, "new one".to_string()), (4, "new two".to_string())]);
    }

    #[test]
    fn a_new_file_counts_and_a_deleted_or_binary_file_does_not() {
        let diff = "diff --git a/new.rs b/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/new.rs\n@@ -0,0 +1,2 @@\n+fn a() {}\n+fn b() {}\n\
diff --git a/old.rs b/old.rs\ndeleted file mode 100644\n--- a/old.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-fn c() {}\n\
diff --git a/img.png b/img.png\nBinary files a/img.png and b/img.png differ\n";
        let files = parse(diff);
        assert_eq!(files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), vec!["new.rs"]);
        assert_eq!(files[0].ranges, vec![(1, 2)]);
    }

    #[test]
    fn a_rename_reports_the_new_path() {
        let diff = "diff --git a/old/x.rs b/new/x.rs\nsimilarity index 90%\nrename from old/x.rs\nrename to new/x.rs\n--- a/old/x.rs\n+++ b/new/x.rs\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(parse(diff)[0].path, "new/x.rs");
    }

    #[test]
    fn context_lines_advance_the_new_side_line_number() {
        let diff = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1,3 +1,4 @@\n ctx\n+added\n ctx\n+added2\n";
        assert_eq!(parse(diff)[0].added, vec![(2, "added".to_string()), (4, "added2".to_string())]);
    }
}
