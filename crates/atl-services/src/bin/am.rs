// SPDX-License-Identifier: AGPL-3.0-or-later
//! atl-am: `am start` reduced to the binder call, as the shell uid with no caller app: IActivityTaskManager.startActivity(caller null, "com.android.shell", intent), what
//! ActivityManagerShellCommand.runStartActivity ends in. `start <package>/<class>` is `am start <component>` (Intent.parseCommandArgs with a component argument): MAIN + LAUNCHER on it, a launcher's tap on that activity, with FLAG_ACTIVITY_NEW_TASK. `start <package>` is a launcher's "open":
//! the package's getLaunchIntentForPackage (atl_services::activity_task::launch_intent). atld spawns it for its control command `start` (a home screen tap later in the run).
//! Prints `am: start <component> -> <START code>`; exit 0 = a success code (>= 0, ActivityManager.START_SUCCESS and the delivered/to-front codes).

// the converter's rlibs, on the crate search path build.rs sets (no cargo dependency names them)
extern crate atl_parcelables;
extern crate binder;

use std::io::Write;

use anyhow::{Context, Result, bail};
use atl_aidl::aidl::android::app::IActivityTaskManager::IActivityTaskManager;
use atl_aidl::aidl::android::content::pm::IPackageManager::IPackageManager;
use atl_parcelables::android::content::{ComponentName, Intent};
use atl_parcelables::codecs::android::content::pm::ResolveInfo::{ResolveInfo, Resolved};
use atl_services::activity_start::NEW_TASK;
use atl_services::activity_task::{ACTION_MAIN, CATEGORY_LAUNCHER, launch_intent};
use binder::{ProcessState, Strong};

/// The calling package the shell's starts carry (ActivityManagerShellCommand: SHELL_PACKAGE_NAME).
const SHELL_PACKAGE: &str = "com.android.shell";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [verb, target] = args.as_slice() else {
        bail!("usage: atl-am start <package>[/<class>]");
    };
    if verb != "start" {
        bail!("atl-am: only `start` is modelled, not {verb}");
    }
    ProcessState::start_thread_pool();
    let intent = match target.split_once('/') {
        Some((package, class)) => explicit(package, class),
        None => front_door(target)?,
    };
    let atm: Strong<dyn IActivityTaskManager> =
        binder::check_interface("activity_task").context("getService activity_task")?;
    let code = atm
        .startActivity(
            None,
            Some(SHELL_PACKAGE),
            None,
            Some(&intent),
            None,
            None,
            None,
            -1,
            0,
            None,
            None,
        )
        .context("startActivity")?;
    let component = intent
        .component
        .as_ref()
        .map_or_else(String::new, |c| format!("{}/{}", c.package, c.class));
    writeln!(std::io::stderr(), "am: start {component} -> {code}")?;
    if code < 0 {
        bail!("am: start refused with {code}");
    }
    Ok(())
}

/// `am start <component>`: MAIN + LAUNCHER on the component, FLAG_ACTIVITY_NEW_TASK. The action and category matter: a Task whose root a launcher's tap started comes to front only for the same intent, another adds a record.
fn explicit(package: &str, class: &str) -> Intent {
    // a class starting with `.` is relative to the package, as ComponentName.unflattenFromString reads it
    let class = match class.strip_prefix('.') {
        Some(rest) => format!("{package}.{rest}"),
        None => class.to_owned(),
    };
    Intent {
        action: Some(ACTION_MAIN.into()),
        categories: vec![Some(CATEGORY_LAUNCHER.into())],
        component: Some(ComponentName {
            package: package.to_owned(),
            class,
        }),
        flags: NEW_TASK,
        ..Default::default()
    }
}

/// The package's launch intent, its queries answered by the package service.
fn front_door(package: &str) -> Result<Intent> {
    let pm: Strong<dyn IPackageManager> =
        binder::check_interface("package").context("getService package")?;
    let found = launch_intent(package, |intent| -> Result<_> {
        let list = pm
            .queryIntentActivities(Some(intent), None, 0, 0)
            .context("queryIntentActivities")?;
        Ok(list.and_then(|list| {
            let first = list.of::<ResolveInfo>().next()?;
            let Resolved::Activity(a) = &first.info else {
                return None;
            };
            Some(ComponentName {
                package: a.component.item.package_name.clone()?,
                class: a.component.item.name.clone()?,
            })
        }))
    })?;
    let Some(intent) = found else {
        writeln!(
            std::io::stderr(),
            "am: start {package}: no launcher activity"
        )?;
        bail!("am: no launcher activity in {package}");
    };
    Ok(intent)
}
