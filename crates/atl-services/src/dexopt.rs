// SPDX-License-Identifier: AGPL-3.0-or-later
//! What the install compile needs that only the parse and the package tables know (AOSP ArtManagerLocal's inputs): which APKs, each one's class loader context (libartservice PrimaryDexUtils), the filter's limit and the shared libraries the contexts name. atld runs the compile (control `Dexopt`).

use atl_services_types::dexopt::{Plan, PlanApk};
use atl_services_types::packages::LibraryNode;

use crate::packages::{PackageRecord, Packages};

/// ApplicationInfo.java: FLAG_HAS_CODE, FLAG_DEBUGGABLE, FLAG_VM_SAFE_MODE, PRIVATE_FLAG_ISOLATED_SPLIT_LOADING, PRIVATE_FLAG_USE_EMBEDDED_DEX.
const FLAG_HAS_CODE: i32 = 1 << 2;
const FLAG_DEBUGGABLE: i32 = 1 << 1;
const FLAG_VM_SAFE_MODE: i32 = 1 << 14;
const PRIVATE_FLAG_ISOLATED_SPLIT_LOADING: i32 = 1 << 15;
const PRIVATE_FLAG_USE_EMBEDDED_DEX: i32 = 1 << 25;

/// One APK of the package as the context computation sees it, base first then the splits in the parse's order.
struct Apk<'a> {
    name: String,
    loader: Option<&'a str>,
    /// the split it depends on (index into the list), isolated loading only
    parent: Option<usize>,
}

/// The plan for `record` (not yet published) against `packages`' libraries, compiled for `isa`, the host's: a translated app's too (AOSP Utils.getTranslatedIsa). None: nothing to compile (no code), or a context cannot be written (an unknown class loader name, which AOSP refuses).
pub fn plan(record: &PackageRecord, packages: &Packages, isa: &str) -> Option<Plan> {
    let app = record.app();
    let splits = app.split_names.as_deref().unwrap_or_default();
    if app.flags & FLAG_HAS_CODE == 0 && splits.is_empty() {
        return None;
    }
    let isolated =
        app.private_flags & PRIVATE_FLAG_ISOLATED_SPLIT_LOADING != 0 && !splits.is_empty();
    let split_loaders = app.split_class_loader_names.as_deref().unwrap_or_default();
    let mut apks = vec![Apk {
        name: "base.apk".to_owned(),
        loader: app.class_loader_name.as_deref(),
        parent: None,
    }];
    for (i, split) in splits.iter().enumerate() {
        apks.push(Apk {
            name: format!("split_{}.apk", split.as_deref()?),
            loader: split_loaders.get(i).and_then(Option::as_deref),
            // PackageImpl.getSplits: the dependency indexes count the base as 0; the first is the parent split, -1 none
            parent: app
                .split_dependencies
                .iter()
                .find(|(key, _)| usize::try_from(*key).is_ok_and(|k| k == i + 1))
                .and_then(|(_, deps)| deps.first())
                .and_then(|&d| usize::try_from(d).ok()),
        });
    }
    let libraries = packages.used_libraries(record);
    let shared = shared_libraries(&libraries);
    let contexts = contexts(&apks, isolated, shared.as_deref())?;
    let mut paths = Vec::new();
    library_paths(&libraries, &mut paths);
    let debuggable = app.flags & FLAG_DEBUGGABLE != 0;
    Some(Plan {
        isa: isa.to_owned(),
        target_sdk: app.target_sdk_version,
        debuggable,
        verify_only: debuggable
            || app.flags & FLAG_VM_SAFE_MODE != 0
            || app.private_flags & PRIVATE_FLAG_USE_EMBEDDED_DEX != 0,
        apks: apks
            .into_iter()
            .zip(contexts)
            .map(|(a, context)| PlanApk {
                name: a.name,
                context,
            })
            .collect(),
        libraries: paths,
    })
}

/// computeClassLoaderContexts / computeClassLoaderContextsIsolated.
fn contexts(apks: &[Apk<'_>], isolated: bool, shared: Option<&str>) -> Option<Vec<String>> {
    let shared = shared.unwrap_or_default();
    if isolated {
        return apks
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let parent = parent_context(apks, i, shared, 0)?;
                let own = if i == 0 { shared } else { "" };
                Some(encode(loader(a.loader)?, "", own, &parent))
            })
            .collect();
    }
    let base = loader(apks.first()?.loader)?;
    let mut before: Vec<&str> = Vec::new();
    Some(
        apks.iter()
            .map(|a| {
                let context = encode(base, &before.join(":"), shared, "");
                before.push(&a.name);
                context
            })
            .collect(),
    )
}

