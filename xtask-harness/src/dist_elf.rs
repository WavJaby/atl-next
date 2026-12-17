// SPDX-License-Identifier: AGPL-3.0-or-later
//! The ELF facts `cargo xtask dist` reads from each file of an install tree (what it links against, what it is called, its run path, the newest glibc it needs) and its one in-place edit: replacing a build-dir run path.

use anyhow::{Context, Result, bail, ensure};
use object::read::elf::ElfFile64;
use object::{Endianness, elf};

use xtask::isa_gate;

/// A DT_RUNPATH / DT_RPATH string: its text and where it sits in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPath {
    pub text: String,
    /// File offset of the string's first byte (inside `.dynstr`).
    at: usize,
}

impl RunPath {
    /// Whether any entry names an absolute directory: a build dir's path, which exists on no install.
    pub fn is_absolute(&self) -> bool {
        self.text.split(':').any(|e| e.starts_with('/'))
    }
}

/// What a 64-bit ELF links against, is called, and needs from glibc.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub needed: Vec<String>,
    pub soname: Option<String>,
    pub runpath: Option<RunPath>,
    /// The newest `GLIBC_x.y` among its versioned undefined symbols (`GLIBC_PRIVATE` is no version); the symbol that needs it, for a message.
    pub glibc: Option<(Vec<u32>, String)>,
}

/// Whether `data` starts with the ELF magic (any class): the files `llvm-strip` takes.
pub fn is_elf(data: &[u8]) -> bool {
    data.starts_with(&elf::ELFMAG)
}

/// The facts of 64-bit ELF `data`; None for any other file (hosts are 64-bit, arches.toml; a 32-bit guest library has no part in the host's needs).
pub fn facts(data: &[u8]) -> Result<Option<Facts>> {
    let Ok(file) = ElfFile64::<Endianness>::parse(data) else {
        return Ok(None);
    };
    let table = file
        .elf_section_table()
        .dynamic_table(file.endian(), data)
        .context("dynamic section")?;
    let mut facts = Facts::default();
    for d in &table {
        if ![
            elf::DT_NEEDED,
            elf::DT_SONAME,
            elf::DT_RUNPATH,
            elf::DT_RPATH,
        ]
        .contains(&d.tag)
        {
            continue;
        }
        let bytes = table.string(d)?;
        let text = String::from_utf8_lossy(bytes).into_owned();
        if d.tag == elf::DT_NEEDED {
            facts.needed.push(text);
        } else if d.tag == elf::DT_SONAME {
            facts.soname = Some(text);
        } else {
            // the slice is the file's own bytes: its distance from the start is the string's file offset
            let at = bytes.as_ptr() as usize - data.as_ptr() as usize;
            facts.runpath = Some(RunPath { text, at });
        }
    }
    let mut newest: Option<(Vec<u32>, String)> = None;
    for need in isa_gate::glibc_needs(&file, data).context("version needs")? {
        let Some(v) = isa_gate::glibc_version(&need.version)? else {
            continue;
        };
        if newest.as_ref().is_none_or(|(n, _)| v > *n) {
            newest = Some((v, format!("{}@{}", need.symbol, need.version)));
        }
    }
    facts.glibc = newest;
    Ok(Some(facts))
}

/// The first section a stripped file has none of (`.symtab` unless `keep_symtab`, `.debug_*`); None for a stripped file, or a file that is no 64-bit ELF.
pub fn unstripped(data: &[u8], keep_symtab: bool) -> Option<String> {
    use object::{Object as _, ObjectSection as _};
    let file = ElfFile64::<Endianness>::parse(data).ok()?;
    file.sections()
        .filter_map(|s| s.name().ok())
        .find(|n| (*n == ".symtab" && !keep_symtab) || n.starts_with(".debug_"))
        .map(str::to_owned)
}

