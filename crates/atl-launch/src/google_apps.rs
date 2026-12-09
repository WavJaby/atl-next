// SPDX-License-Identifier: MIT
//! `google-apps setup` (req:16): the guided step of ATL's install flow for user-supplied Google apps (uncertified); one call a future installer makes. Also the one data root of every `google-apps` subcommand ([`data_root`]).
//! Order ([`setup`]): what works / what will not -> the terms + consent -> where the package comes from (project name and page; the user downloads it) -> the file path -> signer check + import
//! ([`atl_system_import::import`], strict: every APK signed by the trusted set) -> how to start Play Store, read the GSF android_id and register it. Every refusal comes before any write, names the cause and the fix.
//! Consent ([`consent`]): interactive = the user types [`CONSENT_PHRASE`] after the terms; no default, anything else (EOF included) stops. Non-interactive (developers, CI) = `--acknowledge` naming
//! [`ACKNOWLEDGEMENT`] plus `--package`, only when stdin is not a terminal, so no flag skips the reading in a terminal; the whole text is printed either way.
//! No network path, by construction: the flow's only I/O is the reader and writer it is given and the import's filesystem reads and writes; the crate links no network crate (test
//! `no_network_path`). Pages are printed for the user, never requested. The GSF id is never read or printed by the tool: the user reads it on their terminal (L5).

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use atl_data_root::{Item, package_dir};
use atl_system_import::{ApkSigner, Fingerprint};

/// What the user types in a terminal to accept the terms; exact, after trimming the line's surrounding whitespace.
pub const CONSENT_PHRASE: &str = "I accept";
/// `--acknowledge`'s only accepted value: names what is accepted (Google's licence, not ATL's; an uncertified device).
pub const ACKNOWLEDGEMENT: &str = "google-licence-uncertified-device";
/// The default data root of every `google-apps` subcommand, beside the user's ATL root (`<data home>/atl-gapps`; H1 decision 2026-12-10): removal is deleting one dir, the play root is never touched.
pub const DEFAULT_ROOT_NAME: &str = "atl-gapps";
/// The Android release ATL implements (sources.toml AOSP tag `android-16.0.0_r1`): the package must be built for it.
const ANDROID_RELEASE: &str = "Android 16";
/// A GApps project by name and project page (design Q4: by project name, never a binary link).
const PACKAGE_PROJECT: (&str, &str) = ("MindTheGapps", "https://github.com/MindTheGapps");
/// Google's help page stating that Google apps on uncertified devices are not licensed (support.google.com/android/answer/7165974).
const UNCERTIFIED_HELP: &str = "https://support.google.com/android/answer/7165974";
/// Google's page for registering an uncertified device's GSF id.
const REGISTRATION_PAGE: &str = "https://g.co/AndroidDeviceRegistration";
const PLAY_STORE: &str = "com.android.vending";
const GSF: &str = "com.google.android.gsf";
/// Below GSF's data dir: where it keeps the device's android_id (table `main`, per the Waydroid FAQ's sqlite3 step).
const GSERVICES_DB: &str = "databases/gservices.db";

/// How the user accepts the terms.
#[derive(Debug, PartialEq, Eq)]
pub enum Consent {
    /// Typed in answer to the prompt; the package path is asked for after it.
    Interactive,
    /// `--acknowledge WHAT --package FILE` (non-interactive runs only); WHAT is checked against [`ACKNOWLEDGEMENT`] after the terms are printed.
    Acknowledged {
        acknowledgement: String,
        package: PathBuf,
    },
}

/// The consent mode: `acknowledged` (`--acknowledge`, `--package`) is refused when stdin is a terminal, where the user types consent.
pub fn consent(
    acknowledged: Option<(String, PathBuf)>,
    stdin_is_terminal: bool,
) -> Result<Consent> {
    match acknowledged {
        None => Ok(Consent::Interactive),
        Some(_) if stdin_is_terminal => bail!(
            "--acknowledge is for non-interactive runs (stdin not a terminal); in a terminal the terms are read and accepted by typing. Fix: run `atl-launch google-apps setup` without --acknowledge and --package"
        ),
        Some((acknowledgement, package)) => Ok(Consent::Acknowledged {
            acknowledgement,
            package,
        }),
    }
}

