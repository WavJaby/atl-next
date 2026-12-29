// SPDX-License-Identifier: AGPL-3.0-or-later
//! Whether the machine runs on mains power, from the kernel's power_supply class (Documentation/ABI/testing/sysfs-class-power).

use std::path::Path;

const CLASS: &str = "/sys/class/power_supply";

/// False only where a battery powers the machine now. A read on demand: nothing watches.
pub fn on_mains() -> bool {
    on_mains_in(Path::new(CLASS))
}

/// A charger (`Mains` or `USB*`) that is online means mains. Else a battery of the machine itself means battery power; a peripheral's battery (`scope` Device: a mouse, a headset) does not count.
fn on_mains_in(class: &Path) -> bool {
    let Ok(supplies) = std::fs::read_dir(class) else {
        return true;
    };
    let mut battery = false;
    for supply in supplies.flatten() {
        let read = |name: &str| {
            std::fs::read_to_string(supply.path().join(name))
                .map(|t| t.trim().to_owned())
                .unwrap_or_default()
        };
        if read("scope") == "Device" {
            continue;
        }
        let kind = read("type");
        if (kind == "Mains" || kind.starts_with("USB")) && read("online") == "1" {
            return true;
        }
        battery |= kind == "Battery";
    }
    !battery
}

#[cfg(test)]
mod tests {
    use super::on_mains_in;

    /// (supplies as (name, type, online, scope), on mains)
    #[test]
    fn a_charger_or_no_battery_of_its_own_is_mains() {
        type Supply = (&'static str, &'static str, &'static str);
        let rows: [(&[Supply], bool); 5] = [
            (&[], true),
            (&[("Mains", "1", ""), ("Battery", "", "")], true),
            (&[("Mains", "0", ""), ("Battery", "", "")], false),
            (&[("USB", "1", ""), ("Battery", "", "")], true),
            (&[("Battery", "", "Device")], true),
        ];
        let class = std::env::temp_dir().join(format!("atl-power-{}", std::process::id()));
        for (supplies, mains) in rows {
            let _ = std::fs::remove_dir_all(&class);
            std::fs::create_dir_all(&class).expect("the class dir");
            for (i, (kind, online, scope)) in supplies.iter().enumerate() {
                let dir = class.join(i.to_string());
                std::fs::create_dir(&dir).expect("a supply");
                for (name, value) in [("type", kind), ("online", online), ("scope", scope)] {
                    std::fs::write(dir.join(name), format!("{value}\n")).expect("an attribute");
                }
            }
            assert_eq!(on_mains_in(&class), mains, "{supplies:?}");
        }
        std::fs::remove_dir_all(&class).expect("removing the class dir");
    }
}
