// SPDX-License-Identifier: MIT
//! Confinement after the root exists, in an order where each step still has the rights it needs:
//! no_new_privs; not dumpable (every app uid maps onto one host uid, so hidepid's ptrace check passes between apps on uid alone; a non-dumpable target needs CAP_SYS_PTRACE in the zygote's namespace, which no app has);
//! RLIMIT_NICE; Landlock over exactly the binds (atl-sandbox-stub's rights); capabilities dropped (bounding, ambient, then the sets); seccomp last, so the steps above are not filtered.

use landlock::{
    ABI, Access, AccessFs, LandlockStatus, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, Scope,
};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use rustix::thread::{CapabilitySet, CapabilitySets};

use crate::{Error, Grant, Plan, Step};

/// The newest Landlock ABI asked for (atl-sandbox-stub's `WANT`).
const WANT: ABI = ABI::V6;
const CAP_LAST_CAP: &str = "/proc/sys/kernel/cap_last_cap";
/// One `struct sock_filter`: code u16, jt u8, jf u8, k u32.
const SOCK_FILTER_LEN: usize = 8;

fn landlock(plan: &Plan) -> Result<(), Error> {
    let err = |e: landlock::RulesetError| std::io::Error::other(e.to_string());
    let read = AccessFs::Execute | AccessFs::ReadFile | AccessFs::ReadDir;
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
    let rules = plan
        .mounts
        .iter()
        .map(|m| (m.grant, m.at.as_path()))
        .chain(plan.tmpfs.iter().map(|t| (Grant::Rw, t.as_path())))
        .chain(plan.devpts.iter().map(|d| (Grant::Rw, d.as_path())))
        .chain(plan.files.iter().map(|(at, _)| (Grant::Ro, at.as_path())));
    for (grant, at) in rules {
        let rights = match grant {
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
    let enforced = matches!(status.landlock, LandlockStatus::Available { .. })
        && status.ruleset != RulesetStatus::NotEnforced;
    if !enforced {
        return Err(Error {
            step: "landlock enforce",
            source: std::io::Error::other(format!("not enforced: {status:?}")),
        });
    }
    Ok(())
}

fn drop_capabilities() -> Result<(), Error> {
    // the kernel's newest capability: rustix may name newer ones, which PR_CAPBSET_DROP refuses (EINVAL); libcap reads the same file
    let last: u32 = std::fs::read_to_string(CAP_LAST_CAP)
        .step("cap_last_cap")?
        .trim()
        .parse()
        .map_err(std::io::Error::other)
        .step("cap_last_cap")?;
    for cap in CapabilitySet::all()
        .iter()
        .filter(|c| c.bits().trailing_zeros() <= last)
    {
        rustix::thread::remove_capability_from_bounding_set(cap).step("capbset drop")?;
    }
    rustix::thread::clear_ambient_capability_set().step("ambient clear")?;
    rustix::thread::set_capabilities(
        None,
        CapabilitySets {
            effective: CapabilitySet::empty(),
            permitted: CapabilitySet::empty(),
            inheritable: CapabilitySet::empty(),
        },
    )
    .step("capset")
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

pub(crate) fn confine(plan: &Plan) -> Result<(), Error> {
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
    landlock(plan)?;
    drop_capabilities()?;
    seccomp(&plan.seccomp)
}