/// The data root of every `google-apps` subcommand (setup, import, remove, status): `explicit` (`--data-root`), else [`DEFAULT_ROOT_NAME`] beside the user's ATL data root.
pub fn data_root(explicit: Option<&Path>) -> Result<PathBuf> {
    match explicit {
        Some(_) => atl_data_root::resolve(explicit),
        None => Ok(beside(&atl_data_root::resolve(None)?)),
    }
}

/// [`DEFAULT_ROOT_NAME`] in the dir holding `user_root`.
fn beside(user_root: &Path) -> PathBuf {
    user_root.with_file_name(DEFAULT_ROOT_NAME)
}

/// Runs the guided step on `data_root`, reading answers from `input` and writing the text to `out`; APKs must be signed by `trusted` (the shipped command binds `GOOGLE_SIGNERS`).
/// Returns the imported APKs' signers. A refusal writes nothing to the data root.
pub fn setup(
    consent: &Consent,
    data_root: &Path,
    trusted: &[Fingerprint],
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<Vec<ApkSigner>> {
    let root = quote(data_root);
    let (project, page) = PACKAGE_PROJECT;
    writeln!(
        out,
        "== user-supplied Google apps (uncertified): setup ==\n\
         \n\
         Step 1 of 5: what works and what will not\n\
         - ATL is not a Google-certified device: Google Play Protect reports it as uncertified, and that will not change.\n\
         - Apps that require Play Integrity or a Play Protect certified device refuse to run: many banking and payment apps, some streaming apps, some games.\n\
         - Google sign-in, Play Store and push messages may work once you register this device with your Google account (step 5); Google does not promise it.\n\
         - ATL is not affiliated with, endorsed by or supported by Google.\n\
         \n\
         Step 2 of 5: the terms you accept by continuing\n\
         - Google's apps (Google Play services, Google Services Framework, Play Store) are Google's proprietary software, licensed by Google, not by ATL. ATL does not ship, download or license them.\n\
         - You obtain the package yourself, from its project, and you are responsible for following Google's terms and the package project's terms.\n\
         - Google's help says Google apps on devices that are not Play Protect certified are not licensed by Google ({UNCERTIFIED_HELP}).\n\
         - ATL only checks that every app in the package is signed by Google's certificate, then copies the files unchanged into the data root {root}.\n\
         - To undo: atl-launch google-apps remove --data-root {root}"
    )?;
    let package = match consent {
        Consent::Interactive => {
            let typed = ask(
                input,
                out,
                &format!(
                    "Type \"{CONSENT_PHRASE}\" to accept these terms and continue; anything else stops without changes: "
                ),
            )?;
            if typed.as_deref() != Some(CONSENT_PHRASE) {
                bail!(
                    "consent not given ({}); nothing was changed. Fix: run `atl-launch google-apps setup` again and type \"{CONSENT_PHRASE}\" if you accept the terms",
                    typed.map_or("input ended".to_owned(), |t| format!("typed {t:?}"))
                );
            }
            None
        }
        Consent::Acknowledged {
            acknowledgement,
            package,
        } => {
            if acknowledgement != ACKNOWLEDGEMENT {
                bail!(
                    "--acknowledge {acknowledgement:?} does not name what is accepted; nothing was changed. Fix: after reading the terms above, pass --acknowledge {ACKNOWLEDGEMENT}"
                );
            }
            writeln!(out, "Accepted by --acknowledge {ACKNOWLEDGEMENT}.")?;
            Some(package.clone())
        }
    };
    writeln!(
        out,
        "\n\
         Step 3 of 5: get the package yourself\n\
         - Download a GApps package built for {ANDROID_RELEASE} and for this computer's architecture (`uname -m` prints it), e.g. from the {project} project: {page}\n\
         - ATL never downloads it. Keep the file as downloaded, unmodified.\n\
         \n\
         Step 4 of 5: import"
    )?;
    let package = match package {
        Some(p) => p,
        None => {
            let line = ask(
                input,
                out,
                "Path of the package file you downloaded (empty stops without changes): ",
            )?;
            package_path(line.as_deref().unwrap_or_default())?
        }
    };
    writeln!(out, "package: {}", package.display())?;
    let signers = match atl_system_import::import(&package, data_root, trusted) {
        Ok(s) => s,
        Err(e) => bail!(
            "import refused: {e:#}; nothing was changed. Fix, by the cause named: not found -> give the path of the file you downloaded; \
             not Google-signed, no signer or not in the GApps layout -> use the package as downloaded from its project, unmodified, built for {ANDROID_RELEASE}; \
             partitions/ exists -> keep that import, or run `atl-launch google-apps remove --data-root {root}` and setup again; \
             microG installed -> remove microG from this data root; in use by atld -> stop that atld, then run setup again"
        ),
    };
    for s in &signers {
        writeln!(out, "signer {} trusted yes {}", s.sha256, s.path)?;
    }
    let gservices = quote(&package_dir(data_root, GSF, Item::Data).join(GSERVICES_DB));
    writeln!(
        out,
        "user-supplied Google apps (uncertified): imported into {root}\n\
         \n\
         Step 5 of 5: start Play Store and register this device\n\
         1. Start Play Store ({PLAY_STORE}) on this data root: atld --data-root {root} --launch {PLAY_STORE}, with your ATL runtime's other atld arguments. Google Play services start with it and create this device's GSF android_id.\n\
         2. Read your GSF android_id; it stays on your terminal (ATL neither reads nor logs it):\n   \
            sqlite3 {gservices} \"select value from main where name='android_id'\"\n   \
            No such file yet: Google Play services have not run on this data root; do 1 first.\n\
         3. Register that number with your own Google account at Google's page for uncertified devices: {REGISTRATION_PAGE}\n\
         4. Wait 10-20 minutes, start Play Store again and sign in yourself."
    )?;
    Ok(signers)
}

/// Writes `prompt`, reads one line: `None` at end of input, else the line without its surrounding whitespace.
fn ask(input: &mut dyn BufRead, out: &mut dyn Write, prompt: &str) -> Result<Option<String>> {
    write!(out, "{prompt}")?;
    out.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        writeln!(out)?;
        return Ok(None);
    }
    Ok(Some(line.trim().to_owned()))
}

