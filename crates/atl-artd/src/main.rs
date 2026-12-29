// SPDX-License-Identifier: AGPL-3.0-or-later
//! `atl-artd COMMAND`: one call of AOSP's `Artd` (dexopt), run as a process of its own: no daemon, no binder. COMMAND is a `atl_services_types::dexopt::Command` as JSON, the answer one `Reply` line on stdout.
//! Every setting comes from the property area and the environment atld gives it (`ANDROID_ROOT`, `ANDROID_ART_ROOT`, `ANDROID_DATA`, `BOOTCLASSPATH`); the policy (what to compile, when, from which profile) is the caller's.

use std::io::Write as _;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use atl_services_types::dexopt::{Command, Location, Profile, Reply, Source, Target};

#[cxx::bridge(namespace = "atl::artd")]
mod ffi {
    struct Dex {
        dex: String,
        isa: String,
        filter: String,
        context: String,
    }

    enum ProfileKind {
        None,
        Ref,
        Tmp,
    }

    /// `package` and `id` as the kind needs them.
    struct ProfileRef {
        kind: ProfileKind,
        package: String,
        id: String,
    }

    struct Compile {
        target: Dex,
        profile: ProfileRef,
        dm: bool,
        input_vdex: bool,
        reason: String,
        target_sdk: i32,
        background: bool,
        debuggable: bool,
        app_image: bool,
    }

    enum RewriteSource {
        Embedded,
        Dm,
        Ref,
    }

    struct Needed {
        needed: bool,
        vdex_usable: bool,
        /// `ArtifactsLocation`
        location: i32,
        has_dex_code: bool,
    }

    struct Compiled {
        cancelled: bool,
        wall_ms: i64,
        cpu_ms: i64,
        size: i64,
        size_before: i64,
    }

    /// `id` of the written tmp profile; empty: none.
    struct Merged {
        id: String,
    }

    struct Rewritten {
        /// `CopyAndRewriteProfileResult::Status`
        status: i32,
        message: String,
        id: String,
    }

    unsafe extern "C++" {
        include!("wrap/service.h");

        type Service;

        fn make_service() -> UniquePtr<Service>;
        // each returns the failed status's text, empty on success
        fn get_dexopt_needed(service: &Service, target: &Dex, out: &mut Needed) -> String;
        fn dexopt(service: &Service, args: &Compile, out: &mut Compiled) -> String;
        fn merge_profiles(
            service: &Service,
            dex: &str,
            package: &str,
            base: &ProfileRef,
            out: &mut Merged,
        ) -> String;
        fn rewrite_profile(
            service: &Service,
            dex: &str,
            package: &str,
            source: RewriteSource,
            out: &mut Rewritten,
        ) -> String;
        fn profile_usable(service: &Service, dex: &str, package: &str, usable: &mut bool)
        -> String;
        fn commit_profile(service: &Service, dex: &str, package: &str, id: &str) -> String;
    }
}

fn main() -> ExitCode {
    let reply = run().unwrap_or_else(|e| Reply::Err(format!("{e:#}")));
    let code = if matches!(reply, Reply::Err(_)) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    };
    match write(&reply) {
        Ok(()) => code,
        Err(_) => ExitCode::FAILURE,
    }
}

fn write(reply: &Reply) -> Result<()> {
    let line = serde_json::to_string(reply)?;
    writeln!(std::io::stdout(), "{line}").context("writing the reply")
}

fn run() -> Result<Reply> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [command] = args.as_slice() else {
        bail!("usage: atl-artd COMMAND");
    };
    let command: Command = serde_json::from_str(command).context("the command")?;
    let service = ffi::make_service();
    call(service.as_ref().context("no artd")?, command)
}

fn status(error: String) -> Result<()> {
    if !error.is_empty() {
        bail!("artd: {error}");
    }
    Ok(())
}

fn dex(t: Target) -> ffi::Dex {
    ffi::Dex {
        dex: t.dex,
        isa: t.isa,
        filter: t.filter,
        context: t.context,
    }
}

fn profile(p: Option<Profile>, package: &str) -> ffi::ProfileRef {
    let (kind, id) = match p {
        None => (ffi::ProfileKind::None, String::new()),
        Some(Profile::Ref) => (ffi::ProfileKind::Ref, String::new()),
        Some(Profile::Tmp(id)) => (ffi::ProfileKind::Tmp, id),
    };
    ffi::ProfileRef {
        kind,
        package: package.to_owned(),
        id,
    }
}

fn location(value: i32) -> Result<Location> {
    Ok(match value {
        0 => Location::NoneOrError,
        1 => Location::DalvikCache,
        2 => Location::NextToDex,
        3 => Location::Dm,
        other => bail!("unknown ArtifactsLocation {other}"),
    })
}

fn call(service: &ffi::Service, command: Command) -> Result<Reply> {
    Ok(match command {
        Command::Needed(target) => {
            let mut out = ffi::Needed {
                needed: false,
                vdex_usable: false,
                location: 0,
                has_dex_code: false,
            };
            status(ffi::get_dexopt_needed(service, &dex(target), &mut out))?;
            Reply::Needed {
                needed: out.needed,
                vdex_usable: out.vdex_usable,
                location: location(out.location)?,
                has_dex_code: out.has_dex_code,
            }
        }
        Command::Dexopt {
            target,
            package,
            profile: from,
            dm,
            input_vdex,
            reason,
            target_sdk,
            background,
            debuggable,
            app_image,
        } => {
            let args = ffi::Compile {
                target: dex(target),
                profile: profile(from, &package),
                dm,
                input_vdex,
                reason,
                target_sdk,
                background,
                debuggable,
                app_image,
            };
            let mut out = ffi::Compiled {
                cancelled: false,
                wall_ms: 0,
                cpu_ms: 0,
                size: 0,
                size_before: 0,
            };
            status(ffi::dexopt(service, &args, &mut out))?;
            Reply::Dexopt {
                cancelled: out.cancelled,
                wall_ms: out.wall_ms,
                cpu_ms: out.cpu_ms,
                size: out.size,
                size_before: out.size_before,
            }
        }
        Command::Merge { package, dex, base } => {
            let mut out = ffi::Merged { id: String::new() };
            let base = profile(base, &package);
            status(ffi::merge_profiles(
                service, &dex, &package, &base, &mut out,
            ))?;
            Reply::Merge {
                tmp: Some(out.id).filter(|id| !id.is_empty()),
            }
        }
        Command::Rewrite {
            package,
            dex,
            source,
        } => {
            let source = match source {
                Source::Embedded => ffi::RewriteSource::Embedded,
                Source::Dm => ffi::RewriteSource::Dm,
                Source::Ref => ffi::RewriteSource::Ref,
            };
            let mut out = ffi::Rewritten {
                status: 0,
                message: String::new(),
                id: String::new(),
            };
            status(ffi::rewrite_profile(
                service, &dex, &package, source, &mut out,
            ))?;
            match out.status {
                0 => Reply::Rewrite(out.id),
                1 => Reply::NoProfile,
                2 => Reply::BadProfile(out.message),
                other => bail!("unknown CopyAndRewriteProfileResult status {other}"),
            }
        }
        Command::Usable { package, dex } => {
            let mut usable = false;
            status(ffi::profile_usable(service, &dex, &package, &mut usable))?;
            Reply::Usable(usable)
        }
        Command::Commit { package, dex, id } => {
            status(ffi::commit_profile(service, &dex, &package, &id))?;
            Reply::Commit
        }
    })
}
