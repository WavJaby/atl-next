// SPDX-License-Identifier: AGPL-3.0-or-later
//! Step `tables` of `xtask check`: `atl_platform_host_api::APP_CATEGORIES` and `FLAG_IS_GAME` (the launcher entries' category source) equal `ApplicationInfo.CATEGORY_*` / `FLAG_IS_GAME` at the pin, by name and value, and the set of `CATEGORY_*` constants (but CATEGORY_UNDEFINED) is exactly ours.
//! The pinned Java is read with `git show` at the commit `sources.toml` pins, never the working tree; parsing is textual (`public static final int NAME = <int>;`, comments stripped), like `app_ops_table`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use atl_platform_host_api::{APP_CATEGORIES, FLAG_IS_GAME};

use crate::git::git_raw;
use crate::sources::Aosp;

const PROJECT: &str = "frameworks/base";
const FILE: &str = "core/java/android/content/pm/ApplicationInfo.java";

/// Step `tables`: our category rows and flag against the pinned file; the count of categories checked.
pub fn check(aosp: &Aosp, repo_of: &dyn Fn(&str) -> PathBuf) -> Result<usize> {
    let commit = aosp
        .projects
        .get(PROJECT)
        .with_context(|| format!("{PROJECT}: no [aosp.projects] row"))?;
    let at = format!("{PROJECT}@{commit}:{FILE}");
    let text = git_raw(&repo_of(PROJECT), &["show", &format!("{commit}:{FILE}")])
        .with_context(|| at.clone())?;
    let ints = int_constants(&text);
    let mut errors = Vec::new();
    for (_, name, value) in APP_CATEGORIES {
        match ints.get(name) {
            Some(v) if *v == i64::from(value) => {}
            Some(v) => errors.push(format!("{name}: {value} in APP_CATEGORIES, {v} at the pin")),
            None => errors.push(format!("{name}: not an int constant at the pin")),
        }
    }
    match ints.get("FLAG_IS_GAME") {
        Some(v) if *v == i64::from(FLAG_IS_GAME) => {}
        other => errors.push(format!(
            "FLAG_IS_GAME: {FLAG_IS_GAME} in the api crate, {other:?} at the pin"
        )),
    }
    for name in ints.keys().filter(|n| n.starts_with("CATEGORY_")) {
        if name != "CATEGORY_UNDEFINED" && !APP_CATEGORIES.iter().any(|(_, n, _)| n == name) {
            errors.push(format!(
                "{name}: a category at the pin that APP_CATEGORIES lacks"
            ));
        }
    }
    if !errors.is_empty() {
        bail!("{at}:\n  {}", errors.join("\n  "));
    }
    Ok(APP_CATEGORIES.len())
}

/// `public static final int NAME = <literal>;` per line (comments stripped), the literal an integer or `a<<b`.
fn int_constants(java: &str) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    for line in java.lines() {
        let line = line.split("//").next().unwrap_or("").trim();
        let Some(rest) = line.strip_prefix("public static final int ") else {
            continue;
        };
        let Some((name, value)) = rest.trim_end_matches(';').split_once('=') else {
            continue;
        };
        let value = value.trim();
        let parsed = match value.split_once("<<") {
            Some((a, b)) => a
                .trim()
                .parse::<i64>()
                .ok()
                .zip(b.trim().parse::<u32>().ok())
                .and_then(|(a, b)| a.checked_shl(b)),
            None => value.parse().ok(),
        };
        if let Some(v) = parsed {
            out.insert(name.trim().to_owned(), v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_plain_and_shifted_int_constants() {
        let java = "    public static final int CATEGORY_UNDEFINED = -1;\n    public static final int CATEGORY_GAME = 0;\n    public static final int FLAG_IS_GAME = 1<<25; // old\n    public static final String X = \"1\";\n    public static final int NOT = SOME_CONSTANT;\n";
        let m = int_constants(java);
        assert_eq!(m.get("CATEGORY_UNDEFINED"), Some(&-1));
        assert_eq!(m.get("CATEGORY_GAME"), Some(&0));
        assert_eq!(m.get("FLAG_IS_GAME"), Some(&(1 << 25)));
        assert_eq!(m.len(), 3);
    }
}
