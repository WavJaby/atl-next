// SPDX-License-Identifier: AGPL-3.0-or-later
//! Check 11, the launcher frames, over two apps linked here with resources. Every expected value is read off the fixture's sources below.
//! `launcher` (+ split `config.fr`): an adaptive icon (blue background, a green square at 36..72 of the 108 dp layer), a disabled activity-alias with its own literal label and unmasked red icon, a MAIN activity without LAUNCHER.
//! `bare`: no label and no icon anywhere but one drawable that does not inflate, so the class-name label and the default activity icon (both ways into it).
//! `launcher-boot`: the same app as atld's boot scan runs it (`--installed`, no `--launcher-icons`) -> no icon frame and `icons 0`: rendering is paid per install, never per start. Break `launcher-icons-boot` adds the flag to that run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

use super::{Gate, Show, parse_output, stage_dir};
use crate::atld_run::ApkTools;

pub(super) const BREAK_ICONS_BOOT: &str = "launcher-icons-boot";

const ICONS: &str = "--launcher-icons=256";
const PACKAGE: &str = "org.atl.fixture.launcher";
const BARE: &str = "org.atl.fixture.bare";
const SPLIT: &str = "config.fr";
const NS: &str = "xmlns:android=\"http://schemas.android.com/apk/res/android\"";
const BLUE: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const RED: [u8; 4] = [255, 0, 0, 255];

fn activity(tag: &str, name: &str, attrs: &str, launcher: bool) -> String {
    let category = if launcher {
        "<category android:name=\"android.intent.category.LAUNCHER\"/>"
    } else {
        ""
    };
    format!(
        "    <{tag} android:name=\"{name}\" android:exported=\"true\" {attrs}><intent-filter><action android:name=\"android.intent.action.MAIN\"/>{category}</intent-filter></{tag}>\n"
    )
}

fn manifest(package: &str, application: &str, body: &str) -> String {
    format!(
        "<manifest {NS} package=\"{package}\" android:versionCode=\"1\">\n  <uses-sdk android:minSdkVersion=\"24\" android:targetSdkVersion=\"34\"/>\n  <application android:hasCode=\"false\" {application}>\n{body}  </application>\n</manifest>\n"
    )
}

fn strings(label: &str) -> String {
    format!("<resources><string name=\"app_name\">{label}</string></resources>\n")
}

fn vector(dp: u32, path: &str, color: &str) -> String {
    format!(
        "<vector {NS} android:width=\"{dp}dp\" android:height=\"{dp}dp\" android:viewportWidth=\"{dp}\" android:viewportHeight=\"{dp}\"><path android:pathData=\"{path}\" android:fillColor=\"{color}\"/></vector>\n"
    )
}

/// `aapt2 compile` + `link` of `res` (path under res/, text) and `manifest`, signed; `split` = (config, file) splits those resources out as `split="config.<config>"`.
fn link_res(
    tools: &ApkTools,
    dir: &Path,
    manifest: &str,
    res: &[(&str, String)],
    split: Option<(&str, &Path)>,
) -> Result<PathBuf> {
    for (path, text) in res {
        let file = dir.join("res").join(path);
        std::fs::create_dir_all(file.parent().context("res path")?)?;
        std::fs::write(file, text)?;
    }
    let manifest_file = dir.join("AndroidManifest.xml");
    std::fs::write(&manifest_file, manifest)?;
    let compiled = dir.join("res.zip");
    crate::host_art::exec(
        Command::new(&tools.aapt2)
            .args(["compile", "--dir"])
            .arg(dir.join("res"))
            .arg("-o")
            .arg(&compiled),
        "aapt2 compile",
    )?;
    let apk = dir.join("app.apk");
    let mut link = Command::new(&tools.aapt2);
    link.arg("link")
        .arg(&compiled)
        .arg("--manifest")
        .arg(&manifest_file)
        .arg("-I")
        .arg(&tools.android_jar)
        .arg("-o")
        .arg(&apk);
    if let Some((config, file)) = split {
        let mut arg = file.as_os_str().to_owned();
        arg.push(format!(":{config}"));
        link.arg("--split").arg(arg);
    }
    crate::host_art::exec(&mut link, "aapt2 link")?;
    tools.signer.sign(&apk)?;
    if let Some((_, file)) = split {
        tools.signer.sign(file)?;
    }
    Ok(apk)
}

/// The decoded launcher lines of one run.
#[derive(Default)]
struct Launcher {
    /// class name -> enabled
    activities: BTreeMap<String, String>,
    /// class name -> locale -> quoted label
    labels: BTreeMap<String, BTreeMap<String, String>>,
    icons: BTreeMap<String, Vec<u8>>,
}

