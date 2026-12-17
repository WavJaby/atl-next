// SPDX-License-Identifier: AGPL-3.0-or-later
//! Which licence a source file carries: its SPDX tag, else its notice read by fixed phrase rules.
//! No similarity matching: GPL-2 and GPL-3 notices differ by one digit, and a wrong answer is worse
//! than none. Anything the rules do not recognise is reported, never guessed.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

use crate::licenses::{PathLicence, Unlabelled, Upstream};
use crate::spdx;

/// Lines searched for the leading comment block that holds the notice.
const NOTICE_LINES: usize = 80;

#[derive(Debug, PartialEq)]
pub enum Identified {
    Tagged(String),
    Notice(String),
    /// No licence wording in the header: the upstream's `unlabelled` licence applies.
    NoNotice,
    /// Licence wording no rule recognises, an unknown exception, or more than one licence family.
    Unrecognised,
}

pub fn identify(text: &str) -> Identified {
    let n = normalize(&header(text));
    if let Some(tag) = spdx::tag_value(text, spdx::UPSTREAM_TAG_LINES) {
        return Identified::Tagged(no_secondary(tag, &n));
    }
    let mentions = [
        "licen",
        "public domain",
        "redistribut",
        "permission is hereby granted",
        "permission to use",
        // AGG 2.3's "Permission to copy, use, modify, sell and distribute this software is granted"
        "permission to copy",
        // SQLite's blessing: "The author disclaims copyright to this source code"
        "disclaims copyright",
        "gpl",
        // IJG's pointer to README.ijg names no licence
        "conditions of distribution and use",
    ];
    if !mentions.iter().any(|m| n.contains(m)) {
        return Identified::NoNotice;
    }
    // an id the SPDX list does not have (e.g. a notice saying "GPL version 2.1") is not a reading
    classify(&n)
        .filter(|id| ::spdx::Expression::parse(id).is_ok())
        .map_or(Identified::Unrecognised, |id| {
            Identified::Notice(no_secondary(&id, &n))
        })
}

/// MPL-2.0 Exhibit B ("Incompatible With Secondary Licenses") removes section 3.3's GPL compatibility: SPDX names that `MPL-2.0-no-copyleft-exception`, which no allow list carries.
/// Applied to tags too, so a file tagged plain `MPL-2.0` with the Exhibit B notice is not read as the compatible form.
fn no_secondary(id: &str, n: &str) -> String {
    if id == "MPL-2.0" && n.contains("incompatible with secondary licenses") {
        "MPL-2.0-no-copyleft-exception".to_owned()
    } else {
        id.to_owned()
    }
}

#[derive(clap::Args)]
pub struct Args {
    /// Upstream checkout to scan, as named under src/ (e.g. qemu, aosp/art).
    upstream: String,
    /// Only files under this directory of the checkout.
    #[arg(long, conflicts_with = "files")]
    under: Option<String>,
    /// Only the files listed in this file, one checkout-relative path per line (e.g. a build's compiled set); ids the runtime does not allow are then listed with their files.
    #[arg(long)]
    files: Option<std::path::PathBuf>,
    /// List every file that cannot be resolved (default: the first 10).
    #[arg(long)]
    list: bool,
}

/// Source files the scan reads; build files and docs carry no shipped code.
const SOURCE_EXTENSIONS: &[&str] = &[
    "c", "h", "cc", "cpp", "cxx", "hh", "hpp", "inc", "S", "s", "java", "kt", "rs", "go", "m", "mm",
];

pub fn run(root: &std::path::Path, args: &Args) -> Result<std::process::ExitCode> {
    use anyhow::Context;
    let sources = crate::sources::load(root)?;
    let licenses = crate::licenses::load(root, &sources.upstream_names())?;
    let all = sources.checkouts(None);
    let c = all
        .iter()
        .find(|c| c.dir.display().to_string() == args.upstream)
        .with_context(|| format!("no upstream {}", args.upstream))?;
    let checkout = atl_layout::Layout::of(root)?.locate(&c.dir).dir;
    let base = args
        .under
        .as_deref()
        .map_or(checkout.clone(), |u| checkout.join(u));
    anyhow::ensure!(
        base.is_dir(),
        "{} is not fetched (xtask fetch --execute)",
        base.display()
    );
    let upstream = licenses.upstream.get(&c.licence_key);
    let prefix = c.licence_prefix();
    let mut files = Vec::new();
    match &args.files {
        Some(list) => {
            let text = std::fs::read_to_string(list)
                .with_context(|| format!("read {}", list.display()))?;
            files.extend(
                text.lines()
                    .map(|l| checkout.join(l))
                    .filter(|p| is_source(p)),
            );
        }
        None => walk(&base, &mut files)?,
    }
    let mut refused = BTreeMap::<String, Vec<String>>::new();
    let (mut counts, mut failed) = (BTreeMap::<String, usize>::new(), Vec::new());
    for f in &files {
        let inside = f.strip_prefix(&checkout).unwrap_or(f);
        let rel = prefix.join(inside).display().to_string();
        let text = String::from_utf8_lossy(&std::fs::read(f)?).into_owned();
        let at = inside.parent().unwrap_or(std::path::Path::new(""));
        let unlabelled =
            || licenses.unlabelled(&c.licence_key, &prefix, &checkout, at, &mut |_| {});
        match resolve(&rel, &text, upstream, unlabelled) {
            Ok(id) => {
                if args.files.is_some() && !matches!(licenses.allows("runtime", &id), Ok(true)) {
                    refused.entry(id.clone()).or_default().push(rel.clone());
                }
                *counts.entry(id).or_default() += 1;
            }
            Err(e) => failed.push(format!("{e:#}")),
        }
    }
    for (id, n) in &counts {
        println!("licence: {n:6}  {id}");
    }
    for (id, paths) in &refused {
        println!("licence: not allowed in runtime: {id}: {}", paths.join(" "));
    }
    let shown = if args.list {
        failed.len()
    } else {
        failed.len().min(10)
    };
    for f in &failed[..shown] {
        println!("licence: unresolved  {f}");
    }
    println!(
        "licence: {} files under {}, {} resolved, {} unresolved",
        files.len(),
        base.display(),
        files.len() - failed.len(),
        failed.len()
    );
    Ok(if failed.is_empty() && refused.is_empty() {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    })
}

fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        // a symlink's target is scanned where it lives (or is outside the tree)
        if entry.file_type()?.is_symlink() {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != ".git") {
                walk(&path, out)?;
            }
        } else if is_source(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn is_source(path: &std::path::Path) -> bool {
    path.extension()
        .is_some_and(|e| SOURCE_EXTENSIONS.iter().any(|x| e == *x))
}

/// Licence of `path` (relative to its upstream's root: an AOSP file by its tree path) in an upstream: per-path entry (longest prefix) > SPDX tag > notice >
/// the `unlabelled` licence of its place (files with no notice only; `Licenses::unlabelled`, derived only when needed) > error.
pub fn resolve(
    path: &str,
    text: &str,
    upstream: Option<&Upstream>,
    unlabelled: impl FnOnce() -> Result<Unlabelled>,
) -> Result<String> {
    if let Some(entry) = upstream.and_then(|u| longest_prefix(&u.paths, path)) {
        return Ok(entry.licence.clone());
    }
    match identify(text) {
        Identified::Tagged(tag) => normalize_tag(&tag).map_err(|e| {
            anyhow::anyhow!(
                "{path}: SPDX tag `{tag}` is not a valid expression ({e}); add a `paths` entry"
            )
        }),
        Identified::Notice(e) => Ok(e),
        Identified::NoNotice => match unlabelled()? {
            Unlabelled::Licence(l) => Ok(l),
            Unlabelled::Missing(why) => {
                bail!(
                    "{path}: no licence notice, and {why}; add a `paths` entry for it in licenses.toml"
                )
            }
        },
        Identified::Unrecognised => {
            bail!(
                "{path}: licence notice not recognised; add a `paths` entry for it in licenses.toml"
            )
        }
    }
}

/// An upstream's tag as a strict SPDX expression: deprecated GNU ids spelled out (`GPL-2.0` ->
/// `GPL-2.0-only`, `GPL-2.0+` -> `GPL-2.0-or-later`, as the SPDX list defines them), operators in
/// upper case. Anything else that does not parse strictly is rejected.
pub(crate) fn normalize_tag(tag: &str) -> Result<String> {
    let spaced = tag.replace('(', " ( ").replace(')', " ) ");
    let words: Vec<String> = spaced
        .split_whitespace()
        .map(|w| match w.to_ascii_lowercase().as_str() {
            "or" => "OR".to_owned(),
            "and" => "AND".to_owned(),
            "with" => "WITH".to_owned(),
            _ => deprecated_gnu(w).unwrap_or_else(|| w.to_owned()),
        })
        .collect();
    let expr = words.join(" ").replace("( ", "(").replace(" )", ")");
    ::spdx::Expression::parse(&expr)?;
    Ok(expr)
}

fn deprecated_gnu(id: &str) -> Option<String> {
    let (core, plus) = id.strip_suffix('+').map_or((id, false), |c| (c, true));
    let family = ["AGPL-", "LGPL-", "GPL-"]
        .into_iter()
        .find(|f| core.starts_with(f))?;
    matches!(&core[family.len()..], "1.0" | "2.0" | "2.1" | "3.0")
        .then(|| format!("{core}-{}", if plus { "or-later" } else { "only" }))
}

fn longest_prefix<'a>(
    paths: &'a BTreeMap<String, PathLicence>,
    path: &str,
) -> Option<&'a PathLicence> {
    paths
        .iter()
        .filter(|(p, _)| path.starts_with(p.as_str()))
        .max_by_key(|(p, _)| p.len())
        .map(|(_, e)| e)
}

/// The leading comment block: comment and blank lines until the first code line. Inside a `/* */` block every line is comment, `*`-prefixed or not.
fn header(text: &str) -> String {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines().take(NOTICE_LINES) {
        let t = line.trim_start();
        if in_block {
            in_block = !t.contains("*/");
            out.push(t);
            continue;
        }
        // `#include` / `#define` are code; `# ` and `#!` are comments
        let hash_comment = t == "#" || t.starts_with("# ") || t.starts_with("#!");
        let comment = t.is_empty()
            || t.starts_with("/*")
            || t.starts_with('*')
            || t.starts_with("//")
            // NASM / GNU as comments (`.asm`, `.inc`)
            || t.starts_with(';')
            || hash_comment;
        // a generator's `#line 1 "x.rl"` (Ragel) above the notice it copied from its input, or `#pragma once` above the notice: no code, so not the header's end
        if t.starts_with("#line ") || t == "#pragma once" {
            continue;
        }
        // an include guard (`#ifndef X` / `#define X`), conditional or C++ linkage block above the first comment, e.g. Khronos' khrplatform.h, gl3.h; `#include` still ends the header
        let guard = ["#ifndef ", "#ifdef ", "#if ", "#define "]
            .iter()
            .any(|d| t.starts_with(d))
            || t == "#endif"
            || t == "extern \"C\" {";
        if guard && out.iter().all(|l| l.is_empty()) {
            continue;
        }
        if !comment {
            break;
        }
        // an opening `/*` whose block does not close on this line
        if let Some(rest) = t.strip_prefix("/*") {
            in_block = !rest.contains("*/");
        }
        out.push(t);
    }
    out.join("\n")
}

