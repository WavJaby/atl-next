// SPDX-License-Identifier: AGPL-3.0-or-later
//! `google-apps setup` (req:16): the guided step of ATL's install flow for user-supplied Google apps (uncertified); one call a future installer makes. Also the one data root of every `google-apps` subcommand ([`data_root`]).
//! Order ([`setup`]): what works / what will not -> the terms + consent -> which ABIs this install runs and where the package comes from (project name and page; the user downloads it) -> the file path -> signer and ABI check + import
//! ([`atl_system_import::import`]: core apps signed by the trusted set; other APKs not verified as Google-signed are skipped and listed; native code for none of the install's ABIs refused) -> how to start Play Store, read the GSF android_id and register it. Every refusal comes before any write, names the cause and the fix.
//! Consent ([`consent`]): interactive = the user types [`CONSENT_PHRASE`] after the terms; no default, anything else (EOF included) stops. Non-interactive (developers, CI) = `--acknowledge` naming
//! [`ACKNOWLEDGEMENT`] plus `--package`, only when stdin is not a terminal, so no flag skips the reading in a terminal; the whole text is printed either way.
//! No network path, by construction: the flow's only I/O is the reader and writer it is given and the import's filesystem reads and writes; the crate links no network crate (test
//! `no_network_path`). Pages are printed for the user, never requested. The GSF id is never read or printed by the tool: the user reads it on their terminal (L5).

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use atl_data_root::{Item, package_dir};
use atl_system_import::{Fingerprint, Imported};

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
/// Guidance text, decides nothing (the import reads the file): the project's Android 16 repositories on 2026-12-17 (16.0.0-arm64, 16.0.0-arm and their TV forms).
const PACKAGE_BUILDS: &str = "MindTheGapps builds for Android 16 known to fit: arm64 (ABI arm64-v8a) and arm (ABI armeabi-v7a); none for x86_64 or riscv64. None for any ABI above: install ATL with `--with engine-arm64`.";
/// Google's help page stating that Google apps on uncertified devices are not licensed (support.google.com/android/answer/7165974).
const UNCERTIFIED_HELP: &str = "https://support.google.com/android/answer/7165974";
/// Google's page for registering an uncertified device's GSF id.
const REGISTRATION_PAGE: &str = "https://g.co/AndroidDeviceRegistration";
const PLAY_STORE: &str = "com.android.vending";
const GMS: &str = "com.google.android.gms";
/// Below Google Play services' data dir: where the device's GSF android_id is (table `main`). Older packages kept this database under com.google.android.gsf, the path most guides and Google's registration page still name.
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