/// The typed package path: one pair of surrounding quotes dropped (a terminal's drag-and-drop adds them). Empty stops; `~` is refused (no shell expands it here).
fn package_path(typed: &str) -> Result<PathBuf> {
    let unquoted = ['\'', '"']
        .iter()
        .find_map(|q| typed.strip_prefix(*q).and_then(|t| t.strip_suffix(*q)))
        .unwrap_or(typed);
    if unquoted.is_empty() {
        bail!(
            "no package path given; nothing was changed. Fix: download the package (step 3), run setup again and type its path"
        );
    }
    if unquoted.starts_with('~') {
        bail!(
            "{unquoted}: `~` is not expanded here; nothing was changed. Fix: type the full path, e.g. /home/<you>/Downloads/<file>"
        );
    }
    Ok(PathBuf::from(unquoted))
}

/// `path` as one POSIX shell word: single-quoted, an embedded `'` written as `'\''`.
fn quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixture's signing certificate: our own test bytes, never a Google certificate.
    const CERT: &[u8] = b"ATL test certificate";
    /// SHA-256 of [`CERT`], computed outside the code under test (`printf 'ATL test certificate' | sha256sum`).
    const CERT_SHA256: &str = "59b328c4e3dfc7bab35fa45498c935c3c2a3394296cfd05bd5c768b596de5904";

    fn trusted() -> Vec<Fingerprint> {
        let mut fp = [0u8; 32];
        for (i, b) in fp.iter_mut().enumerate() {
            *b = u8::from_str_radix(&CERT_SHA256[2 * i..2 * i + 2], 16).expect("hex literal");
        }
        vec![fp]
    }

    fn field(body: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(body.len())
            .expect("small")
            .to_le_bytes()
            .to_vec();
        out.extend_from_slice(body);
        out
    }

    /// A test-key APK the import's signer reader accepts: a local entry, an APK Signature Scheme v2 block whose first signer's certificate is [`CERT`], the zip records.
    fn fixture_apk() -> Vec<u8> {
        let signed = [field(&field(b"digest")), field(&field(CERT)), field(b"")].concat();
        let signer = [field(&signed), field(b"signature"), field(b"public key")].concat();
        let value = field(&field(&signer));
        let mut pair = u64::try_from(value.len() + 4)
            .expect("small")
            .to_le_bytes()
            .to_vec();
        pair.extend_from_slice(&0x7109_871a_u32.to_le_bytes());
        pair.extend_from_slice(&value);
        let mut file = b"PK\x03\x04 local entry".to_vec();
        let size = u64::try_from(pair.len() + 24).expect("small").to_le_bytes();
        file.extend_from_slice(&size);
        file.extend_from_slice(&pair);
        file.extend_from_slice(&size);
        file.extend_from_slice(b"APK Sig Block 42");
        let cd = u32::try_from(file.len()).expect("small");
        file.extend_from_slice(b"PK\x01\x02 central directory entry");
        let cd_size = u32::try_from(file.len()).expect("small") - cd;
        file.extend_from_slice(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
        file.extend_from_slice(&cd_size.to_le_bytes());
        file.extend_from_slice(&cd.to_le_bytes());
        file.extend_from_slice(&[0, 0]);
        file
    }

    /// A scratch dir holding a GApps-shaped package dir (`system/product/priv-app/Fixture/Fixture.apk`, test key) and the path of a data root inside it (not created).
    fn scratch(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("atl-gapps-setup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let apk_dir = dir.join("package/system/product/priv-app/Fixture");
        std::fs::create_dir_all(&apk_dir).expect("scratch");
        std::fs::write(apk_dir.join("Fixture.apk"), fixture_apk()).expect("fixture");
        (dir.clone(), dir.join("package"), dir.join("root"))
    }

    fn run(
        consent: &Consent,
        root: &Path,
        trusted: &[Fingerprint],
        typed: &str,
    ) -> (Result<Vec<ApkSigner>>, String) {
        let mut out = Vec::new();
        let r = setup(consent, root, trusted, &mut typed.as_bytes(), &mut out);
        (r, String::from_utf8(out).expect("utf-8"))
    }

    fn err(r: Result<Vec<ApkSigner>>) -> String {
        format!("{:#}", r.expect_err("refused"))
    }

    #[test]
    fn interactive_without_the_typed_phrase_is_refused_and_writes_nothing() {
        let (_dir, _pkg, root) = scratch("refuse");
        for typed in ["", "\n", "yes\n", "y\n", "i accept\n", "I accept it\n"] {
            let (r, text) = run(&Consent::Interactive, &root, &trusted(), typed);
            let e = err(r);
            assert!(e.contains("consent not given"), "{typed:?}: {e}");
            assert!(
                e.contains("Fix: run `atl-launch google-apps setup` again"),
                "{e}"
            );
            assert!(text.contains("Step 2 of 5: the terms"), "{text}");
            assert!(!text.contains("Step 3 of 5"), "{text}");
            assert!(!root.exists(), "{typed:?}: data root written");
        }
    }

    #[test]
    fn acknowledgement_must_name_what_is_accepted() {
        let (_dir, pkg, root) = scratch("ack");
        for wrong in ["", "yes", "true", "google-licence"] {
            let c = Consent::Acknowledged {
                acknowledgement: wrong.to_owned(),
                package: pkg.clone(),
            };
            let e = err(run(&c, &root, &trusted(), "").0);
            assert!(e.contains("Fix: after reading the terms above, pass --acknowledge google-licence-uncertified-device"), "{e}");
            assert!(!root.exists());
        }
    }

    #[test]
    fn acknowledgement_is_refused_in_a_terminal() {
        let ack = || {
            Some((
                "google-licence-uncertified-device".to_owned(),
                PathBuf::from("p.zip"),
            ))
        };
        let e = format!("{:#}", consent(ack(), true).expect_err("terminal"));
        assert!(
            e.contains("Fix: run `atl-launch google-apps setup` without --acknowledge"),
            "{e}"
        );
        assert_eq!(
            consent(ack(), false).expect("piped"),
            Consent::Acknowledged {
                acknowledgement: "google-licence-uncertified-device".to_owned(),
                package: PathBuf::from("p.zip")
            }
        );
        assert_eq!(consent(None, true).expect("typed"), Consent::Interactive);
        assert_eq!(consent(None, false).expect("typed"), Consent::Interactive);
    }

    /// The whole flow over the test-key fixture: the steps in order, the import placed, the next steps naming this root.
    #[test]
    fn steps_run_in_order_and_import_the_fixture() {
        let (_dir, pkg, root) = scratch("steps");
        let typed = format!("I accept\n'{}'\n", pkg.display());
        let (r, text) = run(&Consent::Interactive, &root, &trusted(), &typed);
        let signers = r.expect("imported");
        assert_eq!(signers.len(), 1);
        assert_eq!(signers[0].path, "product/priv-app/Fixture/Fixture.apk");
        assert_eq!(signers[0].sha256, CERT_SHA256);
        assert!(
            root.join("partitions/product/priv-app/Fixture/Fixture.apk")
                .is_file()
        );
        let order = [
            "Step 1 of 5: what works and what will not",
            "not affiliated with, endorsed by or supported by Google",
            "Step 2 of 5: the terms you accept by continuing",
            "licensed by Google, not by ATL",
            "Type \"I accept\"",
            "Step 3 of 5: get the package yourself",
            "MindTheGapps project: https://github.com/MindTheGapps",
            "Step 4 of 5: import",
            "Path of the package file you downloaded",
            &format!("signer {CERT_SHA256} trusted yes product/priv-app/Fixture/Fixture.apk"),
            "user-supplied Google apps (uncertified): imported into",
            "Step 5 of 5: start Play Store and register this device",
            "--launch com.android.vending",
            "/apps/com.google.android.gsf/data/databases/gservices.db",
            "https://g.co/AndroidDeviceRegistration",
        ];
        let mut at = 0;
        for want in order {
            let found = text[at..]
                .find(want)
                .unwrap_or_else(|| panic!("{want:?} not after byte {at}:\n{text}"));
            at += found + want.len();
        }
    }

    #[test]
    fn acknowledged_run_imports_without_reading_input() {
        let (_dir, pkg, root) = scratch("acked");
        let c = Consent::Acknowledged {
            acknowledgement: "google-licence-uncertified-device".to_owned(),
            package: pkg,
        };
        let (r, text) = run(&c, &root, &trusted(), "");
        assert_eq!(r.expect("imported").len(), 1);
        assert!(text.contains("Step 2 of 5: the terms"), "{text}");
        assert!(
            text.contains("Accepted by --acknowledge google-licence-uncertified-device."),
            "{text}"
        );
        assert!(!text.contains("Type \"I accept\""), "{text}");
        assert!(
            root.join("partitions/product/priv-app/Fixture/Fixture.apk")
                .is_file()
        );
    }

    /// Strict signer refusal: the fixture under a set without its key is refused, naming the APK and the fix; nothing placed.
    #[test]
    fn foreign_signer_is_refused_with_its_fix() {
        let (_dir, pkg, root) = scratch("signer");
        let typed = format!("I accept\n{}\n", pkg.display());
        let e = err(run(&Consent::Interactive, &root, &[[0u8; 32]], &typed).0);
        assert!(
            e.contains("product/priv-app/Fixture/Fixture.apk: not Google-signed"),
            "{e}"
        );
        assert!(
            e.contains("use the package as downloaded from its project, unmodified"),
            "{e}"
        );
        assert!(!root.join("partitions").exists());
    }

    #[test]
    fn empty_or_tilde_path_stops_with_its_fix() {
        let (_dir, _pkg, root) = scratch("path");
        let e = err(run(&Consent::Interactive, &root, &trusted(), "I accept\n\n").0);
        assert!(e.contains("no package path given"), "{e}");
        let e = err(run(
            &Consent::Interactive,
            &root,
            &trusted(),
            "I accept\n~/g.zip\n",
        )
        .0);
        assert!(e.contains("Fix: type the full path"), "{e}");
        assert!(!root.exists());
    }

    #[test]
    fn default_root_is_atl_gapps_beside_the_user_root() {
        assert_eq!(
            beside(Path::new("/home/u/.local/share/atl")),
            PathBuf::from("/home/u/.local/share/atl-gapps")
        );
    }

    #[test]
    fn quote_is_one_shell_word() {
        assert_eq!(quote(Path::new("/a b/it's")), r"'/a b/it'\''s'");
    }

    /// No network path by construction: the crate's own dependencies are this hand-checked list (none opens a socket; a new one must be reviewed here) and this module names no socket API.
    #[test]
    fn no_network_path() {
        let manifest = include_str!("../Cargo.toml");
        let deps: Vec<&str> = manifest
            .split("[dependencies]")
            .nth(1)
            .and_then(|s| s.split("\n[").next())
            .expect("[dependencies]")
            .lines()
            .filter_map(|l| l.split(['.', ' ', '=']).next())
            .filter(|n| !n.is_empty() && !n.starts_with('#'))
            .collect();
        assert_eq!(
            deps,
            [
                "anyhow",
                "atl-data-root",
                "atl-system-import",
                "clap",
                "serde",
                "thiserror",
                "toml"
            ]
        );
        let source = include_str!("google_apps.rs");
        for needle in [
            ["std::", "net"],
            ["Tcp", "Stream"],
            ["Udp", "Socket"],
            ["process::", "Command"],
        ] {
            assert!(!source.contains(&needle.concat()), "{}", needle.concat());
        }
    }
}
