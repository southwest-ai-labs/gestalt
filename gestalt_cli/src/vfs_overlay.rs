//! Pure-Rust, cross-platform VFS overlay copy and diff helpers.

use gestalt_router::worktree::normalize_path_simple;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const MAX_DIFF_CHARS: usize = 10_000;
pub const NO_CHANGES_MESSAGE: &str = "No changes detected between VFS base and overlay";
const MAX_LCS_CELLS: usize = 250_000;

enum EntryKind {
    Dir,
    File,
    Symlink(PathBuf),
}

fn io_err(ctx: &str, path: &Path, err: std::io::Error) -> String {
    format!("{ctx} '{}': {err}", path.display())
}

fn ensure_within(path: &Path, root: &Path) -> Result<PathBuf, String> {
    let canon = fs::canonicalize(path).map_err(|e| io_err("resolve", path, e))?;
    if !canon.starts_with(root) {
        return Err(format!("VFS sandbox violation: '{}'", path.display()));
    }
    Ok(canon)
}

fn validate_symlink(link: &Path, target: &Path, root: &Path) -> Result<(), String> {
    let cand = if target.is_absolute() {
        normalize_path_simple(target)
    } else {
        normalize_path_simple(&link.parent().unwrap_or(root).join(target))
    };
    if !cand.starts_with(root) {
        return Err(format!("VFS sandbox violation: '{}'", link.display()));
    }
    if cand.exists() {
        ensure_within(&cand, root)?;
    }
    Ok(())
}

fn walk_confined(
    root: &Path,
    dir: &Path,
    prefix: &str,
    f: &mut impl FnMut(&str, &Path, EntryKind) -> Result<(), String>,
) -> Result<(), String> {
    for entry_res in fs::read_dir(dir).map_err(|e| io_err("read dir", dir, e))? {
        let entry = entry_res.map_err(|e| io_err("read entry", dir, e))?;
        let name = entry.file_name();
        let mut comps = Path::new(&name).components();
        let valid = matches!(
            (comps.next(), comps.next()),
            (Some(Component::Normal(_)), None)
        );
        if !valid {
            return Err(format!("Unsafe VFS path: '{}'", name.to_string_lossy()));
        }
        let path = entry.path();
        let rel = if prefix.is_empty() {
            name.to_string_lossy().into_owned()
        } else {
            format!("{prefix}/{}", name.to_string_lossy())
        };
        let meta = fs::symlink_metadata(&path).map_err(|e| io_err("stat", &path, e))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&path).map_err(|e| io_err("readlink", &path, e))?;
            validate_symlink(&path, &target, root)?;
            f(&rel, &path, EntryKind::Symlink(target))?;
        } else if ft.is_dir() {
            let next = ensure_within(&path, root)?;
            f(&rel, &next, EntryKind::Dir)?;
            walk_confined(root, &next, &rel, f)?;
        } else if ft.is_file() {
            f(&rel, &path, EntryKind::File)?;
        }
    }
    Ok(())
}

fn copy_symlink(src: &Path, target: &Path, dst: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let _ = src;
        std::os::unix::fs::symlink(target, dst).map_err(|e| io_err("symlink", dst, e))
    }
    #[cfg(windows)]
    {
        let res = if src.is_dir() {
            std::os::windows::fs::symlink_dir(target, dst)
        } else {
            std::os::windows::fs::symlink_file(target, dst)
        };
        res.map_err(|e| {
            format!(
                "Failed to copy symlink '{}': {e}. Enable Windows Developer Mode or run as Administrator.",
                dst.display()
            )
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (src, target, dst);
        Err("Copying symlinks is not supported on this platform".to_string())
    }
}

/// Recursively copies `src` into `dst` using pure Rust `std::fs`.
pub fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.is_dir() {
        return Err(format!(
            "VFS source is not a directory: '{}'",
            src.display()
        ));
    }
    let src_root = fs::canonicalize(src).map_err(|e| io_err("resolve src", src, e))?;
    fs::create_dir_all(dst).map_err(|e| io_err("create dst", dst, e))?;
    let dst_root = fs::canonicalize(dst).map_err(|e| io_err("resolve dst", dst, e))?;
    if dst_root.starts_with(&src_root) {
        return Err(format!(
            "Overlay '{}' cannot be inside VFS source",
            dst_root.display()
        ));
    }
    walk_confined(&src_root, &src_root, "", &mut |rel, src_p, kind| {
        let dst_p = dst_root.join(rel);
        if !normalize_path_simple(&dst_p).starts_with(&dst_root) {
            return Err(format!("VFS sandbox violation: '{}'", dst_p.display()));
        }
        match kind {
            EntryKind::Dir => fs::create_dir_all(&dst_p).map_err(|e| io_err("mkdir", &dst_p, e)),
            EntryKind::File => fs::copy(src_p, &dst_p)
                .map(|_| ())
                .map_err(|e| io_err("copy", src_p, e)),
            EntryKind::Symlink(t) => copy_symlink(src_p, &t, &dst_p),
        }
    })
}