/// Replaces `runpath` in `data` by `new`, NUL-padded to the old length: the file keeps its layout, so no section moves. A longer string needs a layout change this does not do.
pub fn set_runpath(data: &mut [u8], runpath: &RunPath, new: &str) -> Result<()> {
    ensure!(
        new.len() <= runpath.text.len(),
        "run path `{new}` is longer than the `{}` it replaces",
        runpath.text
    );
    let old = data
        .get_mut(runpath.at..runpath.at + runpath.text.len() + 1)
        .context("run path outside the file")?;
    ensure!(
        old[..runpath.text.len()] == *runpath.text.as_bytes() && old[runpath.text.len()] == 0,
        "the run path string moved"
    );
    old.fill(0);
    old[..new.len()].copy_from_slice(new.as_bytes());
    Ok(())
}

/// `$ORIGIN`-relative path from the directory `from` to `to`, both relative to one root (`lib/atl/bin`, `lib/atl/art/lib64` -> `$ORIGIN/../art/lib64`).
pub fn origin_path(from: &str, to: &str) -> Result<String> {
    let (from, to): (Vec<&str>, Vec<&str>) = (from.split('/').collect(), to.split('/').collect());
    ensure!(
        !from
            .iter()
            .chain(&to)
            .any(|c| c.is_empty() || *c == ".." || *c == "."),
        "origin_path wants plain relative paths, got `{}` and `{}`",
        from.join("/"),
        to.join("/")
    );
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts = vec!["$ORIGIN"];
    parts.extend(std::iter::repeat_n("..", from.len() - common));
    parts.extend(&to[common..]);
    Ok(parts.join("/"))
}

/// The run path a file of the tree at `file` gets in place of an absolute one: its directory's way to `lib_dir`.
pub fn relative_runpath(file: &str, lib_dir: &str) -> Result<String> {
    let Some((dir, _)) = file.rsplit_once('/') else {
        bail!("{file} sits at the root of the tree: no directory to take $ORIGIN from");
    };
    origin_path(dir, lib_dir)
}

#[cfg(test)]
pub(crate) mod fixture {
    //! A small ELF64 little-endian shared object: `.dynstr`, `.dynamic` (DT_NEEDED, DT_SONAME, DT_RUNPATH) and the section name table.
    use super::*;

    fn add(strtab: &mut Vec<u8>, s: &str) -> u64 {
        let at = strtab.len() as u64;
        strtab.extend(s.as_bytes());
        strtab.push(0);
        at
    }

