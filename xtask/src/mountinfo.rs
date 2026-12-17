// SPDX-License-Identifier: AGPL-3.0-or-later
//! `/proc/self/mountinfo` (proc(5)): the mount that holds a path.

use std::path::{Path, PathBuf};

pub const PATH: &str = "/proc/self/mountinfo";

/// One mount line's fields this crate reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub point: PathBuf,
    pub fstype: String,
    pub source: String,
    /// per-superblock options (`upperdir=...` for overlayfs), unescaped.
    pub super_opts: String,
}

impl Mount {
    /// The value of superblock option `key` (`upperdir`).
    pub fn super_opt(&self, key: &str) -> Option<&str> {
        let prefix = format!("{key}=");
        self.super_opts
            .split(',')
            .find_map(|o| o.strip_prefix(prefix.as_str()))
    }
}

/// The mount holding `path`: the longest mount point that prefixes it; None when no line does.
pub fn holding(mountinfo: &str, path: &Path) -> Option<Mount> {
    // fields: id parent maj:min root mountpoint opts [optional...] - fstype source superopts
    mountinfo
        .lines()
        .filter_map(|line| {
            let (head, tail) = line.split_once(" - ")?;
            let point = PathBuf::from(unescape(head.split_whitespace().nth(4)?));
            let mut tail = tail.split_whitespace();
            let (fstype, source) = (tail.next()?, tail.next()?);
            Some(Mount {
                point,
                fstype: fstype.to_owned(),
                source: unescape(source),
                super_opts: unescape(tail.next().unwrap_or_default()),
            })
        })
        .filter(|m| path.starts_with(&m.point))
        // the last of equal points is the top mount (a bind over an earlier one)
        .max_by_key(|m| m.point.as_os_str().len())
}

/// mountinfo octal-escapes space, tab, newline and backslash: `\040`, `\011`, `\012`, `\134`.
fn unescape(field: &str) -> String {
    field
        .replace(r"\040", " ")
        .replace(r"\011", "\t")
        .replace(r"\012", "\n")
        .replace(r"\134", r"\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_escapes_come_back() {
        assert_eq!(unescape(r"/srv/a\040b\134c"), "/srv/a b\\c");
    }

    #[test]
    fn a_later_mount_at_the_same_point_is_the_top_one() {
        let info = "\
1 0 8:1 / /a rw - ext4 /dev/sda1 rw
2 1 0:9 / /a rw - overlay overlay rw,upperdir=/u,workdir=/w
";
        let m = holding(info, Path::new("/a/b")).expect("held");
        assert_eq!(m.fstype, "overlay");
        assert_eq!(m.super_opt("upperdir"), Some("/u"));
        assert_eq!(m.super_opt("upper"), None);
    }
}
