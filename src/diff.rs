//! A small unified-style line diff for `--dry-run` output.

pub fn unified(path: &str, before: &str, after: &str) -> String {
    let path = path.trim_start_matches('/');
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    // longest common subsequence table
    let mut t = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            t[i][j] = if a[i] == b[j] {
                t[i + 1][j + 1] + 1
            } else {
                t[i + 1][j].max(t[i][j + 1])
            };
        }
    }
    let mut ops: Vec<(char, &str)> = vec![];
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            ops.push((' ', a[i]));
            i += 1;
            j += 1;
        } else if t[i + 1][j] >= t[i][j + 1] {
            ops.push(('-', a[i]));
            i += 1;
        } else {
            ops.push(('+', b[j]));
            j += 1;
        }
    }
    while i < a.len() {
        ops.push(('-', a[i]));
        i += 1;
    }
    while j < b.len() {
        ops.push(('+', b[j]));
        j += 1;
    }
    let mut out = String::new();
    let from = if before.is_empty() {
        "/dev/null".to_string()
    } else {
        format!("a/{path}")
    };
    let to = if after.is_empty() {
        "/dev/null".to_string()
    } else {
        format!("b/{path}")
    };
    out.push_str(&format!("--- {from}\n+++ {to}\n"));
    // keep three lines of context around changes
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, (c, _))| *c != ' ')
        .map(|(i, _)| i)
        .collect();
    let mut keep = vec![false; ops.len()];
    for c in &changed {
        let lo = c.saturating_sub(3);
        let hi = (c + 3).min(ops.len().saturating_sub(1));
        for k in keep.iter_mut().take(hi + 1).skip(lo) {
            *k = true;
        }
    }
    let mut last_kept = true;
    for (idx, (c, line)) in ops.iter().enumerate() {
        if keep[idx] {
            if !last_kept {
                out.push_str("@@\n");
            }
            out.push(*c);
            out.push_str(line);
            out.push('\n');
        }
        last_kept = keep[idx];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_added_and_removed_lines() {
        let d = unified(
            "f.json",
            "{\n  \"a\": 1\n}\n",
            "{\n  \"a\": 1,\n  \"b\": 2\n}\n",
        );
        assert!(d.contains("--- a/f.json"));
        assert!(d.contains("-  \"a\": 1\n"));
        assert!(d.contains("+  \"a\": 1,\n"));
        assert!(d.contains("+  \"b\": 2\n"));
    }

    #[test]
    fn new_file() {
        let d = unified("n.toml", "", "x = 1\n");
        assert!(d.contains("--- /dev/null"));
        assert!(d.contains("+x = 1"));
    }
}