    fn align8(v: &mut Vec<u8>) {
        while !v.len().is_multiple_of(8) {
            v.push(0);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn shdr(
        t: &mut Vec<u8>,
        name: u32,
        ty: u32,
        off: u64,
        size: u64,
        link: u32,
        align: u64,
        entsize: u64,
    ) {
        t.extend(name.to_le_bytes());
        t.extend(ty.to_le_bytes());
        t.extend(0u64.to_le_bytes()); // flags
        t.extend(0u64.to_le_bytes()); // addr
        t.extend(off.to_le_bytes());
        t.extend(size.to_le_bytes());
        t.extend(link.to_le_bytes());
        t.extend(0u32.to_le_bytes()); // info
        t.extend(align.to_le_bytes());
        t.extend(entsize.to_le_bytes());
    }

    const EM_X86_64: u16 = 62;
    const EM_RISCV: u16 = 243;

    /// The file's bytes. `needed` and `soname` are DT entries, `runpath` a DT_RUNPATH.
    pub fn lib(needed: &[&str], soname: Option<&str>, runpath: Option<&str>) -> Vec<u8> {
        build(needed, soname, runpath, ".shstrtab", EM_X86_64, None)
    }

    /// [`lib`] for RISC-V, its `Tag_RISCV_arch` the `claim` (none: no `.riscv.attributes`).
    pub fn riscv(needed: &[&str], soname: Option<&str>, claim: Option<&str>) -> Vec<u8> {
        build(needed, soname, None, ".shstrtab", EM_RISCV, claim)
    }

    /// [`lib`] with a section named `.symtab` (the name table's own section, renamed: only the name counts for the stripped check).
    pub fn lib_unstripped(needed: &[&str], soname: Option<&str>) -> Vec<u8> {
        lib_section(needed, soname, ".symtab")
    }

    /// [`lib`] whose last section carries the name `section` (`.symtab`, `.debug_info`).
    pub fn lib_section(needed: &[&str], soname: Option<&str>, section: &str) -> Vec<u8> {
        build(needed, soname, None, section, EM_X86_64, None)
    }

    /// `.riscv.attributes` holding one Tag_File attribute, Tag_RISCV_arch (5) = `claim`.
    fn riscv_attributes(claim: &str) -> Vec<u8> {
        let mut attr = vec![5u8];
        attr.extend(claim.as_bytes());
        attr.push(0);
        let vendor = b"riscv\0";
        // the sub-subsection's size counts its tag and size bytes too
        let mut sub_sub = vec![1u8];
        sub_sub.extend(((attr.len() + 5) as u32).to_le_bytes());
        sub_sub.extend(attr);
        let mut sub = Vec::new();
        sub.extend(((4 + vendor.len() + sub_sub.len()) as u32).to_le_bytes());
        sub.extend(vendor);
        sub.extend(sub_sub);
        let mut out = vec![b'A'];
        out.extend(sub);
        out
    }

    fn build(
        needed: &[&str],
        soname: Option<&str>,
        runpath: Option<&str>,
        last_section: &str,
        machine: u16,
        claim: Option<&str>,
    ) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let mut dynamic: Vec<(i64, u64)> = Vec::new();
        for n in needed {
            dynamic.push((elf::DT_NEEDED.0, add(&mut strtab, n)));
        }
        if let Some(s) = soname {
            dynamic.push((elf::DT_SONAME.0, add(&mut strtab, s)));
        }
        if let Some(r) = runpath {
            dynamic.push((elf::DT_RUNPATH.0, add(&mut strtab, r)));
        }
        dynamic.push((0, 0));
        let dynamic: Vec<u8> = dynamic
            .iter()
            .flat_map(|(t, v)| t.to_le_bytes().into_iter().chain(v.to_le_bytes()))
            .collect();
        let names =
            format!("\0.dynstr\0.dynamic\0{last_section}\0.riscv.attributes\0").into_bytes();
        let attrs_name = (names.len() - ".riscv.attributes\0".len()) as u32;
        let mut file = vec![0u8; 64];
        let strtab_at = file.len() as u64;
        file.extend(&strtab);
        align8(&mut file);
        let dynamic_at = file.len() as u64;
        file.extend(&dynamic);
        let names_at = file.len() as u64;
        file.extend(&names);
        align8(&mut file);
        let attrs = claim.map(riscv_attributes);
        let attrs_at = file.len() as u64;
        if let Some(a) = &attrs {
            file.extend(a);
            align8(&mut file);
        }
        let table_at = file.len() as u64;
        let mut table = vec![0u8; 64];
        let strtab_ty = elf::SHT_STRTAB.0;
        shdr(
            &mut table,
            1,
            strtab_ty,
            strtab_at,
            strtab.len() as u64,
            0,
            1,
            0,
        );
        shdr(
            &mut table,
            9,
            elf::SHT_DYNAMIC.0,
            dynamic_at,
            dynamic.len() as u64,
            1,
            8,
            16,
        );
        shdr(
            &mut table,
            18,
            strtab_ty,
            names_at,
            names.len() as u64,
            0,
            1,
            0,
        );
        if let Some(a) = &attrs {
            // section 4: SHT_RISCV_ATTRIBUTES
            shdr(
                &mut table,
                attrs_name,
                0x7000_0003,
                attrs_at,
                a.len() as u64,
                0,
                1,
                0,
            );
        }
        file.extend(&table);
        file[..4].copy_from_slice(&elf::ELFMAG);
        file[4] = elf::ELFCLASS64.0;
        file[5] = 1; // little endian
        file[6] = 1; // EV_CURRENT
        file[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        file[18..20].copy_from_slice(&machine.to_le_bytes());
        file[20..24].copy_from_slice(&1u32.to_le_bytes());
        file[40..48].copy_from_slice(&table_at.to_le_bytes());
        file[52..54].copy_from_slice(&64u16.to_le_bytes());
        file[58..60].copy_from_slice(&64u16.to_le_bytes());
        file[60..62].copy_from_slice(&(4 + u16::from(attrs.is_some())).to_le_bytes());
        file[62..64].copy_from_slice(&3u16.to_le_bytes());
        file
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_read_needed_soname_and_runpath() {
        let data = fixture::lib(
            &["libc.so.6", "libm.so.6"],
            Some("libx.so.1"),
            Some("/build/out/lib:/build/out/lib2"),
        );
        let f = facts(&data).unwrap().unwrap();
        assert_eq!(f.needed, ["libc.so.6", "libm.so.6"]);
        assert_eq!(f.soname.as_deref(), Some("libx.so.1"));
        let rp = f.runpath.unwrap();
        assert_eq!(rp.text, "/build/out/lib:/build/out/lib2");
        assert!(rp.is_absolute());
        assert!(f.glibc.is_none());
    }

    #[test]
    fn a_non_elf_and_a_truncated_one_have_no_facts() {
        assert!(facts(b"#!/bin/sh\n").unwrap().is_none());
        assert!(!is_elf(b"#!/bin/sh\n"));
        let data = fixture::lib(&[], None, None);
        assert!(is_elf(&data));
        assert!(facts(&data[..40]).unwrap().is_none());
    }

    #[test]
    fn set_runpath_pads_in_place_and_reads_back() {
        let mut data = fixture::lib(&["libc.so.6"], None, Some("/a/long/build/dir/lib"));
        let before = data.len();
        let rp = facts(&data).unwrap().unwrap().runpath.unwrap();
        set_runpath(&mut data, &rp, "$ORIGIN/../art/lib64").unwrap();
        assert_eq!(data.len(), before);
        let f = facts(&data).unwrap().unwrap();
        let rp = f.runpath.unwrap();
        assert_eq!(rp.text, "$ORIGIN/../art/lib64");
        assert!(!rp.is_absolute());
        assert_eq!(f.needed, ["libc.so.6"]);
    }

    #[test]
    fn a_longer_runpath_is_refused() {
        let mut data = fixture::lib(&[], None, Some("/a"));
        let rp = facts(&data).unwrap().unwrap().runpath.unwrap();
        let err = set_runpath(&mut data, &rp, "$ORIGIN/../art/lib64").unwrap_err();
        assert!(err.to_string().contains("longer"), "{err}");
    }

    #[test]
    fn origin_paths_climb_to_the_common_directory() {
        assert_eq!(
            origin_path("lib/atl/bin", "lib/atl/art/lib64").unwrap(),
            "$ORIGIN/../art/lib64"
        );
        assert_eq!(
            origin_path("lib/atl/art/lib64", "lib/atl/art/lib64").unwrap(),
            "$ORIGIN"
        );
        assert_eq!(
            origin_path("bin", "lib/atl/art/lib64").unwrap(),
            "$ORIGIN/../lib/atl/art/lib64"
        );
        assert!(origin_path("a/../b", "c").is_err());
    }

    #[test]
    fn a_file_at_the_root_has_no_origin() {
        assert!(relative_runpath("atl", "lib").is_err());
        assert_eq!(
            relative_runpath("lib/atl/bin/atl-installer", "lib/atl/art/lib64").unwrap(),
            "$ORIGIN/../art/lib64"
        );
    }

    /// A real executable: this test binary needs glibc, and its newest version is a dotted number.
    #[test]
    fn a_host_executable_names_its_newest_glibc_need() {
        let data = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let f = facts(&data).unwrap().unwrap();
        let (v, by) = f.glibc.expect("a Rust test binary links glibc symbols");
        assert!(v.len() >= 2 && v[0] == 2, "{v:?} from {by}");
        assert!(by.contains("@GLIBC_"), "{by}");
        assert!(f.needed.iter().any(|n| n.starts_with("libc.so")));
    }
}
