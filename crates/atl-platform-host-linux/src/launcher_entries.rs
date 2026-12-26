// SPDX-License-Identifier: AGPL-3.0-or-later
//! The freedesktop launcher entries of an app (Desktop Entry spec 1.4, Icon Theme spec): `<data home>/applications/<file id>.desktop` and `<data home>/icons/hicolor/256x256/apps/<file id>.png` per launcher activity.
//! The ONE writer of those files (plan desktop-entry-install O1): the entry text, the key escaping, the locale and category maps, the atomic file writes. File id of entry 0 = the app id (`atl.<package>`), of entry n = `<app id>.<n>`.
//! Per root a record of the writer's inputs, `<root>/desktop/<package>.toml` (the [`LauncherApp`] without icon bytes), lets a setting change re-render without the caller; an entry carries `X-ATL-DataRoot` / `X-ATL-Package` / `X-ATL-Stamp`, which tell a root's files from another root's and from foreign ones.
//! Order on disk: write = icons, record, entries; remove = entries, icons, record. Every file is written to a temp name in its directory and renamed, so a reader never sees half a file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use atl_platform_host_api::{
    AppCategory, LauncherApp, LauncherEntries, LauncherError, LauncherPrefs,
};

use crate::data_dir::user_data_home;

/// Why a file could not be written, kept as text in the trait's [`LauncherError`].
#[derive(Debug, thiserror::Error)]
enum DesktopError {
    #[error("package name or app id {0:?} is not a name of [A-Za-z0-9_.]")]
    Name(String),
    #[error("{field} contains a control character: {value:?}")]
    Control { field: &'static str, value: String },
    #[error("path {0:?} is not an absolute UTF-8 path")]
    Path(PathBuf),
    #[error("{0} belongs to another data root or app ({1}); refusing to overwrite it")]
    Foreign(PathBuf, String),
    #[error("{op} {path}: {source}")]
    Io {
        op: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

impl From<DesktopError> for LauncherError {
    fn from(e: DesktopError) -> Self {
        LauncherError(e.to_string())
    }
}

type Result<T> = std::result::Result<T, DesktopError>;

fn io<T>(op: &'static str, path: &Path, r: std::io::Result<T>) -> Result<T> {
    r.map_err(|source| DesktopError::Io {
        op,
        path: path.to_owned(),
        source,
    })
}

/// The user's applications and icons, under a data home (`$XDG_DATA_HOME`, tests and portable installs: any dir).
pub struct FdoLauncherEntries {
    data_home: PathBuf,
}

impl FdoLauncherEntries {
    /// Entries under `data_home`.
    pub fn new(data_home: PathBuf) -> Self {
        Self { data_home }
    }

    /// Entries under the user's XDG data home; `None` where the environment names none.
    pub fn user() -> Option<Self> {
        user_data_home().map(Self::new)
    }

    fn entry_path(&self, file_id: &str) -> PathBuf {
        self.data_home
            .join("applications")
            .join(format!("{file_id}.desktop"))
    }

    fn icon_path(&self, file_id: &str) -> PathBuf {
        self.data_home
            .join("icons/hicolor/256x256/apps")
            .join(format!("{file_id}.png"))
    }
}

fn record_path(root: &Path, package: &str) -> PathBuf {
    root.join("desktop").join(format!("{package}.toml"))
}

/// Package names and app ids become file names: `[A-Za-z0-9_.]`, not empty.
fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
    {
        return Err(DesktopError::Name(name.to_owned()));
    }
    Ok(())
}

fn file_id(app_id: &str, index: usize) -> String {
    if index == 0 {
        app_id.to_owned()
    } else {
        format!("{app_id}.{index}")
    }
}

fn utf8_path(p: &Path) -> Result<&str> {
    p.to_str()
        .filter(|_| p.is_absolute())
        .ok_or_else(|| DesktopError::Path(p.to_owned()))
}

/// The menu categories of an Android category (AOSP `ApplicationInfo.CATEGORY_*`). Names are registered categories of the Desktop Menu Specification appendix A; an Additional one comes with a Main one it relates to, and Audio / Video with AudioVideo (spec notes).
/// Maps has no Main counterpart: the spec relates it to Education, Science or Utility.
fn menu_categories(c: AppCategory) -> &'static str {
    match c {
        AppCategory::Game => "Game;",
        AppCategory::Audio => "AudioVideo;Audio;",
        AppCategory::Video => "AudioVideo;Video;",
        AppCategory::Image => "Graphics;",
        AppCategory::Social => "Network;InstantMessaging;",
        AppCategory::News => "Network;News;",
        AppCategory::Maps => "Education;Maps;",
        AppCategory::Productivity => "Office;",
        AppCategory::Accessibility => "Utility;Accessibility;",
    }
}

/// A BCP-47 tag as the POSIX locale name a desktop matches `Name[...]` against (`lang_COUNTRY@MODIFIER`, Desktop Entry spec "Localized values for keys"): `zh-TW` -> `zh_TW`, `sr-Latn` -> `sr@latin`, `sr-Latn-RS` -> `sr_RS@latin`, `ca-ES-valencia` -> `ca_ES@valencia`.
/// `None` where POSIX has no name: a script with no modifier form and no region (`zh-Hant`), a UN M.49 region (`es-419`), extensions, private use, `und`.
pub fn posix_locale(tag: &str) -> Option<String> {
    /// BCP-47 script -> glibc locale modifier (`sr_RS@latin`, `uz_UZ@cyrillic`, `ks_IN@devanagari` are glibc's own names).
    fn script_modifier(script: &str) -> Option<&'static str> {
        match script {
            "Latn" => Some("latin"),
            "Cyrl" => Some("cyrillic"),
            "Deva" => Some("devanagari"),
            _ => None,
        }
    }
    let mut parts = tag.split('-');
    let lang = parts.next()?;
    let alpha = |s: &str| s.bytes().all(|b| b.is_ascii_alphabetic());
    if !(2..=3).contains(&lang.len()) || !alpha(lang) || lang.eq_ignore_ascii_case("und") {
        return None;
    }
    let (mut script, mut region, mut variant) = (None, None, None);
    for sub in parts {
        let n = sub.len();
        if n == 4 && alpha(sub) && script.is_none() && region.is_none() && variant.is_none() {
            script = Some(sub);
        } else if ((n == 2 && alpha(sub)) || (n == 3 && sub.bytes().all(|b| b.is_ascii_digit())))
            && region.is_none()
            && variant.is_none()
        {
            region = Some(sub);
        } else if (5..=8).contains(&n)
            && sub.bytes().all(|b| b.is_ascii_alphanumeric())
            && variant.is_none()
        {
            variant = Some(sub);
        } else {
            return None;
        }
    }
    if region.is_some_and(|r| r.len() == 3) {
        return None;
    }
    let script = script.map(|s| {
        let mut c = s.chars();
        c.next()
            .map(|f| f.to_ascii_uppercase().to_string() + &c.as_str().to_ascii_lowercase())
            .unwrap_or_default()
    });
    let modifier = variant.map(str::to_ascii_lowercase).or_else(|| {
        script
            .as_deref()
            .and_then(script_modifier)
            .map(str::to_owned)
    });
    if script.is_some() && modifier.is_none() && region.is_none() {
        return None;
    }
    let mut out = lang.to_ascii_lowercase();
    if let Some(r) = region {
        out += "_";
        out += &r.to_ascii_uppercase();
    }
    if let Some(m) = modifier {
        out += "@";
        out += &m;
    }
    Some(out)
}

