// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where a distro keeps its CA roots below `/etc`, and what makes those places resolve in a sandbox: `/etc` is shown whole, but a trust dir in it may be a link out of the shown root
//! (openSUSE: `/etc/ssl/certs -> ../../var/lib/ca-certificates/pem`, the very path its libgnutls has compiled in), and WebKit's network process, which runs in the app's view, then holds no root and refuses every HTTPS page.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use crate::{Link, Mount, chain_view};

/// The trust locations, the one list: the PEM bundles in the order a reader takes the first that exists (Debian/Ubuntu and the compat link on Arch, Gentoo; Arch's p11-kit extract; Fedora/RHEL; openSUSE; Alpine),
/// then the certificate dirs TLS libraries read (OpenSSL's and GnuTLS's hashed dir; Fedora/RHEL's).
/// Never a dir that also holds keys (`/etc/ssl`, `/etc/pki/tls`): a sandbox shows what a dir here leads to.
pub const LOCATIONS: [&str; 7] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/ca-certificates/extracted/tls-ca-bundle.pem",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs",
    "/etc/pki/tls/certs",
];

/// The grants for the dirs among `locations` that lead out of the shown root: each dir read-only at its own path, and the links on the way ([`chain_view`]). Exactly the dir a link names, never its parent (`/var/lib`).
/// Dirs only, do not add the bundle files: distros replace a bundle by rename, a dir's files in place. A file bind then pins an unlinked inode, and the kernel refuses to bind from it again (ENOENT), so after a CA update no zygote child would start.
pub(crate) fn view<'a>(
    locations: impl IntoIterator<Item = &'a str>,
) -> io::Result<(Vec<Mount>, Vec<Link>)> {
    let (mut mounts, mut links) = (Vec::new(), Vec::new());
    for l in locations {
        let (m, l) = chain_view(Path::new(l))?;
        if m.iter().all(|m| m.host.is_dir()) {
            mounts.extend(m);
            links.extend(l);
        }
    }
    // two locations may share a chain, and a link below a granted dir is there already (making it again fails)
    let dirs: Vec<_> = mounts.iter().map(|m| m.at.clone()).collect();
    let mut seen = BTreeSet::new();
    mounts.retain(|m| seen.insert(m.at.clone()));
    links.retain(|l| !dirs.iter().any(|d| l.at.starts_with(d)) && seen.insert(l.at.clone()));
    Ok((mounts, links))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    /// openSUSE's layout (certbundle.run, etc_ssl.run of its ca-certificates package) below a test dir, which is outside the shown root: a relative dir link and a bundle link into one store, other files beside the dir.
    struct Layout(PathBuf);

    impl Layout {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("atl-ca-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("etc/ssl/private")).expect("etc");
            fs::create_dir_all(dir.join("var/lib/ca-certificates/pem")).expect("store");
            let dir = fs::canonicalize(dir).expect("canonical");
            fs::write(dir.join("var/lib/ca-certificates/ca-bundle.pem"), "").expect("bundle");
            symlink(
                "../../var/lib/ca-certificates/pem",
                dir.join("etc/ssl/certs"),
            )
            .expect("certs");
            symlink(
                "../../var/lib/ca-certificates/ca-bundle.pem",
                dir.join("etc/ssl/ca-bundle.pem"),
            )
            .expect("ca-bundle.pem");
            Self(dir)
        }

        fn view(&self, locations: &[&str]) -> (Vec<PathBuf>, Vec<PathBuf>) {
            let at: Vec<String> = locations
                .iter()
                .map(|l| self.0.join(l).display().to_string())
                .collect();
            let (mounts, links) = view(at.iter().map(String::as_str)).expect("view");
            assert!(mounts.iter().all(|m| m.host == m.at && !m.writable));
            let rel = |p: &Path| p.strip_prefix(&self.0).expect("in the layout").to_owned();
            (
                mounts.iter().map(|m| rel(&m.at)).collect(),
                links.iter().map(|l| rel(&l.at)).collect(),
            )
        }
    }

    impl Drop for Layout {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The dir link gives exactly the store's `pem`, once however many locations lead there; the bundle file gives nothing.
    #[test]
    fn a_linked_trust_dir_is_granted_itself() {
        let l = Layout::new("dir");
        symlink("certs", l.0.join("etc/ssl/again")).expect("again");
        let (mounts, links) = l.view(&["etc/ssl/ca-bundle.pem", "etc/ssl/certs", "etc/ssl/again"]);
        assert_eq!(mounts, [Path::new("var/lib/ca-certificates/pem")]);
        assert_eq!(
            links,
            [Path::new("etc/ssl/certs"), Path::new("etc/ssl/again")]
        );
    }

    /// A bundle alone, a dangling link and an absent location give nothing.
    #[test]
    fn a_bundle_or_a_dangling_link_grants_nothing() {
        let l = Layout::new("none");
        symlink("gone", l.0.join("etc/ssl/dangling")).expect("dangling");
        let got = l.view(&[
            "etc/ssl/ca-bundle.pem",
            "etc/ssl/dangling",
            "etc/pki/tls/certs",
        ]);
        assert_eq!(got, (vec![], vec![]));
    }

    /// A location inside a granted dir adds no link there: the dir's own bind shows it.
    #[test]
    fn a_link_inside_a_granted_dir_is_not_made_again() {
        let l = Layout::new("inside");
        let pem = l.0.join("var/lib/ca-certificates/pem");
        fs::create_dir(l.0.join("var/lib/more")).expect("more");
        symlink("../../more", pem.join("more")).expect("more link");
        let (mounts, links) = l.view(&["etc/ssl/certs/more", "etc/ssl/certs"]);
        assert_eq!(
            mounts,
            [
                Path::new("var/lib/more"),
                Path::new("var/lib/ca-certificates/pem")
            ]
        );
        assert_eq!(links, [Path::new("etc/ssl/certs")]);
    }
}
