// SPDX-License-Identifier: AGPL-3.0-or-later
//! `install.manifest`: what an install root holds, declared by `cargo xtask dist` and read by [`crate::Tree::at_root`], `atl` and the remote installer.
//! Text, one record per line, entries sorted by path so the same tree always renders the same bytes:
//!
//! ```text
//! atl-install-manifest 1
//! tree <sha256 of every line below this one>
//! arch x86_64            the arches.toml host row the tree is built for
//! isa x86_64             its instruction-set tier (arches.toml `isa`, else the arch)
//! glibc 2.39             newest GLIBC_ version any file needs
//! component base         one per installed component
//! abi x86_64=x86_64      `--abi <android abi>=<isa>`
//! boot core-oj.jar       `--boot-jar`, in order, files of `lib/atl/boot`
//! need libc.so.6         a library no file of the tree provides: the host's
//! file <sha256> <size> <0|1 executable> <path>
//! link <path> <target>
//! ```
//!
//! The set of `file`/`link` rows is the tree: a file on disk that no row names is not part of it (`atl` reads the `--file` placements from the rows below [`FILES_DIR`], never by walking the disk).
//! `awk '$1=="file"{print $2"  "$5}' install.manifest | sha256sum -c` verifies a tree on a host that has only coreutils.

use std::fmt::Write as _;
use std::path::Path;

use sha2::{Digest as _, Sha256};

use crate::table::{FILES_DIR, MANIFEST};
use crate::tree::Abi;

pub const FORMAT: u32 = 1;
const MAGIC: &str = "atl-install-manifest";

/// One row of the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    File {
        sha256: String,
        size: u64,
        executable: bool,
        path: String,
    },
    Link {
        path: String,
        target: String,
    },
}

impl Entry {
    pub fn path(&self) -> &str {
        match self {
            Entry::File { path, .. } | Entry::Link { path, .. } => path,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub arch: String,
    pub isa: String,
    pub glibc: String,
    pub components: Vec<String>,
    /// `abi=isa` rows.
    pub abis: Vec<String>,
    /// The boot jars' file names, in `--boot-jar` order.
    pub boot: Vec<String>,
    /// The sonames the tree needs from the host.
    pub needs: Vec<String>,
    /// Sorted by path ([`Manifest::render`] sorts).
    pub entries: Vec<Entry>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}: {what}", path.display())]
    Malformed {
        path: std::path::PathBuf,
        what: String,
    },
    #[error("{}: manifest format {found}, this atl reads {FORMAT}", path.display())]
    Format {
        path: std::path::PathBuf,
        found: String,
    },
}

impl Manifest {
    /// The text, entries sorted by path, with its tree id.
    pub fn render(&self) -> String {
        let mut body = String::new();
        let mut line = |s: String| {
            body.push_str(&s);
            body.push('\n');
        };
        line(format!("arch {}", self.arch));
        line(format!("isa {}", self.isa));
        line(format!("glibc {}", self.glibc));
        for c in &self.components {
            line(format!("component {c}"));
        }
        for a in &self.abis {
            line(format!("abi {a}"));
        }
        for b in &self.boot {
            line(format!("boot {b}"));
        }
        let mut needs = self.needs.clone();
        needs.sort();
        for n in &needs {
            line(format!("need {n}"));
        }
        let mut entries: Vec<&Entry> = self.entries.iter().collect();
        entries.sort_by(|a, b| a.path().cmp(b.path()));
        for e in entries {
            line(match e {
                Entry::File {
                    sha256,
                    size,
                    executable,
                    path,
                } => format!("file {sha256} {size} {} {path}", u8::from(*executable)),
                Entry::Link { path, target } => format!("link {path} {target}"),
            });
        }
        format!(
            "{MAGIC} {FORMAT}\ntree {}\n{body}",
            hex(&Sha256::digest(body.as_bytes()))
        )
    }

    /// The tree id: the sha256 of every line after the `tree` line.
    pub fn tree_id(&self) -> String {
        let text = self.render();
        text.lines().nth(1).unwrap_or_default()["tree ".len()..].to_owned()
    }