/// Runs the guided step on `data_root`, reading answers from `input` and writing the text to `out`; core apps must be signed by `trusted` (the shipped command binds `GOOGLE_SIGNERS`).
/// `abis`: the ABIs of this ATL install, preferred first; step 3 names them and the import refuses a package built for none.
/// Returns what was placed and what was skipped (both printed too). A refusal writes nothing to the data root.
pub fn setup(
    consent: &Consent,
    data_root: &Path,
    trusted: &[Fingerprint],
    abis: &[&str],
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<Imported> {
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
         - ATL checks that Google Play services, Google Services Framework and Play Store are signed by Google's certificate. Other apps in the package that ATL cannot verify as Google-signed (not signed by Google, or signer unreadable) are not copied; they are listed as skipped. ATL copies the rest unchanged into the data root {root}.\n\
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
         - This ATL install runs native code for, preferred first: {}.\n\
         - Download a GApps package built for {ANDROID_RELEASE} and for the first of these that its project publishes a build for, e.g. from the {project} project: {page}\n\
         - {PACKAGE_BUILDS}\n\
         - ATL never downloads it. Keep the file as downloaded, unmodified.\n\
         \n\
         Step 4 of 5: import",
        abis.join(", ")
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
    let imported = match atl_system_import::import(&package, data_root, trusted, abis) {
        Ok(i) => i,
        Err(e) => bail!(
            "import refused: {e:#}; nothing was changed. Fix, by the cause named: not found -> give the path of the file you downloaded; \
             a core app (Google Play services, Google Services Framework, Play Store) not Google-signed, no signer, or not in the GApps layout -> use the package as downloaded from its project, unmodified, built for {ANDROID_RELEASE}; \
             native code for none of this install's ABIs -> as that line says;              partitions/ exists -> keep that import, or run `atl-launch google-apps remove --data-root {root}` and setup again; \
             microG installed -> remove microG from this data root; in use by atld -> `atl stop --data-root {root}`, then run setup again"
        ),
    };
    for s in &imported.placed {
        writeln!(out, "signer {} trusted yes {}", s.sha256, s.path)?;
    }
    for s in &imported.skipped {
        writeln!(out, "{}", s.line())?;
    }
    let gservices = quote(&package_dir(data_root, GMS, Item::Data).join(GSERVICES_DB));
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
    Ok(imported)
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

    /// SHA-256 of [`OTHER_CERT`], computed outside the code under test (`printf 'ATL other certificate' | sha256sum`).
    const OTHER_CERT: &[u8] = b"ATL other certificate";
    const OTHER_CERT_SHA256: &str =
        "4075d31cf83d7a251a97078282b40071867a816edd592a38c0651387a32c1a32";

    /// The v2 signing block (ID-value pair + footer) whose first signer's certificate is `cert`.
    fn signing_block(cert: &[u8]) -> Vec<u8> {
        let signed = [field(&field(b"digest")), field(&field(cert)), field(b"")].concat();
        let signer = [field(&signed), field(b"signature"), field(b"public key")].concat();
        let value = field(&field(&signer));
        let mut pair = u64::try_from(value.len() + 4)
            .expect("small")
            .to_le_bytes()
            .to_vec();
        pair.extend_from_slice(&0x7109_871a_u32.to_le_bytes());
        pair.extend_from_slice(&value);
        let size = u64::try_from(pair.len() + 24).expect("small").to_le_bytes();
        let mut block = size.to_vec();
        block.extend_from_slice(&pair);
        block.extend_from_slice(&size);
        block.extend_from_slice(b"APK Sig Block 42");
        block
    }

    /// A test-key APK: a real zip whose `AndroidManifest.xml` names `package`, with the signing block (certificate `cert`) before the central directory, as APKs are laid out.
    fn fixture_apk(package: &str, cert: &[u8]) -> Vec<u8> {
        fixture_with(
            &atl_system_import::apk_sig::manifest_xml(package),
            Some(cert),
        )
    }

    /// A zip with `manifest` as its `AndroidManifest.xml`; the signing block for `cert` before the central directory when `cert` is Some, none (unsigned) otherwise.
    fn fixture_with(manifest: &[u8], cert: Option<&[u8]>) -> Vec<u8> {
        fixture_zip(manifest, &[], cert)
    }

    /// [`fixture_apk`] with a `lib/<abi>/` library for each of `abis`, signed by the trusted test key: a stand-in for a package built for them.
    fn native_apk(package: &str, abis: &[&str]) -> Vec<u8> {
        let libs: Vec<String> = abis.iter().map(|a| format!("lib/{a}/libx.so")).collect();
        fixture_zip(
            &atl_system_import::apk_sig::manifest_xml(package),
            &libs,
            Some(CERT),
        )
    }

    /// The zip of [`fixture_with`], its `libs` entries (stand-in bytes) after the manifest.
    fn fixture_zip(manifest: &[u8], libs: &[String], cert: Option<&[u8]>) -> Vec<u8> {
        use std::io::Write as _;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("AndroidManifest.xml", stored)
            .expect("entry");
        zip.write_all(manifest).expect("manifest");
        for lib in libs {
            zip.start_file(lib.as_str(), stored).expect("entry");
            zip.write_all(b"stand-in library").expect("lib");
        }
        let mut file = zip.finish().expect("zip").into_inner();
        let Some(cert) = cert else {
            return file;
        };
        // the EOCD record (no comment) is the last 22 bytes; its central-directory offset moves with the block
        let eocd = file.len() - 22;
        let cd = u32::from_le_bytes(file[eocd + 16..eocd + 20].try_into().expect("4")) as usize;
        let block = signing_block(cert);
        file.splice(cd..cd, block.iter().copied());
        let moved = u32::try_from(cd + block.len()).expect("small");
        file[eocd + block.len() + 16..eocd + block.len() + 20]
            .copy_from_slice(&moved.to_le_bytes());
        file
    }

    /// The GApps core apps: (path in the package, manifest package).
    const GMS: (&str, &str) = (
        "system/product/priv-app/GmsCore/GmsCore.apk",
        "com.google.android.gms",
    );
    const GSF: (&str, &str) = (
        "system/product/priv-app/GsfProxy/GsfProxy.apk",
        "com.google.android.gsf",
    );
    const PLAY_STORE: (&str, &str) = (
        "system/product/app/Phonesky/Phonesky.apk",
        "com.android.vending",
    );

    /// A scratch dir with a package dir holding one APK per `(rel, package, cert)` and the path of a data root inside it (not created).
    fn tree(
        name: &str,
        apks: &[((&str, &str), &[u8])],
        extra: &[(&str, &[u8])],
    ) -> (PathBuf, PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("atl-gapps-setup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let package = dir.join("package");
        for ((rel, pkg), cert) in apks {
            let path = package.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("scratch");
            std::fs::write(&path, fixture_apk(pkg, cert)).expect("fixture");
        }
        for (rel, bytes) in extra {
            let path = package.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("scratch");
            std::fs::write(&path, bytes).expect("extra");
        }
        (dir.clone(), package, dir.join("root"))
    }

    /// The three core apps, all signed by the trusted test key.
    fn core() -> Vec<((&'static str, &'static str), &'static [u8])> {
        [GMS, GSF, PLAY_STORE].map(|app| (app, CERT)).to_vec()
    }

    fn scratch(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        tree(name, &core(), &[])
    }

    fn run(
        consent: &Consent,
        root: &Path,
        trusted: &[Fingerprint],
        typed: &str,
    ) -> (Result<Imported>, String) {
        run_on(&["x86_64"], consent, root, trusted, typed)
    }

    /// [`run`] on an install whose ABIs are `abis`.
    fn run_on(
        abis: &[&str],
        consent: &Consent,
        root: &Path,
        trusted: &[Fingerprint],
        typed: &str,
    ) -> (Result<Imported>, String) {
        let mut out = Vec::new();
        let r = setup(
            consent,
            root,
            trusted,
            abis,
            &mut typed.as_bytes(),
            &mut out,
        );
        (r, String::from_utf8(out).expect("utf-8"))
    }

    fn err(r: Result<Imported>) -> String {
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
        let imported = r.expect("imported");
        assert_eq!(imported.placed.len(), 3);
        assert!(imported.placed.iter().all(|s| s.sha256 == CERT_SHA256));
        assert!(imported.skipped.is_empty());
        assert!(
            root.join("partitions/product/priv-app/GmsCore/GmsCore.apk")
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
            &format!("signer {CERT_SHA256} trusted yes product/app/Phonesky/Phonesky.apk"),
            "user-supplied Google apps (uncertified): imported into",
            "Step 5 of 5: start Play Store and register this device",
            "--launch com.android.vending",
            "/apps/com.google.android.gms/data/databases/gservices.db",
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
        assert_eq!(r.expect("imported").placed.len(), 3);
        assert!(text.contains("Step 2 of 5: the terms"), "{text}");
        assert!(
            text.contains("Accepted by --acknowledge google-licence-uncertified-device."),
            "{text}"
        );
        assert!(!text.contains("Type \"I accept\""), "{text}");
        assert!(
            root.join("partitions/product/priv-app/GmsCore/GmsCore.apk")
                .is_file()
        );
    }

    /// A core app under a set without its key is refused, naming the APK and the fix; nothing placed.
    #[test]
    fn core_app_with_a_foreign_signer_is_refused_with_its_fix() {
        let (_dir, pkg, root) = scratch("signer");
        let typed = format!("I accept\n{}\n", pkg.display());
        let e = err(run(&Consent::Interactive, &root, &[[0u8; 32]], &typed).0);
        assert!(e.contains(": not Google-signed (signer sha256 "), "{e}");
        assert!(
            e.contains("use the package as downloaded from its project, unmodified"),
            "{e}"
        );
        assert!(!root.join("partitions").exists());
    }

    /// A core app signed by another key refuses the import even when the others are Google-signed; nothing placed.
    #[test]
    fn core_app_signed_by_another_key_refuses_and_writes_nothing() {
        let mut apks = core();
        apks[0].1 = OTHER_CERT;
        let (_dir, pkg, root) = tree("core-other", &apks, &[]);
        let typed = format!("I accept\n{}\n", pkg.display());
        let e = err(run(&Consent::Interactive, &root, &trusted(), &typed).0);
        assert!(
            e.contains("product/priv-app/GmsCore/GmsCore.apk: not Google-signed (signer sha256 "),
            "{e}"
        );
        assert!(!root.join("partitions").exists());
    }

    /// A non-core APK under another key is skipped with its app dir and listed; the rest is imported, the privapp XML kept.
    #[test]
    fn non_core_app_with_a_foreign_signer_is_skipped_and_listed() {
        let mut apks = core();
        apks.push((
            (
                "system/product/app/MarkupGoogle_v2/MarkupGoogle_v2.apk",
                "com.google.android.markup",
            ),
            OTHER_CERT,
        ));
        let extra: [(&str, &[u8]); 2] = [
            (
                "system/product/app/MarkupGoogle_v2/oat/arm64/MarkupGoogle_v2.odex",
                b"odex",
            ),
            (
                "system/product/etc/permissions/privapp-permissions-markup.xml",
                b"<permissions/>",
            ),
        ];
        let (_dir, pkg, root) = tree("non-core", &apks, &extra);
        let typed = format!("I accept\n{}\n", pkg.display());
        let (r, text) = run(&Consent::Interactive, &root, &trusted(), &typed);
        let imported = r.expect("imported");
        assert_eq!(imported.placed.len(), 3);
        assert_eq!(imported.skipped.len(), 1);
        assert_eq!(
            imported.skipped[0].path,
            "product/app/MarkupGoogle_v2/MarkupGoogle_v2.apk"
        );
        assert_eq!(
            imported.skipped[0].why,
            atl_system_import::Unverified::NotGoogle {
                sha256: OTHER_CERT_SHA256.to_owned()
            }
        );
        assert!(text.contains(&format!(
            "skipped: product/app/MarkupGoogle_v2/MarkupGoogle_v2.apk: not Google-signed (signer sha256 {OTHER_CERT_SHA256})"
        )), "{text}");
        assert!(!root.join("partitions/product/app/MarkupGoogle_v2").exists());
        assert!(
            root.join("partitions/product/etc/permissions/privapp-permissions-markup.xml")
                .is_file()
        );
    }

    /// A non-core APK with no readable signer (no signing block) is not verified: skipped and listed with the reader's reason; the rest is imported.
    #[test]
    fn non_core_app_without_a_readable_signer_is_skipped_and_listed() {
        let unsigned = fixture_with(
            &atl_system_import::apk_sig::manifest_xml("com.example.unsigned"),
            None,
        );
        let unsigned_rel = "system/product/app/Unsigned/Unsigned.apk";
        let (_dir, pkg, root) = tree("no-signer", &core(), &[(unsigned_rel, &unsigned[..])]);
        let typed = format!("I accept\n{}\n", pkg.display());
        let (r, text) = run(&Consent::Interactive, &root, &trusted(), &typed);
        let imported = r.expect("imported");
        assert_eq!(imported.placed.len(), 3);
        assert_eq!(imported.skipped.len(), 1);
        assert_eq!(
            imported.skipped[0].path,
            "product/app/Unsigned/Unsigned.apk"
        );
        assert!(
            matches!(&imported.skipped[0].why, atl_system_import::Unverified::NoSigner { reason }
                if reason.contains("no APK signing block before the central directory")),
            "{:?}",
            imported.skipped[0]
        );
        assert!(
            text.contains(
                "skipped: product/app/Unsigned/Unsigned.apk: no signer read (no APK signing block"
            ),
            "{text}"
        );
        assert!(!root.join("partitions/product/app/Unsigned").exists());
    }

    /// A core app with no readable signer refuses, naming it: a core app is never skipped, and nothing is written.
    #[test]
    fn core_app_without_a_readable_signer_is_refused() {
        let unsigned = fixture_with(
            &atl_system_import::apk_sig::manifest_xml("com.google.android.gms"),
            None,
        );
        let (_dir, pkg, root) = tree(
            "core-no-signer",
            &[(GSF, CERT), (PLAY_STORE, CERT)],
            &[(GMS.0, &unsigned[..])],
        );
        let typed = format!("I accept\n{}\n", pkg.display());
        let e = err(run(&Consent::Interactive, &root, &trusted(), &typed).0);
        assert!(
            e.contains(
                "product/priv-app/GmsCore/GmsCore.apk: no signer read (no APK signing block"
            ),
            "{e}"
        );
        assert!(
            e.contains("a core app must be signed by the Google signer set"),
            "{e}"
        );
        assert!(!root.join("partitions").exists());
    }

    /// An APK whose manifest cannot be read is not classed as a core app: under another key it is skipped and listed, not refused.
    #[test]
    fn unreadable_manifest_under_another_key_is_skipped_not_refused() {
        let unnamed = fixture_with(b"not a binary manifest", Some(OTHER_CERT));
        let rel = "system/product/app/Unnamed/Unnamed.apk";
        let (_dir, pkg, root) = tree("no-name", &core(), &[(rel, &unnamed[..])]);
        let typed = format!("I accept\n{}\n", pkg.display());
        let imported = run(&Consent::Interactive, &root, &trusted(), &typed)
            .0
            .expect("imported");
        assert_eq!(imported.placed.len(), 3);
        assert_eq!(imported.skipped.len(), 1);
        assert_eq!(
            imported.skipped[0].why,
            atl_system_import::Unverified::NotGoogle {
                sha256: OTHER_CERT_SHA256.to_owned()
            }
        );
        assert!(!root.join("partitions/product/app/Unnamed").exists());
    }

    /// A package without a core app imports the rest: a missing core app is not an error, only a present one is checked.
    #[test]
    fn package_missing_a_core_app_imports_the_rest() {
        let apks: Vec<_> = core()
            .into_iter()
            .filter(|(app, _)| app.1 != "com.android.vending")
            .collect();
        let (_dir, pkg, root) = tree("missing-core", &apks, &[]);
        let typed = format!("I accept\n{}\n", pkg.display());
        let imported = run(&Consent::Interactive, &root, &trusted(), &typed)
            .0
            .expect("imported");
        assert_eq!(imported.placed.len(), 2);
        assert!(imported.skipped.is_empty());
    }

    /// A core app sharing its dir with a skipped APK would be dropped with it: refused, nothing placed.
    #[test]
    fn core_app_sharing_a_dir_with_a_skipped_apk_is_refused() {
        let mut apks = core();
        apks.push((
            ("system/product/app/Phonesky/Other.apk", "com.example.other"),
            OTHER_CERT,
        ));
        let (_dir, pkg, root) = tree("shared-dir", &apks, &[]);
        let typed = format!("I accept\n{}\n", pkg.display());
        let e = err(run(&Consent::Interactive, &root, &trusted(), &typed).0);
        assert!(
            e.contains("shares its directory with an app that is not Google-signed"),
            "{e}"
        );
        assert!(!root.join("partitions").exists());
    }

    /// A Google-signed non-core APK sharing its dir with a skipped APK would be dropped with that dir: refused, nothing placed.
    #[test]
    fn placed_app_sharing_a_dir_with_a_skipped_apk_is_refused() {
        let mut apks = core();
        apks.push((
            ("system/product/app/Shared/Shared.apk", "com.example.shared"),
            CERT,
        ));
        apks.push((
            ("system/product/app/Shared/Other.apk", "com.example.other"),
            OTHER_CERT,
        ));
        let (_dir, pkg, root) = tree("placed-shared-dir", &apks, &[]);
        let typed = format!("I accept\n{}\n", pkg.display());
        let e = err(run(&Consent::Interactive, &root, &trusted(), &typed).0);
        assert!(
            e.contains("product/app/Shared/Shared.apk: shares its directory with an app that is not Google-signed"),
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

    /// Setup on an install running `abis` over a stand-in package whose GMS ships libraries for `built_for`: the result, the text, the data root.
    fn setup_native(
        name: &str,
        abis: &[&str],
        built_for: &[&str],
    ) -> (Result<Imported>, String, PathBuf) {
        let gms = native_apk(GMS.1, built_for);
        let (_dir, pkg, root) = tree(
            name,
            &[(GSF, CERT), (PLAY_STORE, CERT)],
            &[(GMS.0, &gms[..])],
        );
        let typed = format!("I accept\n{}\n", pkg.display());
        let (r, text) = run_on(abis, &Consent::Interactive, &root, &trusted(), &typed);
        (r, text, root)
    }

    #[test]
    fn x86_64_takes_an_x86_64_package() {
        let (r, text, _root) = setup_native("x86-own", &["x86_64"], &["x86_64"]);
        assert_eq!(r.expect("imported").placed.len(), 3);
        assert!(
            text.contains("runs native code for, preferred first: x86_64.\n"),
            "{text}"
        );
    }

    /// An arm64 package on a CPU of another ISA runs under the installed arm64 engine: the install's ABI list holds arm64-v8a.
    #[test]
    fn an_arm64_engine_takes_an_arm64_package() {
        for (name, abis, listed) in [
            (
                "riscv-engine",
                ["riscv64", "arm64-v8a"],
                "riscv64, arm64-v8a",
            ),
            ("x86-engine", ["x86_64", "arm64-v8a"], "x86_64, arm64-v8a"),
        ] {
            let (r, text, root) = setup_native(name, &abis, &["arm64-v8a"]);
            assert_eq!(r.expect("imported").placed.len(), 3, "{name}");
            assert!(
                text.contains(&format!("preferred first: {listed}.\n")),
                "{text}"
            );
            assert!(root.join("partitions").is_dir(), "{name}");
        }
    }

    /// The same package without the engine is refused by name, with the engine hint, before anything is written.
    #[test]
    fn a_package_for_no_abi_of_the_install_is_refused() {
        for (name, native) in [("riscv-none", "riscv64"), ("x86-none", "x86_64")] {
            let (r, _text, root) = setup_native(name, &[native], &["arm64-v8a", "armeabi-v7a"]);
            let e = err(r);
            assert!(
                e.contains(&format!("its native code is built for arm64-v8a, armeabi-v7a only, and this ATL install runs {native}")),
                "{e}"
            );
            assert!(e.contains("--with engine-arm64"), "{e}");
            assert!(!root.join("partitions").exists(), "{name}");
            assert!(!root.join("partitions.import").exists(), "{name}");
        }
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
                "atl",
                "atl-data-root",
                // reviewed: the leaf value crate (app_id, thiserror only); no socket
                "atl-platform-types",
                // reviewed: already a dependency of atl-data-root; main.rs reaches only its launcher entries (file writes), no bus or socket
                "atl-platform-host",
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
