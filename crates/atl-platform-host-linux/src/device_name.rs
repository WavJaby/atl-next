// SPDX-License-Identifier: AGPL-3.0-or-later
//! The machine's own name as a native Linux program reads it: `/etc/machine-info` `PRETTY_HOSTNAME`, else `/etc/hostname`; the pure rule is `atl_platform_host_api::device_name_from`.

use std::path::Path;

/// systemd's machine-info(5): the pretty hostname lives here.
const MACHINE_INFO: &str = "/etc/machine-info";

/// hostname(5): the static hostname.
const HOSTNAME: &str = "/etc/hostname";

/// The name this host gives itself; `None` when neither file holds a usable one.
pub fn device_name() -> Option<String> {
    device_name_at(Path::new(MACHINE_INFO), Path::new(HOSTNAME))
}

/// [`device_name`] over the two files at these paths; a missing or unreadable file is no source.
fn device_name_at(machine_info: &Path, hostname: &Path) -> Option<String> {
    let machine_info = std::fs::read_to_string(machine_info).ok();
    let hostname = std::fs::read_to_string(hostname).ok();
    atl_platform_host_api::device_name_from(machine_info.as_deref(), hostname.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(dir: &str, file: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/device-name")
            .join(dir)
            .join(file)
    }

    fn name_in(dir: &str) -> Option<String> {
        device_name_at(&fixture(dir, "machine-info"), &fixture(dir, "hostname"))
    }

    #[test]
    fn pretty_hostname_first() {
        assert_eq!(name_in("pretty").as_deref(), Some("Fixture Pretty Name"));
    }

    #[test]
    fn static_hostname_when_machine_info_is_absent() {
        // static-only/ has no machine-info file
        assert_eq!(name_in("static-only").as_deref(), Some("fixture-static"));
    }

    #[test]
    fn none_when_neither_file_names_the_machine() {
        assert_eq!(name_in("neither"), None);
        // no such dir: both files unreadable
        assert_eq!(name_in("absent"), None);
    }
}