/// The `Name[locale]` rows of `labels`: tags with a POSIX form, labels that differ from the default, one per POSIX name (the tag with more subtags wins, ties go to the first in tag order).
fn localized_names(default: &str, labels: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut best: BTreeMap<String, (usize, &String)> = BTreeMap::new();
    for (tag, label) in labels {
        let Some(key) = posix_locale(tag) else {
            continue;
        };
        if label == default {
            continue;
        }
        let specificity = tag.split('-').count();
        match best.get(&key) {
            Some((s, _)) if *s >= specificity => {}
            _ => {
                best.insert(key, (specificity, label));
            }
        }
    }
    best.into_iter().map(|(k, (_, v))| (k, v.clone())).collect()
}

/// The entry's text for activity `index` of `app` in `root`. `Exec` runs the client without a GPU choice: for a discrete app the desktop applies the offload env itself on `PrefersNonDefaultGPU=true`.
fn desktop_entry(
    app: &LauncherApp,
    index: usize,
    root: &Path,
    prefs: LauncherPrefs,
) -> Result<String> {
    let entry = &app.entries[index];
    let id = file_id(&app.app_id, index);
    let atl = utf8_path(&app.atl)?;
    let root_text = utf8_path(root)?;
    let target = if index == 0 {
        app.package.clone()
    } else {
        format!("{}/{}", app.package, entry.activity)
    };
    let exec = [atl, "run", "--data-root", root_text, &target]
        .iter()
        .map(|a| exec_arg(a))
        .collect::<Result<Vec<_>>>()?
        .join(" ");
    let mut out = String::from("[Desktop Entry]\nType=Application\nVersion=1.4\n");
    out += &format!("Name={}\n", string_value("Name", &entry.label)?);
    for (locale, label) in localized_names(&entry.label, &entry.labels) {
        out += &format!("Name[{locale}]={}\n", string_value("Name", &label)?);
    }
    out += &format!("Exec={}\n", string_value("Exec", &exec)?);
    out += &format!("TryExec={}\n", string_value("TryExec", atl)?);
    out += &format!("Icon={id}\n");
    out += &format!("StartupWMClass={}\n", string_value("app id", &app.app_id)?);
    if let Some(c) = app.category {
        out += &format!("Categories={}\n", menu_categories(c));
    }
    if prefs.discrete_gpu {
        out += "PrefersNonDefaultGPU=true\n";
    }
    out += &format!(
        "X-ATL-DataRoot={}\n",
        string_value("X-ATL-DataRoot", root_text)?
    );
    out += &format!(
        "X-ATL-Package={}\n",
        string_value("X-ATL-Package", &app.package)?
    );
    out += &format!("X-ATL-Stamp={}\n", string_value("X-ATL-Stamp", &app.stamp)?);
    Ok(out)
}

