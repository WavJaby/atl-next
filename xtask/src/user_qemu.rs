// SPDX-License-Identifier: AGPL-3.0-or-later
//! User-mode QEMU: a cross host's own programs run on the build machine. Two uses: the build steps only the host's binary can do (its dex2oat writes its boot image, host_art.rs), and the qemu gates (rv-art, rv-qemu).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::{arches, cross, deps};

/// The deps.toml rows of the emulator and of `setarch`.
pub const QEMU_ROW: &str = "qemu-user";
pub const SETARCH_ROW: &str = "setarch";

/// QEMU's bare `rv64i` with each extension of the row's closure switched on: `rv64gc_zba_zbb` -> `rv64i,a=true,c=true,d=true,...,zbb=true`. The implied ones (zmmul, zca, ...) are named too, so QEMU's own implication rules cannot differ from the row's.
pub fn baseline_cpu(closure: &BTreeSet<String>) -> String {
    std::iter::once("rv64i".to_owned())
        .chain(
            closure
                .iter()
                .filter(|e| e.as_str() != "i")
                .map(|e| format!("{e}=true")),
        )
        .collect::<Vec<_>>()
        .join(",")
}

/// Fails unless `qemu` (row [`QEMU_ROW`]'s binary) runs `arch` programs and is installed (`found`): a build step that needs it has no other way.
fn usable(host: &str, arch: &str, qemu: &str, found: bool) -> Result<()> {
    ensure!(
        qemu == format!("qemu-{arch}"),
        "{host}: no user-mode emulator runs its programs here (deps.toml row `{QEMU_ROW}` is {qemu})"
    );
    ensure!(
        found,
        "{host}: {qemu} is not on PATH: install the package of deps.toml row `{QEMU_ROW}`"
    );
    Ok(())
}

/// How the build machine runs one cross host's programs.
#[derive(Debug, Clone)]
pub struct UserQemu {
    setarch: String,
    qemu: String,
    /// QEMU's `-cpu`: exactly the host's isa, so an instruction the host lacks dies here too.
    pub cpu: String,
    /// QEMU's `-L`: where the guest's /lib/ld-linux-*.so.1 and glibc's absolute loads resolve.
    prefix: PathBuf,
    /// The sysroot's multiarch dir (libc++, libunwind, libatomic): the tail of the guest's LD_LIBRARY_PATH.
    multiarch: PathBuf,
}

impl UserQemu {
    pub fn of(root: &Path, row: &arches::HostRow<'_>) -> Result<UserQemu> {
        let host = &row.host;
        let (Some(isa), Some(clang), Some(sysroot)) = (&host.isa, &host.clang, &host.sysroot)
        else {
            anyhow::bail!("{}: not a cross host (isa, clang, sysroot)", row.name);
        };
        let qemu = deps::binary(root, QEMU_ROW)?;
        usable(
            &row.name,
            row.arch_name,
            &qemu,
            arches::on_path(&qemu).is_some(),
        )?;
        let [lib, multiarch] = cross::sysroot_lib_dirs(&deps::sysroot_root(root, sysroot)?, clang);
        Ok(UserQemu {
            setarch: deps::binary(root, SETARCH_ROW)?,
            qemu,
            cpu: baseline_cpu(&arches::isa_closure(isa)?),
            prefix: lib.parent().context("sysroot lib dir")?.to_owned(),
            multiarch,
        })
    }

    /// The same emulator with another CPU model (a QEMU `-cpu` string).
    pub fn with_cpu(&self, cpu: &str) -> UserQemu {
        UserQemu {
            cpu: cpu.to_owned(),
            ..self.clone()
        }
    }

    /// The words before the guest program: `setarch -R` (no address randomization: two runs map alike), QEMU, its model and prefix, then `extra` QEMU options. qemu-user is static, so the environment set on the command is the guest's.
    pub fn words(&self, extra: &[String]) -> Vec<String> {
        let mut words = vec![
            self.setarch.clone(),
            std::env::consts::ARCH.to_owned(),
            "-R".to_owned(),
            self.qemu.clone(),
            "-cpu".to_owned(),
            self.cpu.clone(),
            "-L".to_owned(),
            self.prefix.display().to_string(),
        ];
        words.extend(extra.iter().cloned());
        words
    }

    /// `program` run by QEMU, its libraries found in `lib`, then in the sysroot's.
    pub fn command(&self, program: &Path, lib: &Path) -> Command {
        let words = self.words(&[]);
        let mut cmd = Command::new(&words[0]);
        cmd.args(&words[1..])
            .arg(program)
            .env("LD_LIBRARY_PATH", self.lib_path(lib));
        cmd
    }

    /// The guest's LD_LIBRARY_PATH: `lib` first.
    pub fn lib_path(&self, lib: &Path) -> String {
        format!("{}:{}", lib.display(), self.multiarch.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The baseline names every closure member QEMU must switch on, nothing else. Expected list = isa_closure's doc example for this row, minus the base `i`.
    #[test]
    fn baseline_switches_on_the_rows_closure() {
        assert_eq!(
            baseline_cpu(&arches::isa_closure("rv64gc_zba_zbb").unwrap()),
            "rv64i,a=true,c=true,d=true,f=true,m=true,zaamo=true,zalrsc=true,zba=true,zbb=true,zca=true,zcd=true,zicsr=true,zifencei=true,zmmul=true"
        );
    }

    /// A missing emulator and one of another arch each stop with the host and the deps row named.
    #[test]
    fn unusable_emulator_names_host_and_row() {
        assert!(usable("riscv64-gc", "riscv64", "qemu-riscv64", true).is_ok());
        let missing = usable("riscv64-gc", "riscv64", "qemu-riscv64", false).unwrap_err();
        assert_eq!(
            missing.to_string(),
            "riscv64-gc: qemu-riscv64 is not on PATH: install the package of deps.toml row `qemu-user`"
        );
        let other = usable("arm64", "arm64", "qemu-riscv64", true).unwrap_err();
        assert_eq!(
            other.to_string(),
            "arm64: no user-mode emulator runs its programs here (deps.toml row `qemu-user` is qemu-riscv64)"
        );
    }
}
