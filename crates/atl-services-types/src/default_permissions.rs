// SPDX-License-Identifier: AGPL-3.0-or-later
//! The default-permission exception files DefaultPermissionGrantPolicy reads (frameworks/base/services/core/java/com/android/server/pm/permission/DefaultPermissionGrantPolicy.java):
//! `<partition>/etc/default-permissions/*.xml` of system, vendor, odm, product, system_ext, oem (getDefaultPermissionFiles :1480-1509), each file `<exceptions><exception package [cert]><permission name [fixed] [whitelisted]/>`
//! (parse :1558-1670). A package named in several exceptions keeps its first `cert` and collects every row in file order (outGrantExceptions); a non-xml file is skipped; other tags are skipped (AOSP logs them).
//! Not read: the `sha256-cert-digest` attribute some vendors write (AOSP reads `cert` only, so those rows are system-app rows); aconfig-flag `<permission>` skipping (no flag is set here).
//! A file AOSP would log and skip (unparsable XML, a wrong root, a row without name) is an error here, like system_config.rs: every file under these dirs is ATL's own placement.

use std::path::Path;

use anyhow::{Context as _, Result, bail};

/// The partitions read, in AOSP's order.
pub const PARTITIONS: [&str; 6] = ["system", "vendor", "odm", "product", "system_ext", "oem"];

/// Which packages an `<exception>` applies to (isSystemOrCertificateMatchingPackage :1672-1682).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cert {
    /// no `cert`: a system app (ApplicationInfo.isSystemApp)
    System,
    /// `cert="platform"`: signed with the platform key
    Platform,
    /// a SHA-256 certificate digest (`AA:BB:..`, colons dropped, hex decoded): a package with that signing certificate; an undecodable one is empty and matches nothing
    Digest(Vec<u8>),
}

/// One `<permission>` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultGrant {
    pub name: String,
    /// `fixed="true"`: the grant is SYSTEM_FIXED
    pub fixed: bool,
    /// `whitelisted="true"`: the grant overrides user choices (the `ignoreSystemPackage` argument of grantRuntimePermissions)
    pub whitelisted: bool,
}

/// One package's rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exception {
    pub package: String,
    pub cert: Cert,
    pub grants: Vec<DefaultGrant>,
}

/// Every exception, in first-named order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultGrants(Vec<Exception>);

impl DefaultGrants {
    /// The exceptions, one per package.
    pub fn exceptions(&self) -> &[Exception] {
        &self.0
    }

    /// Every default-permissions file under `root`'s partitions (names sorted within a directory: AOSP's `listFiles` order is unspecified); a missing partition or directory adds nothing.
    pub fn read(root: &Path) -> Result<DefaultGrants> {
        let mut out = DefaultGrants::default();
        for part in PARTITIONS {
            let Ok(entries) = std::fs::read_dir(root.join(part).join("etc/default-permissions"))
            else {
                continue;
            };
            let mut files = Vec::new();
            for e in entries {
                let path = e?.path();
                if path.extension().is_some_and(|x| x == "xml") && path.is_file() {
                    files.push(path);
                }
            }
            files.sort();
            for path in files {
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                out.file(&text)
                    .with_context(|| format!("default-permissions file {}", path.display()))?;
            }
        }
        Ok(out)
    }