fn push_lines(out: &mut String, prefix: char, lines: &[&str]) {
    for line in lines {
        out.push(prefix);
        out.push_str(line);
        out.push('\n');
    }
}

fn format_line_diff(old_text: &str, new_text: &str) -> String {
    let old_l: Vec<&str> = old_text.lines().collect();
    let new_l: Vec<&str> = new_text.lines().collect();
    let pre = old_l.iter().zip(&new_l).take_while(|(a, b)| a == b).count();
    let suf = old_l[pre..]
        .iter()
        .rev()
        .zip(new_l[pre..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let mid_o = &old_l[pre..old_l.len() - suf];
    let mid_n = &new_l[pre..new_l.len() - suf];

    let mut out = String::new();
    push_lines(&mut out, ' ', &old_l[pre.saturating_sub(2)..pre]);
    if mid_o.len().saturating_mul(mid_n.len()) <= MAX_LCS_CELLS {
        let cols = mid_n.len() + 1;
        let mut dp = vec![0usize; (mid_o.len() + 1) * cols];
        for i in (0..mid_o.len()).rev() {
            for j in (0..mid_n.len()).rev() {
                dp[i * cols + j] = if mid_o[i] == mid_n[j] {
                    dp[(i + 1) * cols + j + 1] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < mid_o.len() && j < mid_n.len() {
            if mid_o[i] == mid_n[j] {
                push_lines(&mut out, ' ', &[mid_o[i]]);
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + j + 1] {
                push_lines(&mut out, '-', &[mid_o[i]]);
                i += 1;
            } else {
                push_lines(&mut out, '+', &[mid_n[j]]);
                j += 1;
            }
        }
        push_lines(&mut out, '-', &mid_o[i..]);
        push_lines(&mut out, '+', &mid_n[j..]);
    } else {
        push_lines(&mut out, '-', mid_o);
        push_lines(&mut out, '+', mid_n);
    }
    let s = old_l.len() - suf;
    push_lines(&mut out, ' ', &old_l[s..(s + 2).min(old_l.len())]);
    out
}

fn collect_files(root: &Path) -> Result<BTreeMap<String, PathBuf>, String> {
    if !root.is_dir() {
        return Err(format!("VFS path is not a directory: '{}'", root.display()));
    }
    let canon = fs::canonicalize(root).map_err(|e| io_err("resolve", root, e))?;
    let mut files = BTreeMap::new();
    walk_confined(&canon, &canon, "", &mut |rel, path, kind| {
        if matches!(kind, EntryKind::File)
            || (matches!(kind, EntryKind::Symlink(_)) && path.is_file())
        {
            files.insert(rel.to_string(), path.to_path_buf());
        }
        Ok(())
    })?;
    Ok(files)
}

/// Compares `base` and `overlay` trees and returns the raw unified-style diff.
pub fn diff_dirs(base: &Path, overlay: &Path) -> Result<String, String> {
    let (bf, of) = (collect_files(base)?, collect_files(overlay)?);
    let keys: BTreeSet<&String> = bf.keys().chain(of.keys()).collect();
    let mut diff = String::new();
    for rel in keys {
        match (bf.get(rel), of.get(rel)) {
            (None, Some(p)) | (Some(p), None) => {
                let (hdr, sign, verb) = if !bf.contains_key(rel) {
                    (format!("--- /dev/null\n+++ overlay/{rel}\n"), '+', "added")
                } else {
                    (format!("--- base/{rel}\n+++ /dev/null\n"), '-', "removed")
                };
                let bytes = fs::read(p).map_err(|e| io_err("read", p, e))?;
                diff.push_str(&hdr);
                match std::str::from_utf8(&bytes) {
                    Ok(t) => push_lines(&mut diff, sign, &t.lines().collect::<Vec<_>>()),
                    Err(_) => {
                        diff.push_str(&format!("Binary file {verb} ({} bytes)\n", bytes.len()))
                    },
                }
            },
            (Some(bp), Some(op)) => {
                let b = fs::read(bp).map_err(|e| io_err("read", bp, e))?;
                let o = fs::read(op).map_err(|e| io_err("read", op, e))?;
                if b != o {
                    diff.push_str(&format!("--- base/{rel}\n+++ overlay/{rel}\n"));
                    match (std::str::from_utf8(&b), std::str::from_utf8(&o)) {
                        (Ok(old_t), Ok(new_t)) => diff.push_str(&format_line_diff(old_t, new_t)),
                        _ => diff.push_str(&format!(
                            "Binary files base/{rel} and overlay/{rel} differ\n"
                        )),
                    }
                }
            },
            (None, None) => {},
        }
    }
    Ok(diff)
}

/// Returns a UTF-8 safe prefix of `text` with at most `max_chars` characters.
pub fn preview_chars(text: &str, max_chars: usize) -> &str {
    text.char_indices()
        .nth(max_chars)
        .map_or(text, |(i, _)| &text[..i])
}

/// Formats the overlay diff for archiving, preserving the 10,000-character limit.
pub fn format_overlay_diff(base: &Path, overlay: &Path) -> Result<(String, bool), String> {
    let raw = diff_dirs(base, overlay)?;
    if raw.is_empty() {
        return Ok((NO_CHANGES_MESSAGE.to_string(), false));
    }
    if raw.chars().count() > MAX_DIFF_CHARS {
        let p = preview_chars(&raw, MAX_DIFF_CHARS);
        Ok((
            format!("{p}...\n[diff truncated at {MAX_DIFF_CHARS} chars]"),
            true,
        ))
    } else {
        Ok((raw, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_copy_dir_recursive_nested_and_guards() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("base"), tmp.path().join("overlay"));
        fs::create_dir_all(src.join("nested/deep")).unwrap();
        fs::create_dir_all(src.join("empty")).unwrap();
        fs::write(src.join("root.txt"), "hello\n").unwrap();
        fs::write(src.join("nested/deep/file.rs"), "fn main() {}\n").unwrap();

        copy_dir_recursive(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("root.txt")).unwrap(), "hello\n");
        let nested = fs::read_to_string(dst.join("nested/deep/file.rs")).unwrap();
        assert_eq!(nested, "fn main() {}\n");
        assert!(dst.join("empty").is_dir());
        let err = copy_dir_recursive(&src, &src.join("sub")).unwrap_err();
        assert!(err.contains("cannot be inside"));
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_escape_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("secret.txt");
        fs::write(&outside, "secret").unwrap();
        let (src, dst) = (tmp.path().join("base"), tmp.path().join("overlay"));
        fs::create_dir_all(&src).unwrap();
        std::os::unix::fs::symlink(&outside, src.join("escape")).unwrap();
        assert!(copy_dir_recursive(&src, &dst)
            .unwrap_err()
            .contains("sandbox"));
        fs::create_dir_all(&dst).unwrap();
        assert!(diff_dirs(&src, &dst).unwrap_err().contains("sandbox"));
    }

    #[test]
    fn test_overlay_diff_scenarios() {
        let tmp = tempfile::tempdir().unwrap();
        let (base, over) = (tmp.path().join("base"), tmp.path().join("overlay"));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::write(base.join("src/mod.rs"), "a\nold\nc\n").unwrap();
        fs::write(base.join("removed.txt"), "bye\n").unwrap();
        copy_dir_recursive(&base, &over).unwrap();

        let (same, changed) = format_overlay_diff(&base, &over).unwrap();
        assert!(!changed && same == NO_CHANGES_MESSAGE);

        fs::write(over.join("src/mod.rs"), "a\nnew\nc\n").unwrap();
        fs::remove_file(over.join("removed.txt")).unwrap();
        fs::write(over.join("src/added.rs"), "pub const X: i32 = 1;\n").unwrap();
        let (diff, changed) = format_overlay_diff(&base, &over).unwrap();
        assert!(changed);
        assert!(diff.contains("--- base/src/mod.rs\n+++ overlay/src/mod.rs\n"));
        assert!(diff.contains("-old\n+new\n"));
        assert!(diff.contains("--- base/removed.txt\n+++ /dev/null\n-bye\n"));
        assert!(diff.contains("--- /dev/null\n+++ overlay/src/added.rs\n+pub const X: i32 = 1;\n"));

        fs::write(over.join("big.txt"), "é".repeat(MAX_DIFF_CHARS + 500)).unwrap();
        let (trunc, _) = format_overlay_diff(&base, &over).unwrap();
        assert!(trunc.ends_with("[diff truncated at 10000 chars]"));
    }
}