/// ATL's own entries: (file id, name, the client's command, a theme icon of the Icon Naming Spec). No app id can collide: a package name has at least two parts (`atl.<a>.<b>`).
const ATL_ENTRIES: [(&str, &str, &str, &str); 2] = [
    ("atl.start", "ATL (background)", "start", "system-run"),
    ("atl.stop", "Stop ATL", "stop", "process-stop"),
];

/// The entry's text of one of [`ATL_ENTRIES`]. No `X-ATL-Package`, so [`LauncherEntries::retain`] leaves it alone; no window follows, so no startup notification.
fn atl_entry(name: &str, command: &str, icon: &str, atl: &Path, root: &Path) -> Result<String> {
    let atl = utf8_path(atl)?;
    let root_text = utf8_path(root)?;
    let exec = [atl, command, "--data-root", root_text]
        .iter()
        .map(|a| exec_arg(a))
        .collect::<Result<Vec<_>>>()?
        .join(" ");
    let mut out = String::from("[Desktop Entry]\nType=Application\nVersion=1.4\n");
    out += &format!("Name={}\n", string_value("Name", name)?);
    out += &format!("Exec={}\n", string_value("Exec", &exec)?);
    out += &format!("TryExec={}\n", string_value("TryExec", atl)?);
    out += &format!("Icon={icon}\n");
    out += "StartupNotify=false\n";
    out += &format!(
        "X-ATL-DataRoot={}\n",
        string_value("X-ATL-DataRoot", root_text)?
    );
    Ok(out)
}

/// Spec "Possible value types", string: `\s \n \t \r \\` escapes; other control characters are not representable.
fn string_value(field: &'static str, value: &str) -> Result<String> {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out += "\\\\",
            '\n' => out += "\\n",
            '\t' => out += "\\t",
            '\r' => out += "\\r",
            c if c.is_control() => {
                return Err(DesktopError::Control {
                    field,
                    value: value.to_owned(),
                });
            }
            c => out.push(c),
        }
    }
    if out.starts_with(' ') {
        out.replace_range(0..1, "\\s");
    }
    Ok(out)
}

/// Spec "The Exec key": an argument with a reserved character is double-quoted, `" ` $ \` escaped by backslash inside; `%` is a field code prefix, so a literal one is `%%`.
fn exec_arg(arg: &str) -> Result<String> {
    const RESERVED: &[char] = &[
        ' ', '\t', '\n', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#', '(',
        ')', '`',
    ];
    if arg
        .chars()
        .any(|c| c.is_control() && c != '\t' && c != '\n')
    {
        return Err(DesktopError::Control {
            field: "Exec",
            value: arg.to_owned(),
        });
    }
    let arg = arg.replace('%', "%%");
    if !arg.is_empty() && !arg.contains(RESERVED) {
        return Ok(arg);
    }
    let mut out = String::from("\"");
    for c in arg.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    Ok(out)
}

