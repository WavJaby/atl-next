// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where ATL keeps a user's persistent state, as a native Linux program does: the XDG Base Directory spec's data home (`$XDG_DATA_HOME`, else `$HOME/.local/share`), under `atl/`.
//! What can be made again goes to its cache home (`$XDG_CACHE_HOME`, else `$HOME/.cache`), under `atl/` too.
//! The spec ignores a relative `XDG_DATA_HOME` ("all paths ... must be absolute"), so a relative or empty value falls back to `HOME`; a relative or empty `HOME` gives no dir.

use std::ffi::OsString;
use std::path::PathBuf;

/// The default data root (atld `--data-root`): `<data home>/atl`, one per user, kept across runs. `None` when neither variable names an absolute dir.
pub fn user_data_root() -> Option<PathBuf> {
    Some(user_data_home()?.join("atl"))
}

/// The XDG data home (`$XDG_DATA_HOME`, else `$HOME/.local/share`): where the desktop looks for `applications/` and `icons/`.
pub fn user_data_home() -> Option<PathBuf> {
    data_home_in(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

/// ATL's cache dir (`<cache home>/atl`, see [`user_cache_home`]), same absolute-path rule: deleting it loses only time.
pub fn user_cache_root() -> Option<PathBuf> {
    Some(user_cache_home()?.join("atl"))
}

/// The XDG cache home (`$XDG_CACHE_HOME`, else `$HOME/.cache`): where the desktop's caches live (fontconfig's, Mesa's); `None` when neither names an absolute dir.
pub fn user_cache_home() -> Option<PathBuf> {
    cache_home_in(std::env::var_os("XDG_CACHE_HOME"), std::env::var_os("HOME"))
}

/// [`user_cache_home`] for the values `xdg_cache_home` and `home`.
fn cache_home_in(xdg_cache_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    absolute(xdg_cache_home).or_else(|| absolute(home).map(|h| h.join(".cache")))
}

/// ATL's config dir (`<config home>/atl`; config home = `$XDG_CONFIG_HOME`, else `$HOME/.config`), same absolute-path rule.
pub fn user_config_dir() -> Option<PathBuf> {
    let absolute = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    let home = absolute(std::env::var_os("XDG_CONFIG_HOME"))
        .or_else(|| absolute(std::env::var_os("HOME")).map(|h| h.join(".config")))?;
    Some(home.join("atl"))
}

/// [`user_data_home`] for the values `xdg_data_home` and `home`.
fn data_home_in(xdg_data_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    absolute(xdg_data_home).or_else(|| absolute(home).map(|h| h.join(".local/share")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(xdg: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
        data_home_in(xdg.map(OsString::from), home.map(OsString::from)).map(|h| h.join("atl"))
    }

    /// XDG spec: an absolute XDG_DATA_HOME wins; else $HOME/.local/share.
    #[test]
    fn data_home_then_home() {
        assert_eq!(
            root(Some("/x/data"), Some("/home/u")),
            Some(PathBuf::from("/x/data/atl"))
        );
        assert_eq!(
            root(None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.local/share/atl"))
        );
    }

    /// XDG spec: an absolute XDG_CACHE_HOME wins; a relative one is ignored; else $HOME/.cache; neither: none.
    #[test]
    fn cache_home_then_home() {
        let root = |xdg: Option<&str>, home: Option<&str>| {
            cache_home_in(xdg.map(OsString::from), home.map(OsString::from)).map(|c| c.join("atl"))
        };
        let want = |p: &str| Some(PathBuf::from(p));
        assert_eq!(root(Some("/x/c"), Some("/home/u")), want("/x/c/atl"));
        assert_eq!(
            root(Some("rel"), Some("/home/u")),
            want("/home/u/.cache/atl")
        );
        assert_eq!(root(None, Some("/home/u")), want("/home/u/.cache/atl"));
        assert_eq!(root(None, None), None);
    }

    /// Relative or empty values are not dirs per the spec: fall back, or none.
    #[test]
    fn relative_or_empty_is_ignored() {
        assert_eq!(
            root(Some("rel"), Some("/home/u")),
            Some(PathBuf::from("/home/u/.local/share/atl"))
        );
        assert_eq!(
            root(Some(""), Some("/home/u")),
            Some(PathBuf::from("/home/u/.local/share/atl"))
        );
        assert_eq!(root(None, Some("")), None);
        assert_eq!(root(None, None), None);
    }

    /// `XDG_DATA_HOME` naming a temp dir (passed in, not set in the process): the root is that dir's `atl`, whatever `HOME` says.
    #[test]
    fn temp_data_home_names_the_root() {
        let xdg = std::env::temp_dir().join("atl-data-home-test");
        assert_eq!(
            data_home_in(
                Some(xdg.clone().into_os_string()),
                Some(OsString::from("/home/u"))
            )
            .map(|h| h.join("atl")),
            Some(xdg.join("atl"))
        );
    }
}
