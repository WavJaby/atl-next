// SPDX-License-Identifier: AGPL-3.0-or-later
//! The process's one [`DriverReport`] (atl-egl-host report.rs): what the driver found about its path. Its stderr lines are formatted from it, and [`atl_egl_report`] copies it out.

use std::sync::{Mutex, PoisonError};

use atl_egl_host::report::{DriverReport, ReportFn};

static REPORT: Mutex<DriverReport> = Mutex::new(DriverReport::EMPTY);

/// Records what `f` sets; returns the report as it now stands, for the line that says it.
pub fn update(f: impl FnOnce(&mut DriverReport)) -> DriverReport {
    let mut report = REPORT.lock().unwrap_or_else(PoisonError::into_inner);
    f(&mut report);
    *report
}

/// [`ReportFn`]. Reads the record only: it never loads the driver's display.
///
/// # Safety
/// As [`ReportFn`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atl_egl_report(out: *mut DriverReport, size: usize) -> bool {
    if out.is_null() || size != size_of::<DriverReport>() {
        return false;
    }
    // SAFETY: non-null, and by the contract valid and aligned for the `size` bytes, which are this type's.
    unsafe { out.write(update(|_| {})) };
    true
}
const _: ReportFn = atl_egl_report;