impl Launcher {
    fn read(decoded: &str) -> Result<Launcher> {
        let mut l = Launcher::default();
        for line in decoded.lines() {
            let mut f = line.splitn(3, ' ');
            let (Some(key), Some(name), Some(rest)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            let name = name.to_owned();
            match key {
                "launcher" => {
                    l.activities.insert(name, rest.to_owned());
                }
                "launcher-label" => {
                    let (locale, label) = rest.split_once(' ').context("launcher-label line")?;
                    l.labels
                        .entry(name)
                        .or_default()
                        .insert(locale.to_owned(), label.to_owned());
                }
                "launcher-icon" => {
                    ensure!(rest.len() % 2 == 0 && rest.is_ascii(), "launcher-icon hex");
                    let png = (0..rest.len())
                        .step_by(2)
                        .map(|i| u8::from_str_radix(&rest[i..i + 2], 16))
                        .collect::<Result<Vec<u8>, _>>()
                        .context("launcher-icon hex")?;
                    l.icons.insert(name, png);
                }
                _ => {}
            }
        }
        Ok(l)
    }
}

/// Width, height and RGBA pixels of a PNG.
fn pixels(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info()?;
    let mut buf = vec![0; reader.output_buffer_size().context("PNG size")?];
    let info = reader.next_frame(&mut buf)?;
    ensure!(
        info.color_type == png::ColorType::Rgba && info.bit_depth == png::BitDepth::Eight,
        "PNG {:?} {:?}, not RGBA8",
        info.color_type,
        info.bit_depth
    );
    buf.truncate(info.buffer_size());
    Ok((info.width, info.height, buf))
}

/// `png` is 256 x 256, something is opaque in it, and each (x, y) of `at` has its colour (None: transparent).
fn check_icon(png: Option<&Vec<u8>>, at: &[(u32, u32, Option<[u8; 4]>)]) -> Result<()> {
    let (w, h, rgba) = pixels(png.context("no icon")?)?;
    ensure!((w, h) == (256, 256), "icon {w}x{h}");
    ensure!(rgba.chunks(4).any(|p| p[3] != 0), "icon fully transparent");
    for &(x, y, want) in at {
        let i = ((y * w + x) * 4) as usize;
        let got = &rgba[i..i + 4];
        match want {
            Some(c) => ensure!(got == c, "pixel ({x},{y}) {got:?} != {c:?}"),
            None => ensure!(got[3] == 0, "pixel ({x},{y}) {got:?} not transparent"),
        }
    }
    Ok(())
}

impl Gate<'_> {
    /// One installer run over `dir`: its decoded launcher lines and its `icons` time.
    fn launcher_run(
        &self,
        area: &Path,
        options: &[&str],
        dir: &Path,
        name: &str,
    ) -> Result<(Launcher, u64)> {
        let options: Vec<String> = options.iter().map(|&o| o.to_owned()).collect();
        let lib = self.work.join(format!("{name}-lib"));
        let (run, frames, _) = self.run_options(area, &options, dir, &lib, Show::ALL)?;
        ensure!(run.ok, "{name}: installer {}: {}", run.status, run.stderr);
        let decoded = self
            .decode(&frames)?
            .map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
        let parsed = parse_output(&decoded, &run.stderr)?;
        println!(
            "{name}: frames {} bytes, launcher {} ms, icons {} ms",
            frames.len(),
            parsed.launcher_ms,
            parsed.icons_ms
        );
        Ok((Launcher::read(&decoded)?, parsed.icons_ms))
    }

    fn judge(&mut self, name: &str, result: Result<()>) {
        match result {
            Ok(()) => println!("{name}: PASS"),
            Err(e) => self.fail(name, format!("{e:#}")),
        }
    }

