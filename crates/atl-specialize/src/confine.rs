// SPDX-License-Identifier: AGPL-3.0-or-later
//! Confinement after the root exists, in an order where each step still has the rights it needs:
//! no_new_privs; not dumpable (defense in depth: every app uid maps onto one host uid, so the uid test of ptrace_may_access passes between apps; what stops a sibling app is the kernel's capability test, CAP_SYS_PTRACE in the target's own user namespace, which no app has because each unshares a user namespace and drops its capabilities; a non-dumpable target also needs that capability from same-namespace peers);
//! RLIMIT_NICE; Landlock over exactly the plan's paths (the plan's rights); capabilities dropped but the kept ones (bounding, then the sets, then ambient); seccomp last, so the steps above are not filtered.

use landlock::{
    ABI, Access, AccessFs, LandlockStatus, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, Scope,
};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use rustix::thread::{CapabilitySet, CapabilitySets};

use crate::{Error, Grant, Landlock, Plan, Step};

/// The newest Landlock ABI asked for (the launcher's `WANT`).
const WANT: ABI = ABI::V6;
/// One `struct sock_filter`: code u16, jt u8, jf u8, k u32.
const SOCK_FILTER_LEN: usize = 8;

/// The step of the error a ruleset the kernel does not enforce ([`verdict`]) fails with; the launcher's exit status for it is [`crate::exec::LANDLOCK_NOT_ENFORCED`].
pub(crate) const NOT_ENFORCED_STEP: &str = "landlock enforce";

/// The log line of a process started without Landlock under [`Landlock::WhenAvailable`].
pub(crate) const ABSENT_LINE: &str = "landlock absent: the kernel has no Landlock (not built in or disabled at boot); no file-access confinement (landlock when-available)";

/// What the Landlock layer achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effect {
    /// The plan asked for none.
    Off,
    /// Enforced at this ABI.
    Abi(i32),
    /// Kernel without usable Landlock (not built in / off at boot), skipped by [`Landlock::WhenAvailable`].
    Absent,
}

/// What confinement achieved, for the launcher's log line.
pub(crate) struct Confined {
    pub landlock: Effect,
}

/// The verdict on `restrict_self`'s answer under `mode`: NotImplemented / NotEnabled (built without it, or off at boot via `lsm=`) are [`Effect::Absent`] under WhenAvailable only; a ruleset the kernel did not enforce fails in every mode
/// (partial enforcement, an older ABI than [`WANT`], passes as before).
fn verdict(
    mode: Landlock,
    ruleset: RulesetStatus,
    kernel: LandlockStatus,
) -> Result<Effect, String> {
    match kernel {
        LandlockStatus::Available { effective_abi, .. }
            if ruleset != RulesetStatus::NotEnforced =>
        {
            Ok(Effect::Abi(effective_abi as i32))
        }
        LandlockStatus::NotImplemented | LandlockStatus::NotEnabled
            if mode == Landlock::WhenAvailable =>
        {
            Ok(Effect::Absent)
        }
        _ => Err(format!(
            "not enforced: ruleset {ruleset:?}, landlock {kernel:?}"
        )),
    }
}

fn landlock(plan: &Plan) -> Result<Effect, Error> {
    let err = |e: landlock::RulesetError| std::io::Error::other(e.to_string());
    let search = AccessFs::Execute | AccessFs::ReadFile;
    let read = search | AccessFs::ReadDir;
    let write = read
        | AccessFs::WriteFile
        | AccessFs::Truncate
        | AccessFs::MakeReg
        | AccessFs::MakeDir
        | AccessFs::MakeSym
        | AccessFs::MakeSock
        | AccessFs::RemoveFile
        | AccessFs::RemoveDir
        | AccessFs::Refer;
    let mut created = Ruleset::default()
        .handle_access(AccessFs::from_all(WANT))
        .map_err(err)
        .step("landlock handle")?
        .scope(Scope::AbstractUnixSocket | Scope::Signal)
        .map_err(err)
        .step("landlock scope")?
        .create()
        .map_err(err)
        .step("landlock create")?;
    let proc = plan
        .proc
        .then_some((Grant::Rw, std::path::Path::new(crate::root::PROC)));
    let rules = plan
        .mounts
        .iter()
        .map(|m| (m.grant, m.at.as_path()))
        .chain(plan.tmpfs.iter().map(|t| (Grant::Rw, t.as_path())))
        .chain(plan.devpts.iter().map(|d| (Grant::Rw, d.as_path())))
        .chain(plan.files.iter().map(|(at, _)| (Grant::Ro, at.as_path())))
        .chain(proc);
    for (grant, at) in rules {
        let rights = match grant {
            Grant::Search => search,
            Grant::Ro => read,
            Grant::Rw => write,
            Grant::Device => write | AccessFs::IoctlDev,
        };
        let fd = PathFd::new(at)
            .map_err(|e| std::io::Error::other(e.to_string()))
            .step("landlock path")?;
        created = created
            .add_rule(PathBeneath::new(fd, rights))
            .map_err(err)
            .step("landlock rule")?;
    }
    let status = created
        .restrict_self()
        .map_err(err)
        .step("landlock restrict")?;
    verdict(plan.landlock, status.ruleset, status.landlock).map_err(|e| Error {
        step: NOT_ENFORCED_STEP,
        source: std::io::Error::other(e),
    })
}