    /// Reads `text` (from `path`, named in errors); the `tree` line must equal the digest of the lines below it.
    pub fn parse(path: &Path, text: &str) -> Result<Manifest, Error> {
        let bad = |what: String| Error::Malformed {
            path: path.to_path_buf(),
            what,
        };
        let mut lines = text.lines();
        let head = lines.next().unwrap_or_default();
        let found = head
            .strip_prefix(MAGIC)
            .map(str::trim)
            .ok_or_else(|| bad(format!("`{head}` is not a manifest header")))?;
        if found != FORMAT.to_string() {
            return Err(Error::Format {
                path: path.to_path_buf(),
                found: found.to_owned(),
            });
        }
        let tree = lines
            .next()
            .and_then(|l| l.strip_prefix("tree "))
            .ok_or_else(|| bad("no tree line".into()))?;
        let body_at = head.len() + 1 + "tree ".len() + tree.len() + 1;
        let body = text.get(body_at..).unwrap_or_default();
        if hex(&Sha256::digest(body.as_bytes())) != tree {
            return Err(bad("the tree id does not match the rows below it".into()));
        }
        let mut m = Manifest::default();
        for l in lines {
            let (key, rest) = l.split_once(' ').unwrap_or((l, ""));
            match key {
                "arch" => m.arch = rest.to_owned(),
                "isa" => m.isa = rest.to_owned(),
                "glibc" => m.glibc = rest.to_owned(),
                "component" => m.components.push(rest.to_owned()),
                "abi" => m.abis.push(rest.to_owned()),
                "boot" => m.boot.push(rest.to_owned()),
                "need" => m.needs.push(rest.to_owned()),
                "file" => {
                    let mut f = rest.splitn(4, ' ');
                    let (Some(sha256), Some(size), Some(exec), Some(p)) =
                        (f.next(), f.next(), f.next(), f.next())
                    else {
                        return Err(bad(format!("`{l}`: file rows are sha256 size exec path")));
                    };
                    m.entries.push(Entry::File {
                        sha256: sha256.to_owned(),
                        size: size
                            .parse()
                            .map_err(|_| bad(format!("`{l}`: size is not a number")))?,
                        executable: exec == "1",
                        path: p.to_owned(),
                    });
                }
                "link" => {
                    let (p, target) = rest
                        .split_once(' ')
                        .ok_or_else(|| bad(format!("`{l}`: link rows are path target")))?;
                    m.entries.push(Entry::Link {
                        path: p.to_owned(),
                        target: target.to_owned(),
                    });
                }
                other => return Err(bad(format!("unknown row `{other}`"))),
            }
        }
        Ok(m)
    }

    /// The manifest of the install root `root`.
    pub fn read(root: &Path) -> Result<Manifest, crate::tree::Error> {
        let path = root.join(MANIFEST);
        let text = std::fs::read_to_string(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                crate::tree::Error::NotInstalled {
                    root: root.to_path_buf(),
                    what: MANIFEST,
                }
            } else {
                crate::tree::Error::Io {
                    path: path.clone(),
                    source: e,
                }
            }
        })?;
        Manifest::parse(&path, &text).map_err(crate::tree::Error::Manifest)
    }

    /// The `abi` rows: the device ABIs the tree can run, preferred first (atld's `--abi`, so its abilist). `root` names the manifest in errors.
    pub fn device_abis(&self, root: &Path) -> Result<Vec<Abi>, Error> {
        self.abis
            .iter()
            .map(|line| match line.split_once('=') {
                Some((abi, isa)) => Ok(Abi {
                    abi: abi.to_owned(),
                    isa: isa.to_owned(),
                }),
                None => Err(Error::Malformed {
                    path: root.join(MANIFEST),
                    what: format!("`{line}` is not abi=isa"),
                }),
            })
            .collect()
    }

    /// The `--file` placements the tree declares: (path in the root, Android path), in manifest order.
    pub fn placements(&self) -> impl Iterator<Item = (&str, String)> {
        let base = format!("{FILES_DIR}/");
        self.entries.iter().filter_map(move |e| {
            let path = match e {
                Entry::File { path, .. } => path.as_str(),
                Entry::Link { .. } => return None,
            };
            path.strip_prefix(&base)
                .map(|rest| (path, format!("/{rest}")))
        })
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The sha256 of `bytes`, as the manifest writes it.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Manifest {
        Manifest {
            arch: "x86_64".into(),
            isa: "x86_64".into(),
            glibc: "2.39".into(),
            components: vec!["base".into(), "gpu".into()],
            abis: vec!["x86_64=x86_64".into()],
            boot: vec!["core-oj.jar".into()],
            needs: vec!["libc.so.6".into(), "libgtk-4.so.1".into()],
            entries: vec![
                Entry::Link {
                    path: "lib/atl/art/com.android.art".into(),
                    target: ".".into(),
                },
                Entry::File {
                    sha256: sha256_hex(b"abc"),
                    size: 3,
                    executable: true,
                    path: "bin/atl".into(),
                },
            ],
        }
    }

    /// The sha256 of "abc" is the FIPS 180-2 test vector, not computed by the code under test.
    #[test]
    fn the_digest_is_sha256() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn render_and_parse_round_trip_sorted() {
        let m = sample();
        let text = m.render();
        assert!(text.starts_with("atl-install-manifest 1\ntree "));
        let back = Manifest::parse(Path::new("m"), &text).unwrap();
        let mut sorted = m.clone();
        sorted.entries.reverse();
        assert_eq!(back, sorted);
        assert_eq!(back.tree_id(), m.tree_id());
    }

    #[test]
    fn an_edited_row_breaks_the_tree_id() {
        let text = sample().render().replace("glibc 2.39", "glibc 2.40");
        let err = Manifest::parse(Path::new("m"), &text)
            .unwrap_err()
            .to_string();
        assert!(err.contains("tree id"), "{err}");
    }

    #[test]
    fn a_newer_format_is_refused() {
        let text = sample().render().replace("manifest 1", "manifest 2");
        let err = Manifest::parse(Path::new("m"), &text)
            .unwrap_err()
            .to_string();
        assert!(err.contains("format 2"), "{err}");
    }

    #[test]
    fn placements_are_the_rows_below_files() {
        let mut m = sample();
        m.entries.push(Entry::File {
            sha256: sha256_hex(b""),
            size: 0,
            executable: false,
            path: format!("{FILES_DIR}/system/etc/a.xml"),
        });
        let rows: Vec<_> = m.placements().collect();
        assert_eq!(
            rows,
            [(
                "share/atl/files/system/etc/a.xml",
                "/system/etc/a.xml".to_owned()
            )]
        );
    }
}