/// Writes `bytes` to `path` through a temp file in the same directory and a rename, unless `path` already holds them. True: written.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<bool> {
    if std::fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(false);
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    io("creating", dir, std::fs::create_dir_all(dir))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    io("writing", &tmp, std::fs::write(&tmp, bytes))?;
    io("renaming to", path, std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(true)
}

/// True: a file was there and is gone.
fn remove_if_exists(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => io("removing", path, Err(e)),
    }
}

/// The value of `key` in an entry's `[Desktop Entry]` text, as written (escaped).
fn raw_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

impl FdoLauncherEntries {
    /// Does `file_id`'s entry belong to `root`? `Ok(None)`: no such file.
    fn owned(&self, file_id: &str, root: &Path) -> Result<Option<bool>> {
        let path = self.entry_path(file_id);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            // unreadable or not UTF-8: not ours
            Err(_) => return Ok(Some(false)),
        };
        let ours = string_value("X-ATL-DataRoot", utf8_path(root)?)?;
        Ok(Some(
            raw_value(&text, "X-ATL-DataRoot") == Some(ours.as_str()),
        ))
    }

    /// Removes `file_id`'s entry when it is `root`'s (a foreign or other root's file stays).
    fn remove_entry(&self, file_id: &str, root: &Path) -> Result<bool> {
        if self.owned(file_id, root)? == Some(true) {
            return remove_if_exists(&self.entry_path(file_id));
        }
        Ok(false)
    }

    /// `root`'s entries on disk: (file id, package) of every `atl.*.desktop` carrying this root's `X-ATL-DataRoot`.
    fn entries_of(&self, root: &Path) -> Result<Vec<(String, String)>> {
        let dir = self.data_home.join("applications");
        let Ok(read) = std::fs::read_dir(&dir) else {
            return Ok(Vec::new());
        };
        let ours = string_value("X-ATL-DataRoot", utf8_path(root)?)?;
        let mut found = Vec::new();
        for item in read.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            let Some(id) = name
                .strip_suffix(".desktop")
                .filter(|i| i.starts_with("atl."))
            else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(item.path()) else {
                continue;
            };
            if raw_value(&text, "X-ATL-DataRoot") == Some(ours.as_str())
                && let Some(p) = raw_value(&text, "X-ATL-Package")
            {
                found.push((id.to_owned(), p.to_owned()));
            }
        }
        Ok(found)
    }

    fn read_record(&self, root: &Path, package: &str) -> Result<Option<LauncherApp>> {
        let path = record_path(root, package);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return io("reading", &path, Err(e)),
        };
        toml::from_str(&text)
            .map(Some)
            .map_err(|e| DesktopError::Io {
                op: "parsing",
                path,
                source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
            })
    }

    /// Writes (`enabled`) or removes every entry of `app`; true: a file changed.
    fn render(&self, root: &Path, app: &LauncherApp, prefs: LauncherPrefs) -> Result<bool> {
        let mut changed = false;
        for index in 0..app.entries.len() {
            let id = file_id(&app.app_id, index);
            changed |= if prefs.enabled {
                let text = desktop_entry(app, index, root, prefs)?;
                write_atomic(&self.entry_path(&id), text.as_bytes())?
            } else {
                self.remove_entry(&id, root)?
            };
        }
        Ok(changed)
    }

    fn publish_atl_inner(&self, root: &Path, atl: &Path, enabled: bool) -> Result<bool> {
        let mut changed = false;
        for (id, name, command, icon) in ATL_ENTRIES {
            changed |= if !enabled {
                self.remove_entry(id, root)?
            } else if self.owned(id, root)? == Some(false) {
                false
            } else {
                let text = atl_entry(name, command, icon, atl, root)?;
                write_atomic(&self.entry_path(id), text.as_bytes())?
            };
        }
        Ok(changed)
    }

    fn publish_inner(&self, root: &Path, app: &LauncherApp, prefs: LauncherPrefs) -> Result<bool> {
        check_name(&app.package)?;
        check_name(&app.app_id)?;
        utf8_path(&app.atl)?;
        if app.entries.is_empty() {
            return self.remove_inner(root, &app.package);
        }
        // validate every entry's text before the first write
        for index in 0..app.entries.len() {
            desktop_entry(app, index, root, prefs)?;
        }
        for index in 0..app.entries.len() {
            let id = file_id(&app.app_id, index);
            if self.owned(&id, root)? == Some(false) {
                let path = self.entry_path(&id);
                let other = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|t| raw_value(&t, "X-ATL-DataRoot").map(str::to_owned))
                    .unwrap_or_else(|| "no X-ATL-DataRoot".to_owned());
                return Err(DesktopError::Foreign(path, other));
            }
        }
        let mut changed = false;
        for (index, entry) in app.entries.iter().enumerate() {
            if let Some(png) = &entry.icon_png {
                changed |= write_atomic(&self.icon_path(&file_id(&app.app_id, index)), png)?;
            }
        }
        // entries the previous record had beyond the new list
        if let Some(old) = self.read_record(root, &app.package)? {
            for index in app.entries.len()..old.entries.len() {
                let id = file_id(&old.app_id, index);
                changed |= self.remove_entry(&id, root)?;
                changed |= remove_if_exists(&self.icon_path(&id))?;
            }
        }
        let record = toml::to_string(app).map_err(|e| DesktopError::Io {
            op: "encoding the record of",
            path: record_path(root, &app.package),
            source: std::io::Error::other(e),
        })?;
        changed |= write_atomic(&record_path(root, &app.package), record.as_bytes())?;
        changed |= self.render(root, app, prefs)?;
        Ok(changed)
    }

    fn remove_inner(&self, root: &Path, package: &str) -> Result<bool> {
        check_name(package)?;
        let mut ids: Vec<String> = self
            .entries_of(root)?
            .into_iter()
            .filter(|(_, p)| p == package)
            .map(|(id, _)| id)
            .collect();
        if let Some(app) = self.read_record(root, package)? {
            for index in 0..app.entries.len() {
                let id = file_id(&app.app_id, index);
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        let mut changed = false;
        for id in &ids {
            changed |= self.remove_entry(id, root)?;
        }
        for id in &ids {
            changed |= remove_if_exists(&self.icon_path(id))?;
        }
        changed |= remove_if_exists(&record_path(root, package))?;
        Ok(changed)
    }

    fn rendered_inner(&self, root: &Path, stamp: &str) -> Result<bool> {
        let dir = root.join("desktop");
        let read = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return io("reading", &dir, Err(e)),
        };
        for item in read.flatten() {
            let name = item.file_name();
            let Some(package) = name
                .to_string_lossy()
                .strip_suffix(".toml")
                .map(str::to_owned)
            else {
                continue;
            };
            // an unreadable record renders anew and is rewritten
            if let Ok(Some(app)) = self.read_record(root, &package)
                && app.stamp == stamp
            {
                return Ok((0..app.entries.len())
                    .all(|i| self.icon_path(&file_id(&app.app_id, i)).is_file()));
            }
        }
        Ok(false)
    }
}