    /// The set from file texts, in order.
    pub fn from_texts<'a>(texts: impl IntoIterator<Item = &'a str>) -> Result<DefaultGrants> {
        let mut out = DefaultGrants::default();
        for t in texts {
            out.file(t)?;
        }
        Ok(out)
    }

    fn file(&mut self, text: &str) -> Result<()> {
        let doc = roxmltree::Document::parse(text)?;
        for exceptions in doc.root().children().filter(roxmltree::Node::is_element) {
            // parse :1558-1574: an unknown top-level tag is logged and skipped
            if exceptions.tag_name().name() != "exceptions" {
                continue;
            }
            for e in exceptions.children().filter(roxmltree::Node::is_element) {
                if e.tag_name().name() != "exception" {
                    continue;
                }
                let package = e
                    .attribute("package")
                    .filter(|p| !p.is_empty())
                    .context("<exception> without package")?;
                let at = match self.0.iter().position(|x| x.package == package) {
                    Some(at) => at,
                    None => {
                        self.0.push(Exception {
                            package: package.to_owned(),
                            cert: cert_of(e.attribute("cert")),
                            grants: Vec::new(),
                        });
                        self.0.len() - 1
                    }
                };
                for row in e.children().filter(roxmltree::Node::is_element) {
                    if row.tag_name().name() != "permission" {
                        continue;
                    }
                    let Some(name) = row.attribute("name") else {
                        bail!("<exception {package}>: a <permission> without name");
                    };
                    let flag = |a| row.attribute(a) == Some("true");
                    self.0[at].grants.push(DefaultGrant {
                        name: name.to_owned(),
                        fixed: flag("fixed"),
                        whitelisted: flag("whitelisted"),
                    });
                }
            }
        }
        Ok(())
    }
}

fn cert_of(cert: Option<&str>) -> Cert {
    match cert {
        None => Cert::System,
        Some("platform") => Cert::Platform,
        Some(c) => Cert::Digest(hex(&c.replace(':', "")).unwrap_or_default()),
    }
}

/// HexEncoding.decode: an even count of hex digits.
fn hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows merge per package in file order; the first exception's cert counts; `fixed` / `whitelisted` default false; the vendor `sha256-cert-digest` attribute is not `cert`; other tags are skipped.
    #[test]
    fn rows_merge_per_package_and_cert_is_the_first() {
        let a = r#"<?xml version='1.0' encoding='utf-8' standalone='yes' ?>
<exceptions>
  <exception package="org.a" sha256-cert-digest="AA:BB"><permission name="p.one" fixed="true"/><other/></exception>
  <exception package="org.b" cert="platform"><permission name="p.two" whitelisted="true"/></exception>
</exceptions>"#;
        let b = r#"<exceptions><exception package="org.a" cert="00:ff"><permission name="p.three"/></exception><exception package="org.c" cert="0g"/></exceptions>"#;
        let g = DefaultGrants::from_texts([a, b]).expect("parses");
        let rows = |i: usize| {
            g.exceptions()[i]
                .grants
                .iter()
                .map(|r| (r.name.as_str(), r.fixed, r.whitelisted))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            g.exceptions()
                .iter()
                .map(|e| e.package.as_str())
                .collect::<Vec<_>>(),
            ["org.a", "org.b", "org.c"]
        );
        assert_eq!(g.exceptions()[0].cert, Cert::System);
        assert_eq!(rows(0), [("p.one", true, false), ("p.three", false, false)]);
        assert_eq!(g.exceptions()[1].cert, Cert::Platform);
        assert_eq!(rows(1), [("p.two", false, true)]);
        assert_eq!(g.exceptions()[2].cert, Cert::Digest(Vec::new()));
        assert_eq!(hex("00ff"), Some(vec![0, 255]));
    }

    /// The directory walk: every partition's `etc/default-permissions`, xml only, a missing partition adds nothing.
    #[test]
    fn read_walks_the_partitions() {
        let root = std::env::temp_dir().join(format!("atl-default-perms-{}", std::process::id()));
        for (part, file, package) in [
            ("product", "a.xml", "org.p"),
            ("system_ext", "b.xml", "org.s"),
            ("product", "skip.txt", "org.no"),
        ] {
            let dir = root.join(part).join("etc/default-permissions");
            std::fs::create_dir_all(&dir).expect("dir");
            std::fs::write(
                dir.join(file),
                format!(
                    r#"<exceptions><exception package="{package}"><permission name="p"/></exception></exceptions>"#
                ),
            )
            .expect("file");
        }
        let g = DefaultGrants::read(&root).expect("reads");
        std::fs::remove_dir_all(&root).expect("cleanup");
        assert_eq!(
            g.exceptions()
                .iter()
                .map(|e| e.package.as_str())
                .collect::<Vec<_>>(),
            ["org.p", "org.s"]
        );
    }
}