/// Drops every capability but `keep` (bit n = capability n): from the bounding set, the three sets, and ambient, where the kept ones are raised so they survive exec without file capabilities.
pub(crate) fn drop_capabilities(keep: u64) -> Result<(), Error> {
    let kept = |c: CapabilitySet| keep & (1 << c.bits().trailing_zeros()) != 0;
    // the kernel's capabilities only: rustix may name newer ones, which PR_CAPBSET_READ refuses (EINVAL); probed instead of read from /proc, which a plan may not have
    let known: Vec<CapabilitySet> = CapabilitySet::all()
        .iter()
        .filter(|c| rustix::thread::capability_is_in_bounding_set(*c).is_ok())
        .collect();
    for &cap in known.iter().filter(|c| !kept(**c)) {
        rustix::thread::remove_capability_from_bounding_set(cap).step("capbset drop")?;
    }
    let keep_set = known
        .iter()
        .filter(|c| kept(**c))
        .fold(CapabilitySet::empty(), |s, c| s | *c);
    rustix::thread::clear_ambient_capability_set().step("ambient clear")?;
    rustix::thread::set_capabilities(
        None,
        CapabilitySets {
            effective: keep_set,
            permitted: keep_set,
            inheritable: keep_set,
        },
    )
    .step("capset")?;
    for cap in keep_set.iter() {
        rustix::thread::configure_capability_in_ambient_set(cap, true).step("ambient raise")?;
    }
    Ok(())
}

fn seccomp(bytes: &[u8]) -> Result<(), Error> {
    let (chunks, rest) = bytes.as_chunks::<SOCK_FILTER_LEN>();
    if chunks.is_empty() || !rest.is_empty() {
        return Err(Error {
            step: "seccomp program",
            source: std::io::Error::from(std::io::ErrorKind::InvalidInput),
        });
    }
    let program: Vec<seccompiler::sock_filter> = chunks
        .iter()
        .map(|c| seccompiler::sock_filter {
            code: u16::from_ne_bytes([c[0], c[1]]),
            jt: c[2],
            jf: c[3],
            k: u32::from_ne_bytes([c[4], c[5], c[6], c[7]]),
        })
        .collect();
    seccompiler::apply_filter(&program)
        .map_err(std::io::Error::other)
        .step("seccomp")
}

pub(crate) fn confine(plan: &Plan) -> Result<Confined, Error> {
    rustix::thread::set_no_new_privs(true).step("no_new_privs")?;
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
        .step("not dumpable")?;
    if plan.nice {
        let hard = getrlimit(Resource::Nice).maximum;
        setrlimit(
            Resource::Nice,
            Rlimit {
                current: hard,
                maximum: hard,
            },
        )
        .step("rlimit nice")?;
    }
    if let Some(nice) = plan.birth_nice {
        // a host that refuses it leaves the process as it was
        let _ = rustix::process::setpriority_process(None, nice);
    }
    let landlock = match plan.landlock {
        Landlock::Off => Effect::Off,
        Landlock::Required | Landlock::WhenAvailable => landlock(plan)?,
    };
    drop_capabilities(plan.keep_caps)?;
    if let Some(program) = &plan.seccomp {
        seccomp(program)?;
    }
    Ok(Confined { landlock })
}

#[cfg(test)]
mod tests {
    use super::{Effect, Landlock, LandlockStatus, RulesetStatus, verdict};
    use landlock::ABI;

    #[test]
    fn no_landlock_is_absent_only_when_available() {
        for none in [LandlockStatus::NotImplemented, LandlockStatus::NotEnabled] {
            assert_eq!(
                verdict(Landlock::WhenAvailable, RulesetStatus::NotEnforced, none),
                Ok(Effect::Absent)
            );
            assert!(verdict(Landlock::Required, RulesetStatus::NotEnforced, none).is_err());
        }
    }

    #[test]
    fn not_enforced_on_a_landlock_kernel_fails_in_both_modes() {
        let on = LandlockStatus::Available {
            effective_abi: ABI::V3,
            kernel_abi: Some(3),
        };
        for mode in [Landlock::Required, Landlock::WhenAvailable] {
            assert!(verdict(mode, RulesetStatus::NotEnforced, on).is_err());
            assert_eq!(
                verdict(mode, RulesetStatus::FullyEnforced, on),
                Ok(Effect::Abi(3))
            );
            assert_eq!(
                verdict(mode, RulesetStatus::PartiallyEnforced, on),
                Ok(Effect::Abi(3))
            );
        }
    }
}