impl LauncherEntries for FdoLauncherEntries {
    fn publish(
        &self,
        root: &Path,
        app: &LauncherApp,
        prefs: LauncherPrefs,
    ) -> std::result::Result<bool, LauncherError> {
        Ok(self.publish_inner(root, app, prefs)?)
    }

    fn rendered(&self, root: &Path, stamp: &str) -> std::result::Result<bool, LauncherError> {
        Ok(self.rendered_inner(root, stamp)?)
    }

    fn apply(
        &self,
        root: &Path,
        package: &str,
        prefs: LauncherPrefs,
    ) -> std::result::Result<bool, LauncherError> {
        check_name(package)?;
        let Some(app) = self.read_record(root, package)? else {
            return Ok(false);
        };
        self.render(root, &app, prefs)?;
        Ok(true)
    }

    fn remove(&self, root: &Path, package: &str) -> std::result::Result<(), LauncherError> {
        self.remove_inner(root, package)?;
        Ok(())
    }

    fn publish_atl(
        &self,
        root: &Path,
        atl: &Path,
        enabled: bool,
    ) -> std::result::Result<bool, LauncherError> {
        Ok(self.publish_atl_inner(root, atl, enabled)?)
    }

    fn retain(
        &self,
        root: &Path,
        packages: &[String],
    ) -> std::result::Result<Vec<String>, LauncherError> {
        let mut known: Vec<String> = self.entries_of(root)?.into_iter().map(|(_, p)| p).collect();
        if let Ok(read) = std::fs::read_dir(root.join("desktop")) {
            for item in read.flatten() {
                if let Some(p) = item.file_name().to_string_lossy().strip_suffix(".toml") {
                    known.push(p.to_owned());
                }
            }
        }
        known.retain(|p| check_name(p).is_ok());
        known.sort();
        known.dedup();
        let mut removed = Vec::new();
        for package in known.into_iter().filter(|p| !packages.contains(p)) {
            self.remove_inner(root, &package)?;
            removed.push(package);
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests;