    pub(super) fn launcher(
        &mut self,
        tools: &ApkTools,
        area: &Path,
        icons_at_boot: bool,
    ) -> Result<()> {
        let fixture = self.work.join("fixture-launcher");
        std::fs::create_dir_all(&fixture)?;
        let split = fixture.join("split.apk");
        let body = [
            activity("activity", ".Main", "", true),
            activity(
                "activity-alias",
                ".Alias",
                "android:targetActivity=\".Main\" android:enabled=\"false\" android:label=\"Literal\" android:icon=\"@drawable/alias\"",
                true,
            ),
            activity("activity", ".Other", "", false),
        ]
        .concat();
        let apk = link_res(
            tools,
            &fixture,
            &manifest(
                PACKAGE,
                "android:label=\"@string/app_name\" android:icon=\"@mipmap/ic_launcher\"",
                &body,
            ),
            &[
                ("values/strings.xml", strings("Atl Fixture")),
                ("values-de/strings.xml", strings("Atl Vorrichtung")),
                ("values-en/strings.xml", strings("Atl English")),
                ("values-fr/strings.xml", strings("Atl Montage")),
                (
                    "values/colors.xml",
                    "<resources><color name=\"bg\">#FF0000FF</color></resources>\n".to_owned(),
                ),
                (
                    "mipmap-anydpi-v26/ic_launcher.xml",
                    format!(
                        "<adaptive-icon {NS}><background android:drawable=\"@color/bg\"/><foreground android:drawable=\"@drawable/fg\"/></adaptive-icon>\n"
                    ),
                ),
                (
                    "drawable/fg.xml",
                    vector(108, "M36,36h36v36h-36z", "#FF00FF00"),
                ),
                (
                    "drawable/alias.xml",
                    vector(48, "M0,0h48v48h-48z", "#FFFF0000"),
                ),
            ],
            Some(("fr", &split)),
        )?;
        let dir = self.work.join("launcher");
        stage_dir(&dir, &[(None, &apk), (Some(SPLIT), &split)])?;
        let main = format!("{PACKAGE}.Main");
        let alias = format!("{PACKAGE}.Alias");
        let want_activities = BTreeMap::from([
            (alias.clone(), "enabled=false".to_owned()),
            (main.clone(), "enabled=true".to_owned()),
        ]);
        let labels = |pairs: [&str; 4]| -> BTreeMap<String, String> {
            ["default", "de", "en", "fr"]
                .into_iter()
                .zip(pairs)
                .map(|(l, t)| (l.to_owned(), format!("\"{t}\"")))
                .collect()
        };
        let want_labels = BTreeMap::from([
            (alias.clone(), labels(["Literal"; 4])),
            (
                main.clone(),
                labels([
                    "Atl Fixture",
                    "Atl Vorrichtung",
                    "Atl English",
                    "Atl Montage",
                ]),
            ),
        ]);

        let (got, _) = self.launcher_run(area, &[ICONS], &dir, "launcher")?;
        let result = (|| {
            ensure!(
                got.activities == want_activities,
                "activities {:?}",
                got.activities
            );
            ensure!(got.labels == want_labels, "labels {:?}", got.labels);
            // the central 72 dp of a 108 dp layer fill the icon: the square's 36..72 dp land at 64..192 px; (128, 30) is background inside the mask, (0, 0) is outside its rounded corner
            check_icon(
                got.icons.get(&main),
                &[(128, 128, Some(GREEN)), (128, 30, Some(BLUE)), (0, 0, None)],
            )
            .context("adaptive icon")?;
            check_icon(
                got.icons.get(&alias),
                &[(128, 128, Some(RED)), (0, 0, Some(RED))],
            )
            .context("alias icon")
        })();
        self.judge("launcher", result);

        let boot: &[&str] = if icons_at_boot {
            &["--installed", ICONS]
        } else {
            &["--installed"]
        };
        let (got, icons_ms) = self.launcher_run(area, boot, &dir, "launcher-boot")?;
        let result = (|| {
            ensure!(
                got.icons.is_empty() && icons_ms == 0,
                "boot scan rendered {} icon(s), icons {icons_ms} ms",
                got.icons.len()
            );
            ensure!(got.labels == want_labels, "labels {:?}", got.labels);
            Ok(())
        })();
        self.judge("launcher-boot", result);

        let fixture = self.work.join("fixture-bare");
        let body = [
            activity("activity", ".NoIcon", "", true),
            activity(
                "activity",
                ".Broken",
                "android:icon=\"@drawable/broken\"",
                true,
            ),
        ]
        .concat();
        let apk = link_res(
            tools,
            &fixture,
            &manifest(BARE, "", &body),
            &[("drawable/broken.xml", format!("<not-a-drawable {NS}/>\n"))],
            None,
        )?;
        let dir = self.work.join("bare");
        stage_dir(&dir, &[(None, &apk)])?;
        let (got, _) = self.launcher_run(area, &[ICONS], &dir, "launcher-bare")?;
        let result = (|| {
            for class in ["NoIcon", "Broken"] {
                let name = format!("{BARE}.{class}");
                let want = BTreeMap::from([("default".to_owned(), format!("\"{name}\""))]);
                ensure!(
                    got.labels.get(&name) == Some(&want),
                    "labels {:?}",
                    got.labels
                );
                check_icon(got.icons.get(&name), &[]).with_context(|| name.clone())?;
            }
            ensure!(
                got.icons.get(&format!("{BARE}.NoIcon"))
                    == got.icons.get(&format!("{BARE}.Broken")),
                "the broken icon is not the default one"
            );
            Ok(())
        })();
        self.judge("launcher-bare", result);
        Ok(())
    }
}