/// The context of `apks[i]`'s parent chain, empty without one. `depth` bounds a manifest's dependency cycle (the parser refuses one).
fn parent_context(apks: &[Apk<'_>], i: usize, shared: &str, depth: usize) -> Option<String> {
    let Some(p) = apks[i].parent else {
        return Some(String::new());
    };
    let parent = apks.get(p).filter(|_| depth < apks.len())?;
    let above = parent_context(apks, p, shared, depth + 1)?;
    let own = if p == 0 { shared } else { "" };
    Some(encode(loader(parent.loader)?, &parent.name, own, &above))
}

/// encodeClassLoaderName.
fn loader(name: Option<&str>) -> Option<&'static str> {
    match name {
        None | Some("dalvik.system.PathClassLoader" | "dalvik.system.DexClassLoader") => {
            Some("PCL")
        }
        Some("dalvik.system.DelegateLastClassLoader") => Some("DLC"),
        Some(_) => None,
    }
}

/// encodeClassLoader: `CLN[classpath]{shared-libraries};parent-context`.
fn encode(loader: &str, classpath: &str, shared: &str, parent: &str) -> String {
    let mut text = format!("{loader}[{classpath}]{shared}");
    if !parent.is_empty() {
        text.push(';');
        text.push_str(parent);
    }
    text
}

/// encodeSharedLibraries: None for no library; native ones are left out of the list.
fn shared_libraries(libraries: &[LibraryNode]) -> Option<String> {
    if libraries.is_empty() {
        return None;
    }
    let each: Vec<String> = libraries
        .iter()
        .filter(|l| !l.native)
        .map(|l| {
            let deps = shared_libraries(&l.dependencies).unwrap_or_default();
            encode("PCL", &l.file, &deps, "")
        })
        .collect();
    Some(format!("{{{}}}", each.join("#")))
}

fn library_paths(libraries: &[LibraryNode], out: &mut Vec<String>) {
    for l in libraries.iter().filter(|l| !l.native) {
        if !out.contains(&l.file) {
            out.push(l.file.clone());
        }
        library_paths(&l.dependencies, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apk(name: &str, parent: Option<usize>) -> Apk<'static> {
        Apk {
            name: name.to_owned(),
            loader: None,
            parent,
        }
    }

    fn library(file: &str, native: bool, dependencies: Vec<LibraryNode>) -> LibraryNode {
        LibraryNode {
            name: file.to_owned(),
            file: file.to_owned(),
            native,
            dependencies,
        }
    }

    /// The three forms of PrimaryDexUtils' javadoc: every split sees the APKs before it, shared libraries stay on the base loader.
    #[test]
    fn a_split_sees_the_apks_before_it() {
        let apks = [
            apk("base.apk", None),
            apk("split_a.apk", None),
            apk("split_b.apk", None),
        ];
        let libs = [
            library(
                "/l/a.jar",
                false,
                vec![library("/l/dep.jar", false, vec![])],
            ),
            library("libn.so", true, vec![]),
        ];
        let shared = shared_libraries(&libs).unwrap();
        assert_eq!(shared, "{PCL[/l/a.jar]{PCL[/l/dep.jar]}}");
        assert_eq!(
            contexts(&apks, false, Some(&shared)).unwrap(),
            [
                format!("PCL[]{shared}"),
                format!("PCL[base.apk]{shared}"),
                format!("PCL[base.apk:split_a.apk]{shared}"),
            ]
        );
        let mut paths = Vec::new();
        library_paths(&libs, &mut paths);
        assert_eq!(paths, ["/l/a.jar", "/l/dep.jar"]);
    }

    /// Isolated splits follow their parents; a split without one has an empty chain.
    #[test]
    fn an_isolated_split_follows_its_parent_chain() {
        let apks = [
            apk("base.apk", None),
            apk("split_a.apk", Some(0)),
            apk("split_b.apk", Some(1)),
            apk("split_c.apk", None),
        ];
        assert_eq!(
            contexts(&apks, true, Some("{PCL[/l/a.jar]}")).unwrap(),
            [
                "PCL[]{PCL[/l/a.jar]}",
                "PCL[];PCL[base.apk]{PCL[/l/a.jar]}",
                "PCL[];PCL[split_a.apk];PCL[base.apk]{PCL[/l/a.jar]}",
                "PCL[]",
            ]
        );
    }

    #[test]
    fn an_unknown_class_loader_gives_no_context() {
        let apks = [Apk {
            loader: Some("x.Y"),
            ..apk("base.apk", None)
        }];
        assert_eq!(contexts(&apks, false, None), None);
    }
}