/// Lower case; letters, digits, `.` and `+` kept, everything else a word break; trailing dots dropped.
fn normalize(s: &str) -> String {
    let mapped: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '+' {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect();
    mapped
        .split_whitespace()
        .map(|w| w.trim_end_matches('.'))
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn classify(n: &str) -> Option<String> {
    let has = |p: &str| n.contains(p);
    // zstd's dual notice; zstd/LICENSE is BSD-3-Clause, COPYING GPL-2.0. Checked first: the family rules below would read only its "GPLv2"
    if has(
        "licensed under both the bsd style license found in the license file in the root directory of this source tree and the gplv2 found in the copying file in the root directory of this source tree you may select at your option one of the above listed licenses",
    ) {
        return Some("BSD-3-Clause OR GPL-2.0-only".to_owned());
    }
    // any other choice of licences: one family read from it would drop the other arms
    if has("at your option one of") || has("dual licensed") {
        return None;
    }
    let mut found = Vec::new();
    if has("apache license version 2.0") || has("apache license 2.0") {
        found.push("Apache-2.0".to_owned());
    }
    if let Some(gnu) = gnu_family(n) {
        found.push(gnu?);
    }
    if has("permission is hereby granted free of charge to any person obtaining a copy") {
        // Khronos' text grants rights to the "Materials" instead of the "Software": SPDX MIT-Khronos-old
        found.push(
            if has("associated documentation files the materials to deal in the materials") {
                "MIT-Khronos-old"
            } else {
                "MIT"
            }
            .to_owned(),
        );
    }
    if has(
        "permission to use copy modify and or distribute this software for any purpose with or without fee",
    ) || has(
        "permission to use copy modify and distribute this software for any purpose with or without fee",
    ) {
        found.push("ISC".to_owned());
    }
    if has("redistribution and use in source and binary forms") {
        found.push(
            if has("all advertising materials mentioning features") {
                if has("university of california") {
                    "BSD-4-Clause-UC"
                } else {
                    "BSD-4-Clause"
                }
            } else if has("neither the name")
                || has("may be used to endorse or promote products derived")
            {
                "BSD-3-Clause"
            } else {
                "BSD-2-Clause"
            }
            .to_owned(),
        );
    }
    if has(
        "permission is granted to anyone to use this software for any purpose including commercial applications",
    ) {
        found.push("Zlib".to_owned());
    }
    if has("public domain") {
        found.push("LicenseRef-Public-Domain".to_owned());
    }
    // MPL-2.0 Exhibit A, the notice the licence prescribes, without its leading "This" (Eigen's BDCSVD.h drops it); Exhibit B is `no_secondary`'s
    if has("source code form is subject to the terms of the mozilla public license v 2.0") {
        found.push("MPL-2.0".to_owned());
    }
    // Sun's fdlibm notice (external/fdlibm, FreeBSD msun): the grant sentence of the SPDX list's SunPro text; "Developed at SunSoft" is absent from some files (fdlibm.h), the grant never
    if has(
        "permission to use copy modify and distribute this software is freely granted provided that this notice is preserved",
    ) {
        found.push("SunPro".to_owned());
    }
    // HarfBuzz's "Old MIT" licence: the SPDX list's MIT-Modern-Variant text
    if has(
        "permission is hereby granted without written agreement and without license or royalty fees to use copy modify and distribute this software and its documentation for any purpose provided that the above copyright notice and the following two paragraphs appear in all copies of this software",
    ) {
        found.push("MIT-Modern-Variant".to_owned());
    }
    found.extend(pointer_notice(n));
    // one family, or nothing: dual or mixed notices go to a per-path entry
    match found.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// Notices that name their project's licence file instead of carrying a licence: each phrase is one project's own wording, so its id is what that project's licence file states.
fn pointer_notice(n: &str) -> Option<String> {
    let has = |p: &str| n.contains(p);
    // ICU 58+: icu/LICENSE is Unicode-3.0, and keeps code from ICU 1.8.1-57.1 (IBM's copyright) under the ICU License
    if has("license terms of use http www.unicode.org copyright.html")
        || has("license terms of use https www.unicode.org copyright.html")
    {
        return Some(if has("international business machines") {
            "Unicode-3.0 AND ICU".to_owned()
        } else {
            "Unicode-3.0".to_owned()
        });
    }
    // Chromium-family wording (pdfium; zlib's Chromium additions name Chromium's LICENSE); their LICENSE is BSD-3-Clause
    const CHROMIUM: &str =
        "use of this source code is governed by a bsd style license that can be found in the";
    if has(&format!("{CHROMIUM} license file"))
        || has(&format!(
            "{CHROMIUM} chromium source repository license file"
        ))
    {
        return Some("BSD-3-Clause".to_owned());
    }
    // WebM project wording (libwebp): webp/COPYING is BSD-3-Clause; the PATENTS file it also names is a separate patent grant (Apache-style, terminated by patent litigation over the code), which adds rights and restricts none of the copyright licence's, as Adobe's FreeType grant below
    if has(&format!(
        "{CHROMIUM} copying file in the root of the source tree an additional intellectual property rights grant can be found in the file patents"
    )) {
        return Some("BSD-3-Clause".to_owned());
    }
    // freetype/LICENSE.TXT: FTL or GPL-2.0 "(any later version can be used also)", the user's choice; Adobe's files add a patent grant to the same licence
    if has("freetype project license license.txt") {
        return Some("FTL OR GPL-2.0-or-later".to_owned());
    }
    // libjpeg-turbo/LICENSE.md: README.ijg's licence covers libjpeg's code and its modifications
    if has("for conditions of distribution and use see the accompanying readme.ijg file") {
        return Some("IJG".to_owned());
    }
    // zlib's files point at zlib.h; libjpeg-turbo's SIMD files at simd/nasm/jsimdext.inc: both carry the zlib licence
    if has("for conditions of distribution and use see copyright notice in zlib.h")
        || has("for conditions of distribution and use see copyright notice in jsimdext.inc")
    {
        return Some("Zlib".to_owned());
    }
    // png.h: PNG Reference Library License version 2 (libpng 1.6.36+), version 1 for the code of 0.5 through 1.6.35
    if has("this code is released under the libpng license") {
        return Some("libpng-2.0 AND Libpng".to_owned());
    }
    // fmt's headers point at format.h: MIT, plus an optional exception that only waives the notice in object code
    if has("for the license information refer to format.h") {
        return Some("MIT".to_owned());
    }
    // clap's (clap, clap_builder): names MIT itself; the crates' Cargo.toml offer `MIT OR Apache-2.0`, of which the notice picks MIT
    if has("licensed under the mit license see license or http opensource.org licenses mit") {
        return Some("MIT".to_owned());
    }
    // libogg's (Xiph) wording; Xiph's COPYING is BSD-3-Clause
    if has("governed by a bsd style source license included with this source in copying") {
        return Some("BSD-3-Clause".to_owned());
    }
    // modp_b64.h; modp_b64.cc carries BSD-3-Clause ("Neither the name of the modp.com ...")
    // (`_` is a word break after normalize)
    if has("released under bsd license see modp b64.c for details") {
        return Some("BSD-3-Clause".to_owned());
    }
    None
}

/// GNU family: None = not a GNU notice; Some(None) = a GNU notice the rules cannot pin down.
fn gnu_family(n: &str) -> Option<Option<String>> {
    const FAMILIES: [(&str, &str); 10] = [
        ("affero general public license", "AGPL"),
        ("lesser general public license", "LGPL"),
        ("library general public license", "LGPL"),
        ("gnu lgpl", "LGPL"),
        ("lgplv", "LGPL"),
        ("general public license", "GPL"),
        ("gnu gpl", "GPL"),
        ("gplv", "GPL"),
        (" gpl ", "GPL"),
        (" gpl", "GPL"),
    ];
    let padded = format!(" {n} ");
    let (pat, kind) = FAMILIES.iter().find(|(p, _)| padded.contains(p))?;
    let at = padded.find(pat).unwrap_or(0);
    Some(gnu_id(&padded, at, kind))
}

fn gnu_id(n: &str, at: usize, kind: &str) -> Option<String> {
    let (major, minor, plus) = version_after(&n[at..])?;
    let later = plus || n.contains("any later version") || n.contains("or later");
    // "version 2 … or version 3" is a choice of two, not "or later"
    if !later && n.contains("or version 3") {
        return None;
    }
    let ver = match (kind, major, minor) {
        ("LGPL", 2, None) => "2.0".to_owned(),
        (_, m, Some(mi)) => format!("{m}.{mi}"),
        (_, m, None) => format!("{m}.0"),
    };
    let base = format!("{kind}-{ver}-{}", if later { "or-later" } else { "only" });
    let exception = if n.contains("classpath exception") {
        Some("Classpath-exception-2.0")
    } else if n.contains("bison") && n.contains("special exception") {
        Some("Bison-exception-2.2")
    } else if n.contains("autoconf") && n.contains("exception") {
        Some(if major == 3 {
            "Autoconf-exception-3.0"
        } else {
            "Autoconf-exception-2.0"
        })
    } else if n.contains("gcc runtime library exception") {
        Some("GCC-exception-3.1")
    } else if n.contains("linux syscall note") || n.contains("normal system calls") {
        Some("Linux-syscall-note")
    } else if n.contains("exception") {
        return None; // an exception we cannot name
    } else {
        None
    };
    Some(match exception {
        Some(e) => format!("{base} WITH {e}"),
        None => base,
    })
}

/// First version after the family name: "version 2", "version 2.1", "v2", "gplv2+", "2+".
fn version_after(s: &str) -> Option<(u32, Option<u32>, bool)> {
    let words: Vec<&str> = s.split(' ').filter(|w| !w.is_empty()).take(40).collect();
    for (i, w) in words.iter().enumerate() {
        let candidate = if *w == "version" {
            words.get(i + 1).copied()
        } else {
            let bare = w
                .trim_start_matches("lgpl")
                .trim_start_matches("agpl")
                .trim_start_matches("gpl");
            bare.strip_prefix('v').or((i <= 3).then_some(bare))
        };
        if let Some(v) = candidate.and_then(parse_version) {
            return Some(v);
        }
    }
    None
}

fn parse_version(s: &str) -> Option<(u32, Option<u32>, bool)> {
    let (s, plus) = s.strip_suffix('+').map_or((s, false), |s| (s, true));
    let (major, minor) = match s.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let major: u32 = major.parse().ok().filter(|m| (1..=3).contains(m))?;
    let minor = match minor {
        Some(m) => Some(m.parse().ok().filter(|m: &u32| *m <= 1)?),
        None => None,
    };
    Some((major, minor, plus))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(text: &str) -> Identified {
        identify(text)
    }

    fn notice(id: &str) -> Identified {
        Identified::Notice(id.to_owned())
    }

    // Notice texts below are the licences' own recommended notices (FSF "How to apply", Apache
    // appendix, OSI templates) or verbatim upstream variants; each expected id is what that text states.

    #[test]
    fn fsf_gpl_notices_by_version() {
        let fsf = |v: u32| {
            format!(
                "/*\n * This program is free software; you can redistribute it and/or modify\n * it under the terms of the GNU General Public License as published by\n * the Free Software Foundation; either version {v} of the License, or\n * (at your option) any later version.\n */\n#include <x.h>\n"
            )
        };
        // the case similarity matching gets wrong: v2-or-later read as GPL-3.0+
        assert_eq!(id(&fsf(2)), notice("GPL-2.0-or-later"));
        assert_eq!(id(&fsf(3)), notice("GPL-3.0-or-later"));
    }

    #[test]
    fn qemu_short_notices() {
        let only = "/*\n * This work is licensed under the terms of the GNU GPL, version 2.  See\n * the COPYING file in the top-level directory.\n */\n";
        assert_eq!(id(only), notice("GPL-2.0-only"));
        let later = "/*\n * This work is licensed under the terms of the GNU GPL, version 2 or later.\n */\n";
        assert_eq!(id(later), notice("GPL-2.0-or-later"));
        assert_eq!(
            id("/* This code is licensed under the GNU GPL v2. */\n"),
            notice("GPL-2.0-only")
        );
        assert_eq!(
            id("// Licensed under GPLv2+\nint x;\n"),
            notice("GPL-2.0-or-later")
        );
    }

    #[test]
    fn lgpl_notices() {
        let lgpl21 = "/*\n * This library is free software; you can redistribute it and/or\n * modify it under the terms of the GNU Lesser General Public\n * License as published by the Free Software Foundation; either\n * version 2.1 of the License, or (at your option) any later version.\n */\n";
        assert_eq!(id(lgpl21), notice("LGPL-2.1-or-later"));
        let lgpl2 = "/* GNU Library General Public License as published by the Free Software Foundation; version 2. */\n";
        assert_eq!(id(lgpl2), notice("LGPL-2.0-only"));
    }

    #[test]
    fn classpath_and_unknown_exceptions() {
        let oracle = "/*\n * This code is free software; you can redistribute it and/or modify it\n * under the terms of the GNU General Public License version 2 only, as\n * published by the Free Software Foundation.  Oracle designates this\n * particular file as subject to the \"Classpath\" exception as provided\n * by Oracle in the LICENSE file that accompanied this code.\n */\n";
        assert_eq!(
            id(oracle),
            notice("GPL-2.0-only WITH Classpath-exception-2.0")
        );
        let odd = "/* GNU General Public License version 2. As a special exception, you may link with Foo. */\n";
        assert_eq!(id(odd), Identified::Unrecognised);
    }

    #[test]
    fn permissive_notices() {
        let apache = "/*\n * Licensed under the Apache License, Version 2.0 (the \"License\");\n * you may not use this file except in compliance with the License.\n */\n";
        assert_eq!(id(apache), notice("Apache-2.0"));
        let mit = "/* Permission is hereby granted, free of charge, to any person obtaining a copy of this software */\n";
        assert_eq!(id(mit), notice("MIT"));
        let isc = "/* Permission to use, copy, modify, and/or distribute this software for any purpose with or without fee is hereby granted */\n";
        assert_eq!(id(isc), notice("ISC"));
        let bsd = |extra: &str| {
            format!(
                "/* Redistribution and use in source and binary forms, with or without modification, are permitted provided that {extra} */\n"
            )
        };
        assert_eq!(id(&bsd("conditions are met")), notice("BSD-2-Clause"));
        assert_eq!(
            id(&bsd("Neither the name of the project")),
            notice("BSD-3-Clause")
        );
        assert_eq!(
            id(&bsd(
                "All advertising materials mentioning features ... University of California"
            )),
            notice("BSD-4-Clause-UC")
        );
    }

    #[test]
    fn tag_first_none_and_ambiguous() {
        assert_eq!(
            id("// SPDX-License-Identifier: MIT\n/* GNU GPL v2 */\n"),
            Identified::Tagged("MIT".into())
        );
        assert_eq!(
            id("/*\n * Copyright (c) 2010 Someone\n */\n#include <x.h>\n"),
            Identified::NoNotice
        );
        let dual = "/* Licensed under the Apache License, Version 2.0, or the GNU GPL v2 */\n";
        assert_eq!(id(dual), Identified::Unrecognised);
        assert_eq!(
            id("/* Licensed under the Foo Public License */\n"),
            Identified::Unrecognised
        );
        // there is no GPL 2.1 (only LGPL 2.1): a mistaken notice is not turned into an id
        let no_such = "/* GNU General Public License version 2.1 or any later version */\n";
        assert_eq!(id(no_such), Identified::Unrecognised);
    }

    // Verbatim headers of AOSP external/* files at the pinned tag; each expected id is what the project's own licence file states for that notice.

    #[test]
    fn icu_notices() {
        // icu4c/source/common/uloc.cpp
        let ibm = "// © 2016 and later: Unicode, Inc. and others.\n// License & terms of use: http://www.unicode.org/copyright.html\n/*\n**********************************************************************\n*   Copyright (C) 1997-2016, International Business Machines\n*   Corporation and others.  All Rights Reserved.\n**********************************************************************\n*/\n#include \"x.h\"\n";
        assert_eq!(id(ibm), notice("Unicode-3.0 AND ICU"));
        let new = "// © 2016 and later: Unicode, Inc. and others.\n// License & terms of use: http://www.unicode.org/copyright.html\n#include \"x.h\"\n";
        assert_eq!(id(new), notice("Unicode-3.0"));
    }

    #[test]
    fn chromium_style_pointer() {
        // pdfium/core/fxcrt/fx_string.cpp
        let pdfium = "// Copyright 2017 The PDFium Authors\n// Use of this source code is governed by a BSD-style license that can be\n// found in the LICENSE file.\n\n// Original code copyright 2014 Foxit Software Inc. http://www.foxitsoftware.com\n\n#include \"core/fxcrt/fx_string.h\"\n";
        assert_eq!(id(pdfium), notice("BSD-3-Clause"));
        // webp/src/dsp/dec.c: COPYING is BSD-3-Clause, PATENTS a separate patent grant
        let webp = "// Copyright 2010 Google Inc. All Rights Reserved.\n//\n// Use of this source code is governed by a BSD-style license\n// that can be found in the COPYING file in the root of the source\n// tree. An additional intellectual property rights grant can be found\n// in the file PATENTS. All contributing project authors may\n// be found in the AUTHORS file in the root of the source tree.\n// -----------------------------------------------------------------------------\n";
        assert_eq!(id(webp), notice("BSD-3-Clause"));
    }

    #[test]
    fn harfbuzz_old_mit() {
        // harfbuzz_ng/src/hb-buffer.cc
        let hb = "/*\n * Copyright © 1998-2004  David Turner and Werner Lemberg\n *\n *  This is part of HarfBuzz, a text shaping library.\n *\n * Permission is hereby granted, without written agreement and without\n * license or royalty fees, to use, copy, modify, and distribute this\n * software and its documentation for any purpose, provided that the\n * above copyright notice and the following two paragraphs appear in\n * all copies of this software.\n *\n * IN NO EVENT SHALL THE COPYRIGHT HOLDER BE LIABLE TO ANY PARTY FOR\n * DIRECT, INDIRECT, SPECIAL, INCIDENTAL, OR CONSEQUENTIAL DAMAGES\n */\n\n#include \"hb-buffer.hh\"\n";
        assert_eq!(id(hb), notice("MIT-Modern-Variant"));
    }

    #[test]
    fn freetype_dual_licence() {
        // freetype/src/base/ftobjs.c
        let ft = "/****************************************************************************\n *\n * ftobjs.c\n *\n * Copyright (C) 1996-2023 by\n * David Turner, Robert Wilhelm, and Werner Lemberg.\n *\n * This file is part of the FreeType project, and may only be used,\n * modified, and distributed under the terms of the FreeType project\n * license, LICENSE.TXT.  By continuing to use, modify, or distribute\n * this file you indicate that you have read the license and\n * understand and accept it fully.\n *\n */\n\n\n#include <freetype/ftlist.h>\n";
        // GPL-2.0-or-later, never -only: "any later version can be used also"
        assert_eq!(id(ft), notice("FTL OR GPL-2.0-or-later"));
    }

    #[test]
    fn zstd_dual_licence() {
        // zstd/lib/common/zstd_internal.h; read as plain GPL-2.0-only before, from its "GPLv2" alone
        let zstd = "/*\n * Copyright (c) Meta Platforms, Inc. and affiliates.\n * All rights reserved.\n *\n * This source code is licensed under both the BSD-style license (found in the\n * LICENSE file in the root directory of this source tree) and the GPLv2 (found\n * in the COPYING file in the root directory of this source tree).\n * You may select, at your option, one of the above-listed licenses.\n */\n\n#ifndef ZSTD_CCOMMON_H_MODULE\n";
        assert_eq!(id(zstd), notice("BSD-3-Clause OR GPL-2.0-only"));
        // another choice no rule names is not read as its one recognised arm
        let other = "/*\n * This source code is licensed under both the Foo license and the GPLv2.\n * You may select, at your option, one of the above-listed licenses.\n */\n";
        assert_eq!(id(other), Identified::Unrecognised);
    }

    #[test]
    fn libjpeg_turbo_ijg() {
        // libjpeg-turbo/jdapimin.c
        let ijg = "/*\n * jdapimin.c\n *\n * This file was part of the Independent JPEG Group's software:\n * Copyright (C) 1994-1998, Thomas G. Lane.\n * libjpeg-turbo Modifications:\n * Copyright (C) 2016, 2022, D. R. Commander.\n * For conditions of distribution and use, see the accompanying README.ijg\n * file.\n */\n";
        assert_eq!(id(ijg), notice("IJG"));
    }

    #[test]
    fn asm_and_chromium_variants() {
        // libjpeg-turbo/simd/x86_64/jsimdcpu.asm: `;` comments, the pointer on line 10
        let asm = ";\n; jsimdcpu.asm - SIMD instruction support check\n;\n; Copyright 2009 Pierre Ossman <ossman@cendio.se> for Cendio AB\n; Copyright (C) 2016, D. R. Commander.\n;\n; Based on\n; x86 SIMD extension for IJG JPEG library\n; Copyright (C) 1999-2006, MIYASAKA Masaru.\n; For conditions of distribution and use, see copyright notice in jsimdext.inc\n;\n\n%include \"jsimdext.inc\"\n";
        assert_eq!(id(asm), notice("Zlib"));
        // zlib/adler32_simd.c
        let chromium = "/* adler32_simd.c\n *\n * Copyright 2017 The Chromium Authors\n * Use of this source code is governed by a BSD-style license that can be\n * found in the Chromium source repository LICENSE file.\n */\n";
        assert_eq!(id(chromium), notice("BSD-3-Clause"));
    }

    #[test]
    fn block_comment_lines_without_a_star() {
        // lzma/C/LzmaDec.c: the notice is the block's second line, not `*`-prefixed
        let lzma = "/* LzmaDec.c -- LZMA Decoder\n2023-04-07 : Igor Pavlov : Public domain */\n\n#include \"Precomp.h\"\n";
        assert_eq!(id(lzma), notice("LicenseRef-Public-Domain"));
        // the block ends at `*/`: a notice after the code that follows is not read
        let after = "/* x.c\nno notice here */\nint x;\n/* Public domain */\n";
        assert_eq!(id(after), Identified::NoNotice);
    }

    #[test]
    fn ragel_line_directive_above_the_notice() {
        // harfbuzz_ng/src/hb-number-parser.hh (abridged): Ragel's `#line` first, the .rl's notice below it
        let ragel = "#line 1 \"hb-number-parser.rl\"\n/*\n * Copyright © 2019  Ebrahim Byagowi\n *\n *  This is part of HarfBuzz, a text shaping library.\n *\n * Permission is hereby granted, without written agreement and without\n * license or royalty fees, to use, copy, modify, and distribute this\n * software and its documentation for any purpose, provided that the\n * above copyright notice and the following two paragraphs appear in\n * all copies of this software.\n */\n\n#ifndef HB_NUMBER_PARSER_HH\n";
        assert_eq!(id(ragel), notice("MIT-Modern-Variant"));
        // a `#line` is skipped, not a comment: code after it still ends the header
        let code = "#line 1 \"x.rl\"\n#include \"x.h\"\n/* Public domain */\n";
        assert_eq!(id(code), Identified::NoNotice);
    }

    #[test]
    fn agg_notice_is_a_notice() {
        // pdfium/third_party/agg23/agg_array.h: a licence no rule names, never "no notice" (which would take the project default)
        let agg = "\n//----------------------------------------------------------------------------\n// Anti-Grain Geometry - Version 2.3\n// Copyright (C) 2002-2005 Maxim Shemanarev (http://www.antigrain.com)\n//\n// Permission to copy, use, modify, sell and distribute this software\n// is granted provided this copyright notice appears in all copies.\n// This software is provided \"as is\" without express or implied\n// warranty, and with no claim as to its suitability for any purpose.\n//\n";
        assert_eq!(id(agg), Identified::Unrecognised);
        // sqlite3.h: the blessing in place of a notice
        let sqlite = "/*\n** 2001-09-15\n**\n** The author disclaims copyright to this source code.  In place of\n** a legal notice, here is a blessing:\n**\n**    May you do good and not evil.\n*/\n";
        assert_eq!(id(sqlite), Identified::Unrecognised);
    }

    #[test]
    fn pragma_once_above_the_notice() {
        // libbase/include/android-base/no_destructor.h (abridged)
        let base = "#pragma once\n\n/*\n * Copyright (C) 2019 The Android Open Source Project\n *\n * Licensed under the Apache License, Version 2.0 (the \"License\");\n */\n\n#include <utility>\n";
        assert_eq!(id(base), notice("Apache-2.0"));
    }

    #[test]
    fn include_guard_above_the_khronos_notice() {
        // frameworks/native/opengl/include/KHR/khrplatform.h (abridged)
        let khr = "#ifndef __khrplatform_h_\n#define __khrplatform_h_\n\n/*\n** Copyright (c) 2008-2009 The Khronos Group Inc.\n**\n** Permission is hereby granted, free of charge, to any person obtaining a\n** copy of this software and/or associated documentation files (the\n** \"Materials\"), to deal in the Materials without restriction, including\n*/\n";
        assert_eq!(id(khr), notice("MIT-Khronos-old"));
        // frameworks/native/opengl/include/GLES3/gl3.h (abridged): C++ linkage block before the notice
        let gl3 = "#ifndef __gl3_h_\n#define __gl3_h_ 1\n\n#ifdef __cplusplus\nextern \"C\" {\n#endif\n\n/*\n** Copyright (c) 2013-2017 The Khronos Group Inc.\n**\n** Permission is hereby granted, free of charge, to any person obtaining a\n** copy of this software and/or associated documentation files (the\n** \"Materials\"), to deal in the Materials without restriction, including\n*/\n";
        assert_eq!(id(gl3), notice("MIT-Khronos-old"));
    }

    #[test]
    fn sun_fdlibm_notice() {
        // external/fdlibm/e_acos.c and fdlibm.h (the latter without the SunSoft line), verbatim
        let acos = "/* @(#)e_acos.c 1.3 95/01/18 */\n/*\n * ====================================================\n * Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.\n *\n * Developed at SunSoft, a Sun Microsystems, Inc. business.\n * Permission to use, copy, modify, and distribute this\n * software is freely granted, provided that this notice \n * is preserved.\n * ====================================================\n */\n";
        let h = "/* @(#)fdlibm.h 1.5 04/04/22 */\n/*\n * ====================================================\n * Copyright (C) 2004 by Sun Microsystems, Inc. All rights reserved.\n *\n * Permission to use, copy, modify, and distribute this\n * software is freely granted, provided that this notice \n * is preserved.\n * ====================================================\n */\n";
        assert_eq!(id(acos), notice("SunPro"));
        assert_eq!(id(h), notice("SunPro"));
        // ISC's grant shares the opening words and stays ISC
        let isc = "/*\n * Permission to use, copy, modify, and distribute this software for any\n * purpose with or without fee is hereby granted.\n */\n";
        assert_eq!(id(isc), notice("ISC"));
    }

    #[test]
    fn clap_mit_notice() {
        // external/rust/android-crates-io/crates/clap/src/lib.rs
        let clap = "// Copyright ⓒ 2015-2016 Kevin B. Knapp and [`clap-rs` contributors](https://github.com/clap-rs/clap/graphs/contributors).\n// Licensed under the MIT license\n// (see LICENSE or <http://opensource.org/licenses/MIT>) All files in the project carrying such\n// notice may not be copied, modified, or distributed except according to those terms.\n\n//! > **Command Line Argument Parser for Rust**\n";
        assert_eq!(id(clap), notice("MIT"));
    }

    #[test]
    fn more_pointer_notices() {
        // icu4c/source/common/emojiprops.cpp: https
        let icu = "// © 2021 and later: Unicode, Inc. and others.\n// License & terms of use: https://www.unicode.org/copyright.html\n\n// emojiprops.cpp\n";
        assert_eq!(id(icu), notice("Unicode-3.0"));
        // freetype/src/psaux/psarrst.c (Adobe), abridged after the licence sentence
        let adobe = "/****************************************************************************\n *\n * psarrst.c\n *\n * Copyright 2007-2013 Adobe Systems Incorporated.\n *\n * This software, and all works of authorship, whether in source or\n * object code form as indicated by the copyright notice(s) included\n * herein (collectively, the \"Work\") is made available, and may only be\n * used, modified, and distributed under the FreeType Project License,\n * LICENSE.TXT.  Additionally, subject to the terms and conditions of the\n * FreeType Project License, each contributor to the Work hereby grants\n */\n";
        assert_eq!(id(adobe), notice("FTL OR GPL-2.0-or-later"));
        // zlib/adler32.c
        let zlib = "/* adler32.c -- compute the Adler-32 checksum of a data stream\n * Copyright (C) 1995-2011, 2016 Mark Adler\n * For conditions of distribution and use, see copyright notice in zlib.h\n */\n\n/* @(#) $Id$ */\n\n#include \"zutil.h\"\n";
        assert_eq!(id(zlib), notice("Zlib"));
        // libjpeg-turbo/jsimd.h
        let simd = "/*\n * jsimd.h\n *\n * Copyright 2009 Pierre Ossman <ossman@cendio.se> for Cendio AB\n *\n * Based on the x86 SIMD extension for IJG JPEG library,\n * Copyright (C) 1999-2006, MIYASAKA Masaru.\n * For conditions of distribution and use, see copyright notice in jsimdext.inc\n *\n */\n";
        assert_eq!(id(simd), notice("Zlib"));
        // libpng/png.c
        let png = "\n/* png.c - location for general purpose libpng functions\n *\n * Copyright (c) 2018-2024 Cosmin Truta\n *\n * This code is released under the libpng license.\n * For conditions of distribution and use, see the disclaimer\n * and license in png.h\n */\n\n#include \"pngpriv.h\"\n";
        assert_eq!(id(png), notice("libpng-2.0 AND Libpng"));
        // fmtlib/include/fmt/base.h
        let fmt = "// Formatting library for C++ - the base API for char/UTF-8\n//\n// Copyright (c) 2012 - present, Victor Zverovich\n// All rights reserved.\n//\n// For the license information refer to format.h.\n\n#ifndef FMT_BASE_H_\n";
        assert_eq!(id(fmt), notice("MIT"));
        // speex/include/speex/speexdsp_types.h (from libogg)
        let ogg = "/* speexdsp_types.h taken from libogg */\n/********************************************************************\n *                                                                  *\n * THIS FILE IS PART OF THE OggVorbis SOFTWARE CODEC SOURCE CODE.   *\n * USE, DISTRIBUTION AND REPRODUCTION OF THIS LIBRARY SOURCE IS     *\n * GOVERNED BY A BSD-STYLE SOURCE LICENSE INCLUDED WITH THIS SOURCE *\n * IN 'COPYING'. PLEASE READ THESE TERMS BEFORE DISTRIBUTING.       *\n *                                                                  *\n ********************************************************************/\n";
        assert_eq!(id(ogg), notice("BSD-3-Clause"));
        // modp_b64/modp_b64/modp_b64.h
        let modp = "/**\n * \\file\n * <PRE>\n * High performance base64 encoder / decoder\n *\n * Copyright &copy; 2005, 2006, Nick Galbreath -- nickg [at] modp [dot] com\n * All rights reserved.\n *\n * Released under bsd license.  See modp_b64.c for details.\n * </pre>\n */\n";
        assert_eq!(id(modp), notice("BSD-3-Clause"));
    }

    #[test]
    fn mpl_exhibit_a_and_b() {
        // eigen/Eigen/Core
        let eigen = "// This file is part of Eigen, a lightweight C++ template library\n// for linear algebra.\n//\n// Copyright (C) 2008 Gael Guennebaud <gael.guennebaud@inria.fr>\n// Copyright (C) 2007-2011 Benoit Jacob <jacob.benoit.1@gmail.com>\n//\n// This Source Code Form is subject to the terms of the Mozilla\n// Public License v. 2.0. If a copy of the MPL was not distributed\n// with this file, You can obtain one at http://mozilla.org/MPL/2.0/.\n\n#ifndef EIGEN_CORE_H\n";
        assert_eq!(id(eigen), notice("MPL-2.0"));
        // eigen/Eigen/src/SVD/BDCSVD.h (abridged): Exhibit A without "This"
        let bdcsvd = "// This file is part of Eigen, a lightweight C++ template library\n// for linear algebra.\n//\n// Copyright (C) 2014-2017 Gael Guennebaud <gael.guennebaud@inria.fr>\n//\n// Source Code Form is subject to the terms of the Mozilla\n// Public License v. 2.0. If a copy of the MPL was not distributed\n// with this file, You can obtain one at http://mozilla.org/MPL/2.0/.\n\n#ifndef EIGEN_BDCSVD_H\n";
        assert_eq!(id(bdcsvd), notice("MPL-2.0"));
        // MPL-2.0 Exhibit B, verbatim from the licence text, under Exhibit A: never the GPL-compatible form
        let exhibit_b = "/* This Source Code Form is subject to the terms of the Mozilla Public\n * License, v. 2.0. If a copy of the MPL was not distributed with this\n * file, You can obtain one at http://mozilla.org/MPL/2.0/.\n *\n * This Source Code Form is \"Incompatible With Secondary Licenses\", as\n * defined by the Mozilla Public License, v. 2.0. */\n";
        assert_eq!(id(exhibit_b), notice("MPL-2.0-no-copyleft-exception"));
        let tagged = format!("// SPDX-License-Identifier: MPL-2.0\n{exhibit_b}");
        assert_eq!(
            id(&tagged),
            Identified::Tagged("MPL-2.0-no-copyleft-exception".into())
        );
    }

    #[test]
    fn no_notice_takes_the_checkout_default_or_fails_with_its_reason() {
        let bare = "#pragma once\n#define X 1\n";
        let default = Unlabelled::Licence("Apache-2.0".into());
        assert_eq!(
            resolve("a/x.h", bare, None, || Ok(default.clone())).unwrap(),
            "Apache-2.0"
        );
        let why =
            Unlabelled::Missing("external/x's Android.bp declares several licence kinds".into());
        let e = format!(
            "{:#}",
            resolve("a/x.h", bare, None, || Ok(why)).unwrap_err()
        );
        assert!(
            e.contains("a/x.h: no licence notice, and external/x's"),
            "{e}"
        );
        // the default never overrides a notice, and is not even derived for one
        let mit =
            "/* Permission is hereby granted, free of charge, to any person obtaining a copy */\n";
        let underived = || -> Result<Unlabelled> { panic!("derived for a file with a notice") };
        assert_eq!(resolve("a/y.c", mit, None, underived).unwrap(), "MIT");
    }

    #[test]
    fn include_lines_end_the_header() {
        // the notice after code is not the file's header notice
        assert_eq!(
            id("#include <a.h>\n/* GNU GPL v2 */\n"),
            Identified::NoNotice
        );
    }

    #[test]
    fn upstream_tags_normalized() {
        // deprecated ids as the SPDX list defines them; operators are case-insensitive in the spec
        let n = |t: &str| normalize_tag(t).unwrap();
        assert_eq!(
            n("GPL-2.0 WITH Linux-syscall-note"),
            "GPL-2.0-only WITH Linux-syscall-note"
        );
        assert_eq!(n("GPL-2.0+"), "GPL-2.0-or-later");
        assert_eq!(n("(LGPL-2.1 or MIT)"), "(LGPL-2.1-only OR MIT)");
        assert_eq!(n("GPL-2.0-or-later"), "GPL-2.0-or-later");
        assert!(normalize_tag("MIT CC0-1.0").is_err());
    }

    #[test]
    fn identified_ids_are_valid_spdx() {
        for e in [
            "GPL-2.0-only WITH Classpath-exception-2.0",
            "LGPL-2.1-or-later",
            "BSD-4-Clause-UC",
            "GPL-3.0-or-later WITH Bison-exception-2.2",
            "LicenseRef-Public-Domain",
            "MPL-2.0-no-copyleft-exception",
        ] {
            assert!(::spdx::Expression::parse(e).is_ok(), "{e}");
        }
    }
}
