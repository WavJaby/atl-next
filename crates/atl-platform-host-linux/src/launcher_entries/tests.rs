// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use atl_platform_host_api::{APP_CATEGORIES, LauncherEntry};

const ROOT: &str = "/home/u/.local/share/atl";

fn entry(label: &str) -> LauncherEntry {
    LauncherEntry {
        activity: "com.example.game.Main".to_owned(),
        label: label.to_owned(),
        labels: BTreeMap::new(),
        icon_png: Some(b"\x89PNG-test".to_vec()),
    }
}

fn app() -> LauncherApp {
    LauncherApp {
        app_id: "atl.com.example.game".to_owned(),
        package: "com.example.game".to_owned(),
        category: Some(AppCategory::Game),
        stamp: "abc123".to_owned(),
        atl: PathBuf::from("/opt/atl/bin/atl"),
        entries: vec![entry("Example Game")],
    }
}

const ON: LauncherPrefs = LauncherPrefs {
    enabled: true,
    discrete_gpu: false,
};

/// The golden's first line is its SPDX comment (repo rule), not generator output.
fn golden(text: &str) -> &str {
    text.split_once('\n').map(|(_, rest)| rest).unwrap()
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("atl-launcher-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn full_entry_matches_golden() {
    let mut a = app();
    a.entries[0].labels = [
        ("de", "Beispielspiel"),
        ("zh-TW", "範例遊戲"),
        ("sr-Latn", "Primer"),
        // no POSIX name: dropped
        ("zh-Hant", "x"),
        // the default's own text: not repeated
        ("en", "Example Game"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let text = desktop_entry(&a, 0, Path::new(ROOT), ON).unwrap();
    assert_eq!(
        text,
        golden(include_str!("../../testdata/entry-full.desktop"))
    );
}

#[test]
fn discrete_second_entry_matches_golden() {
    let mut a = app();
    a.category = None;
    a.stamp = "s1".to_owned();
    a.atl = PathBuf::from("/opt/atl/run game");
    a.entries = vec![
        entry("First"),
        LauncherEntry {
            activity: "com.example.game.Second".to_owned(),
            ..entry("Second Mode")
        },
    ];
    let prefs = LauncherPrefs {
        enabled: true,
        discrete_gpu: true,
    };
    let text = desktop_entry(&a, 1, Path::new("/srv/a b 100%"), prefs).unwrap();
    assert_eq!(
        text,
        golden(include_str!("../../testdata/entry-discrete.desktop"))
    );
}

#[test]
fn gpu_key_present_iff_discrete() {
    let on = |discrete_gpu| {
        desktop_entry(
            &app(),
            0,
            Path::new(ROOT),
            LauncherPrefs {
                enabled: true,
                discrete_gpu,
            },
        )
        .unwrap()
    };
    assert!(on(true).lines().any(|l| l == "PrefersNonDefaultGPU=true"));
    assert!(!on(false).contains("PrefersNonDefaultGPU"));
}

/// The menu categories per `ApplicationInfo.CATEGORY_*` constant, as the registry reads them (menu-spec appendix A).
#[test]
fn categories_per_aosp_constant() {
    let expected = [
        ("CATEGORY_GAME", "Game;"),
        ("CATEGORY_AUDIO", "AudioVideo;Audio;"),
        ("CATEGORY_VIDEO", "AudioVideo;Video;"),
        ("CATEGORY_IMAGE", "Graphics;"),
        ("CATEGORY_SOCIAL", "Network;InstantMessaging;"),
        ("CATEGORY_NEWS", "Network;News;"),
        ("CATEGORY_MAPS", "Education;Maps;"),
        ("CATEGORY_PRODUCTIVITY", "Office;"),
        ("CATEGORY_ACCESSIBILITY", "Utility;Accessibility;"),
    ];
    assert_eq!(expected.len(), APP_CATEGORIES.len());
    for (category, constant, _) in APP_CATEGORIES {
        let want = expected.iter().find(|(c, _)| *c == constant).unwrap().1;
        let mut a = app();
        a.category = Some(category);
        let text = desktop_entry(&a, 0, Path::new(ROOT), ON).unwrap();
        assert!(
            text.lines().any(|l| l == format!("Categories={want}")),
            "{constant}: {text}"
        );
    }
    let mut a = app();
    a.category = None;
    let text = desktop_entry(&a, 0, Path::new(ROOT), ON).unwrap();
    assert!(!text.contains("Categories"));
}

/// Every category the map writes is registered in the Desktop Menu Specification (fixture: its appendix A tables), an Additional one comes with a Main one it relates to, Audio and Video with AudioVideo.
#[test]
fn categories_are_registered_and_related() {
    let registry = include_str!("../../testdata/menu-spec-categories.txt");
    let rows: Vec<Vec<&str>> = registry
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split('|').map(str::trim).collect())
        .collect();
    let kind_of = |name: &str| rows.iter().find(|r| r[1] == name).map(|r| (r[0], r[2]));
    for (category, constant, _) in APP_CATEGORIES {
        let value = menu_categories(category);
        assert!(value.ends_with(';'), "{constant}");
        let names: Vec<&str> = value.trim_end_matches(';').split(';').collect();
        for name in &names {
            let (kind, related) = kind_of(name)
                .unwrap_or_else(|| panic!("{constant}: {name} is not a registered category"));
            if kind == "Additional" {
                assert!(
                    related.split(" or ").any(|r| names.contains(&r)),
                    "{constant}: {name} needs one of {related}"
                );
            }
        }
        if names.contains(&"Audio") || names.contains(&"Video") {
            assert!(names.contains(&"AudioVideo"), "{constant}");
        }
    }
}

#[test]
fn posix_locale_table() {
    for (tag, posix) in [
        ("en", Some("en")),
        ("zh-TW", Some("zh_TW")),
        ("pt-BR", Some("pt_BR")),
        ("sr-Latn", Some("sr@latin")),
        ("sr-Latn-RS", Some("sr_RS@latin")),
        ("uz-Cyrl-UZ", Some("uz_UZ@cyrillic")),
        ("ks-Deva-IN", Some("ks_IN@devanagari")),
        ("ca-ES-valencia", Some("ca_ES@valencia")),
        // a script with no POSIX form: the region names the locale, else none
        ("zh-Hans-CN", Some("zh_CN")),
        ("zh-Hant", None),
        // M.49 region, extension, private use, undetermined, malformed
        ("es-419", None),
        ("en-u-ca-buddhist", None),
        ("en-x-private", None),
        ("und", None),
        ("", None),
        ("e", None),
    ] {
        assert_eq!(posix_locale(tag).as_deref(), posix, "{tag}");
    }
}

/// The names the map produces for real tags exist as locales of glibc (fixture: Debian 13's `i18n/SUPPORTED`), and the modifier of each script is one glibc uses.
#[test]
fn posix_locales_exist_in_glibc() {
    let glibc: Vec<&str> = include_str!("../../testdata/glibc-locales.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .collect();
    for tag in [
        "zh-TW",
        "pt-BR",
        "sr-Latn-RS",
        "uz-Cyrl-UZ",
        "ks-Deva-IN",
        "sd-Deva-IN",
        "ca-ES-valencia",
        "zh-Hans-CN",
        "de-DE",
    ] {
        let posix = posix_locale(tag).unwrap();
        assert!(glibc.contains(&posix.as_str()), "{tag} -> {posix}");
    }
    for script in ["Latn", "Cyrl", "Deva"] {
        let modifier = posix_locale(&format!("sr-{script}")).unwrap();
        let modifier = modifier.split_once('@').unwrap().1;
        assert!(
            glibc
                .iter()
                .any(|l| l.split_once('@').is_some_and(|(_, m)| m == modifier)),
            "{script} -> @{modifier}"
        );
    }
}

#[test]
fn two_tags_one_posix_name_keep_the_more_specific() {
    let labels = |v: &[(&str, &str)]| -> BTreeMap<String, String> {
        v.iter()
            .map(|(k, x)| ((*k).to_owned(), (*x).to_owned()))
            .collect()
    };
    // zh-Hans-CN and zh-CN both name zh_CN
    let names = localized_names(
        "d",
        &labels(&[("zh-CN", "short"), ("zh-Hans-CN", "long"), ("en", "d")]),
    );
    assert_eq!(names.get("zh_CN").map(String::as_str), Some("long"));
    assert_eq!(names.len(), 1);
}

#[test]
fn exec_quoting_follows_the_spec() {
    assert_eq!(exec_arg("plain").unwrap(), "plain");
    assert_eq!(exec_arg("a b").unwrap(), "\"a b\"");
    assert_eq!(exec_arg("$x\"`\\").unwrap(), "\"\\$x\\\"\\`\\\\\"");
    assert_eq!(exec_arg("50%").unwrap(), "50%%");
    assert_eq!(exec_arg("").unwrap(), "\"\"");
}

#[test]
fn bad_names_and_control_chars_are_refused() {
    let dir = scratch("refuse");
    let w = FdoLauncherEntries::new(dir.join("home"));
    let root = dir.join("root");
    let mut a = app();
    a.package = "com/evil".to_owned();
    assert!(w.publish(&root, &a, ON).is_err());
    let mut a = app();
    a.app_id = "atl..".to_owned() + "/x";
    assert!(w.publish(&root, &a, ON).is_err());
    let mut a = app();
    a.entries[0].label = "bad\u{7}".to_owned();
    assert!(w.publish(&root, &a, ON).is_err());
    let mut a = app();
    a.atl = PathBuf::from("relative/atl");
    assert!(w.publish(&root, &a, ON).is_err());
    // nothing was written
    assert!(!dir.join("home").exists());
    assert!(w.remove(&root, "com/evil").is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

fn files(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|r| {
            r.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

#[test]
fn publish_writes_icon_record_and_entry_without_temp_files() {
    let dir = scratch("publish");
    let home = dir.join("home");
    let root = dir.join("root");
    let w = FdoLauncherEntries::new(home.clone());
    let mut a = app();
    a.entries.push(LauncherEntry {
        activity: "com.example.game.Two".to_owned(),
        ..entry("Two")
    });
    w.publish(&root, &a, ON).unwrap();
    assert_eq!(
        files(&home.join("applications")),
        [
            "atl.com.example.game.1.desktop",
            "atl.com.example.game.desktop"
        ]
    );
    assert_eq!(
        files(&home.join("icons/hicolor/256x256/apps")),
        ["atl.com.example.game.1.png", "atl.com.example.game.png"]
    );
    assert_eq!(files(&root.join("desktop")), ["com.example.game.toml"]);
    // the record holds the inputs, not the icon bytes
    let record = std::fs::read_to_string(root.join("desktop/com.example.game.toml")).unwrap();
    assert!(
        record.contains("stamp = \"abc123\"") && !record.contains("PNG"),
        "{record}"
    );
    // republishing with one entry drops the second entry and its icon
    a.entries.truncate(1);
    a.entries[0].icon_png = None;
    w.publish(&root, &a, ON).unwrap();
    assert_eq!(
        files(&home.join("applications")),
        ["atl.com.example.game.desktop"]
    );
    assert_eq!(
        files(&home.join("icons/hicolor/256x256/apps")),
        ["atl.com.example.game.png"]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A publish says whether anything changed; the stamp is rendered only while a record carries it with every entry's icon installed.
#[test]
fn a_repeated_publish_changes_nothing_and_the_stamp_is_rendered_with_its_icons() {
    let dir = scratch("repeat");
    let home = dir.join("home");
    let root = dir.join("root");
    let w = FdoLauncherEntries::new(home.clone());
    let mut a = app();
    assert!(!w.rendered(&root, "abc123").unwrap());
    assert!(w.publish(&root, &a, ON).unwrap());
    assert!(w.rendered(&root, "abc123").unwrap());
    assert!(!w.rendered(&root, "def456").unwrap());
    assert!(!w.publish(&root, &a, ON).unwrap());
    // no icon handed over (none rendered): the installed one stays, nothing changes
    a.entries[0].icon_png = None;
    assert!(!w.publish(&root, &a, ON).unwrap());
    std::fs::remove_file(home.join("icons/hicolor/256x256/apps/atl.com.example.game.png")).unwrap();
    assert!(!w.rendered(&root, "abc123").unwrap());
    a.stamp = "def456".to_owned();
    assert!(w.publish(&root, &a, ON).unwrap());
    a.entries.clear();
    assert!(w.publish(&root, &a, ON).unwrap());
    assert!(!w.publish(&root, &a, ON).unwrap());
    std::fs::remove_dir_all(dir).unwrap();
}

/// The icon is written before the entry: an entry write that fails leaves the icon, never an entry without one.
#[test]
fn icon_is_written_before_the_entry() {
    let dir = scratch("order");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    // `applications` is a file: the entry cannot be written
    std::fs::write(home.join("applications"), "").unwrap();
    let w = FdoLauncherEntries::new(home.clone());
    assert!(w.publish(&dir.join("root"), &app(), ON).is_err());
    assert!(
        home.join("icons/hicolor/256x256/apps/atl.com.example.game.png")
            .exists()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn remove_deletes_entry_icon_and_record() {
    let dir = scratch("remove");
    let home = dir.join("home");
    let root = dir.join("root");
    let w = FdoLauncherEntries::new(home.clone());
    w.publish(&root, &app(), ON).unwrap();
    w.remove(&root, "com.example.game").unwrap();
    assert!(files(&home.join("applications")).is_empty());
    assert!(files(&home.join("icons/hicolor/256x256/apps")).is_empty());
    assert!(files(&root.join("desktop")).is_empty());
    // removing what is not there is not an error
    w.remove(&root, "com.example.game").unwrap();
    // a package with no entries is a removal
    w.publish(&root, &app(), ON).unwrap();
    let mut none = app();
    none.entries.clear();
    w.publish(&root, &none, ON).unwrap();
    assert!(files(&home.join("applications")).is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// The setting is honoured: off writes the record and the icon but no entry, and `apply` turns the entry on and off from the record.
#[test]
fn disabled_setting_leaves_no_entry_and_apply_toggles_it() {
    let dir = scratch("setting");
    let home = dir.join("home");
    let root = dir.join("root");
    let w = FdoLauncherEntries::new(home.clone());
    let off = LauncherPrefs {
        enabled: false,
        discrete_gpu: false,
    };
    w.publish(&root, &app(), off).unwrap();
    assert!(files(&home.join("applications")).is_empty());
    assert!(!files(&home.join("icons/hicolor/256x256/apps")).is_empty());
    assert!(root.join("desktop/com.example.game.toml").exists());
    assert!(w.apply(&root, "com.example.game", ON).unwrap());
    let entry = home.join("applications/atl.com.example.game.desktop");
    assert!(
        !std::fs::read_to_string(&entry)
            .unwrap()
            .contains("PrefersNonDefaultGPU")
    );
    let discrete = LauncherPrefs {
        enabled: true,
        discrete_gpu: true,
    };
    assert!(w.apply(&root, "com.example.game", discrete).unwrap());
    assert!(
        std::fs::read_to_string(&entry)
            .unwrap()
            .contains("PrefersNonDefaultGPU=true")
    );
    assert!(w.apply(&root, "com.example.game", off).unwrap());
    assert!(!entry.exists());
    // a package the root has no record of
    assert!(!w.apply(&root, "com.example.other", ON).unwrap());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn another_roots_entry_is_refused_and_kept() {
    let dir = scratch("roots");
    let home = dir.join("home");
    let w = FdoLauncherEntries::new(home.clone());
    let (a_root, b_root) = (dir.join("a"), dir.join("b"));
    w.publish(&a_root, &app(), ON).unwrap();
    let entry = home.join("applications/atl.com.example.game.desktop");
    let before = std::fs::read_to_string(&entry).unwrap();
    let e = w.publish(&b_root, &app(), ON).unwrap_err().to_string();
    assert!(e.contains("another data root"), "{e}");
    // neither remove nor retain of root b touches root a's entry
    w.remove(&b_root, "com.example.game").unwrap();
    w.retain(&b_root, &[]).unwrap();
    assert_eq!(std::fs::read_to_string(&entry).unwrap(), before);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn retain_removes_the_roots_stale_packages_only() {
    let dir = scratch("retain");
    let home = dir.join("home");
    let root = dir.join("root");
    let w = FdoLauncherEntries::new(home.clone());
    let mut other = app();
    other.app_id = "atl.com.example.other".to_owned();
    other.package = "com.example.other".to_owned();
    w.publish(&root, &app(), ON).unwrap();
    w.publish(&root, &other, ON).unwrap();
    // a foreign entry (no ATL keys) of the same dir stays
    std::fs::write(
        home.join("applications/atl.foreign.desktop"),
        "[Desktop Entry]\nName=x\n",
    )
    .unwrap();
    let removed = w.retain(&root, &["com.example.other".to_owned()]).unwrap();
    assert_eq!(removed, ["com.example.game"]);
    assert_eq!(
        files(&home.join("applications")),
        ["atl.com.example.other.desktop", "atl.foreign.desktop"]
    );
    assert_eq!(files(&root.join("desktop")), ["com.example.other.toml"]);
    assert_eq!(
        files(&home.join("icons/hicolor/256x256/apps")),
        ["atl.com.example.other.png"]
    );
    // a lost record: the entry's own keys still name the package
    std::fs::remove_file(root.join("desktop/com.example.other.toml")).unwrap();
    assert_eq!(w.retain(&root, &[]).unwrap(), ["com.example.other"]);
    assert_eq!(files(&home.join("applications")), ["atl.foreign.desktop"]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// ATL's own entries: `atl start` / `atl stop` on the root, no package (so `retain` keeps them), removed by the switch; another root's files are left.
#[test]
fn atl_own_entries() {
    let home = scratch("own");
    let writer = FdoLauncherEntries::new(home.clone());
    let root = Path::new(ROOT);
    let atl = Path::new("/opt/atl/bin/atl");
    let path = |id: &str| home.join(format!("applications/{id}.desktop"));
    let read = |id: &str| std::fs::read_to_string(path(id)).unwrap();
    assert!(writer.publish_atl(root, atl, true).unwrap());
    assert_eq!(
        read("atl.start"),
        "[Desktop Entry]\nType=Application\nVersion=1.4\nName=ATL (background)\n\
         Exec=/opt/atl/bin/atl start --data-root /home/u/.local/share/atl\nTryExec=/opt/atl/bin/atl\n\
         Icon=system-run\nStartupNotify=false\nX-ATL-DataRoot=/home/u/.local/share/atl\n"
    );
    let stop = read("atl.stop");
    for line in [
        "Name=Stop ATL\n",
        "Exec=/opt/atl/bin/atl stop --data-root /home/u/.local/share/atl\n",
    ] {
        assert!(stop.contains(line), "{stop}");
    }
    assert!(
        !writer.publish_atl(root, atl, true).unwrap(),
        "nothing differed"
    );
    assert!(writer.retain(root, &[]).unwrap().is_empty());
    assert!(path("atl.start").is_file() && path("atl.stop").is_file());

    let other = Path::new("/srv/other");
    assert!(!writer.publish_atl(other, atl, true).unwrap());
    assert!(!writer.publish_atl(other, atl, false).unwrap());
    assert!(read("atl.start").contains(ROOT));

    assert!(writer.publish_atl(root, atl, false).unwrap());
    assert!(!path("atl.start").exists() && !path("atl.stop").exists());
    std::fs::remove_dir_all(home).unwrap();
}
