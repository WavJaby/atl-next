// SPDX-License-Identifier: AGPL-3.0-or-later
//! Every installed /data package's code in one dir, what a process sees at /data/app: `<data root>/code_view/app/<package>`, hard links to the files of `apps/<package>/apk` (no second copy).
//! Why one dir: on AOSP base.apk is 0644 in a 0755 dir, any app opens another's code by path (`createPackageContext`), also of a package installed after its own start. A bind per package is fixed at the
//! process's start, while an entry renamed into a bound dir shows in every process at once.
//! Hard links, not symlinks: a link's target would have to be in the process's view, and `apps/<package>` holds the data dirs too.
//! Derived state: [`rebuild`] makes it anew at each start, so nothing a killed run left counts. The dir itself stays the same for the whole run: the binds hold its inode.
//! An entry is made whole in `code_view/new`, outside the bound dir, and put in place by [`code_swap::replace`], as the code itself is.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use atl_data_root::{Item, code_view_dir, package_dir};

use crate::code_swap;

/// The dir bound at /data/app.
pub fn shown(data_root: &Path) -> PathBuf {
    code_view_dir(data_root).join("app")
}

fn staged(data_root: &Path, package: &str) -> PathBuf {
    code_view_dir(data_root).join("new").join(package)
}

fn remove(dir: &Path) -> Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// `to`: a new dir holding `from`'s tree, each file a hard link.
pub fn link_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type()?.is_dir() {
            link_tree(&source, &target)?;
        } else {
            fs::hard_link(&source, &target).with_context(|| {
                format!(
                    "hard link {} to {} (the data root's filesystem must have them)",
                    target.display(),
                    source.display()
                )
            })?;
        }
    }
    Ok(())
}

/// The view of `packages`, made anew. Before any process starts.
pub fn rebuild(data_root: &Path, packages: &[String]) -> Result<()> {
    remove(&code_view_dir(data_root))?;
    fs::create_dir_all(shown(data_root))?;
    for package in packages {
        link_tree(
            &package_dir(data_root, package, Item::Apk),
            &shown(data_root).join(package),
        )?;
    }
    Ok(())
}

/// Links `package`'s new code, still at `code`, beside the view. Before the commit point: a failure refuses the install.
pub fn prepare(data_root: &Path, package: &str, code: &Path) -> Result<()> {
    let staged = staged(data_root, package);
    remove(&staged)?;
    link_tree(code, &staged)
}

/// Shows what [`prepare`] linked, in one syscall. Open files of the old code stay readable, as on a device.
pub fn publish(data_root: &Path, package: &str) -> Result<()> {
    let staged = staged(data_root, package);
    if code_swap::replace(&staged, &shown(data_root).join(package))? {
        remove(&staged)?;
    }
    Ok(())
}

/// Shows `oat`, `package`'s new compiled files, in place of the view's `oat/`, in one syscall.
pub fn replace_oat(data_root: &Path, package: &str, oat: &Path) -> Result<()> {
    let staged = staged(data_root, package);
    remove(&staged)?;
    link_tree(oat, &staged)?;
    if code_swap::replace(&staged, &shown(data_root).join(package).join("oat"))? {
        remove(&staged)?;
    }
    Ok(())
}

/// `package`'s code is gone (`RemoveCode`).
pub fn withdraw(data_root: &Path, package: &str) -> Result<()> {
    remove(&shown(data_root).join(package))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// A data root holding package `p.q` with a base APK and a library; the test removes it.
    fn data_root(test: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("atld-code-view-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        put(&root.join("apps/p.q/apk/base.apk"), "one");
        put(&root.join("apps/p.q/apk/lib/x86_64/liba.so"), "lib");
        put(&root.join("apps/p.q/data/secret"), "data");
        root
    }

    fn put(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
        fs::write(path, text).expect("a file");
    }

    fn read(path: PathBuf) -> Option<String> {
        fs::read_to_string(path).ok()
    }

    #[test]
    fn rebuild_links_the_code_and_only_it() {
        let root = data_root("rebuild");
        // a killed run's leftovers
        put(&shown(&root).join("gone.app/base.apk"), "old");
        put(&staged(&root, "p.q").join("base.apk"), "half");
        rebuild(&root, &["p.q".to_owned()]).expect("the view");
        let inode = |p: PathBuf| fs::metadata(p).expect("a file").ino();
        assert_eq!(
            inode(shown(&root).join("p.q/base.apk")),
            inode(root.join("apps/p.q/apk/base.apk"))
        );
        assert_eq!(
            read(shown(&root).join("p.q/lib/x86_64/liba.so")).as_deref(),
            Some("lib")
        );
        assert!(
            !shown(&root).join("p.q/data").exists() && !shown(&root).join("p.q/secret").exists()
        );
        assert!(!shown(&root).join("gone.app").exists());
        assert!(!staged(&root, "p.q").exists());
        fs::remove_dir_all(&root).expect("cleanup");
    }

    /// The bound dir's inode survives an install, an update and a removal: a bind made before shows each.
    #[test]
    fn publish_and_withdraw_keep_the_bound_dir() {
        let root = data_root("publish");
        rebuild(&root, &["p.q".to_owned()]).expect("the view");
        let bound = fs::File::open(shown(&root)).expect("the bound dir");
        let old = fs::File::open(shown(&root).join("p.q/base.apk")).expect("the old code");
        for (package, text) in [("p.q", "two"), ("new.app", "first")] {
            let code = root.join("stage").join(package);
            put(&code.join("base.apk"), text);
            prepare(&root, package, &code).expect("the links");
            publish(&root, package).expect("the swap");
            assert_eq!(
                read(shown(&root).join(package).join("base.apk")).as_deref(),
                Some(text)
            );
            assert!(!staged(&root, package).exists());
        }
        assert!(!shown(&root).join("p.q/lib").exists(), "no old file stays");
        assert_eq!(std::io::read_to_string(old).expect("the old file"), "one");
        withdraw(&root, "p.q").expect("the removal");
        assert!(!shown(&root).join("p.q").exists());
        assert_eq!(
            bound.metadata().expect("bound").ino(),
            fs::metadata(shown(&root)).expect("shown").ino()
        );
        fs::remove_dir_all(&root).expect("cleanup");
    }
}
