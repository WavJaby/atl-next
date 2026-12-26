// SPDX-License-Identifier: AGPL-3.0-or-later
//! PackagePartitions.FINGERPRINT, one function for both users: the services' upgrade check (atl-services package_settings) and atld's package cache (its dir's name).

/// PackagePartitions SYSTEM_PARTITIONS' names, in its order: each contributes `ro.<name>.build.fingerprint` to [`partitions_fingerprint`].
pub const SYSTEM_PARTITIONS: [&str; 6] =
    ["system", "vendor", "odm", "oem", "product", "system_ext"];

/// PackagePartitions.FINGERPRINT: SystemProperties.digestOf over `ro.<partition>.build.fingerprint` of each system partition + `ro.build.fingerprint`, keys sorted, each fed as
/// `key=value\n`, an unset property as empty (`get` -> None). Lowercase hex SHA-256, where AOSP's is SHA-1: the digest is never app-visible, only compared with the stored one.
/// A failed read fails it: a guessed value would read as an upgrade.
pub fn partitions_fingerprint<E>(
    get: impl Fn(&str) -> Result<Option<String>, E>,
) -> Result<String, E> {
    use sha2::{Digest, Sha256};
    let mut keys: Vec<String> = SYSTEM_PARTITIONS
        .iter()
        .map(|p| format!("ro.{p}.build.fingerprint"))
        .collect();
    keys.push("ro.build.fingerprint".to_owned());
    keys.sort();
    let mut digest = Sha256::new();
    for key in &keys {
        digest.update(format!("{key}={}\n", get(key)?.unwrap_or_default()));
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `printf 'ro.build.fingerprint=f\nro.odm.build.fingerprint=\nro.oem.build.fingerprint=\nro.product.build.fingerprint=\nro.system.build.fingerprint=\nro.system_ext.build.fingerprint=\nro.vendor.build.fingerprint=\n' | sha256sum`
    const EXPECTED_FP: &str = "eff65661fb306d615cb67f7bd813c844d9c91c9856b7634b4e559b6e0731d5e4";

    /// Expected: SHA-256 of the sorted `key=value\n` lines, computed independently (EXPECTED_FP), here with only ro.build.fingerprint set.
    #[test]
    fn partitions_fingerprint_digests_sorted_keys() {
        let got = partitions_fingerprint(|k| {
            Ok::<_, ()>((k == "ro.build.fingerprint").then(|| "f".to_owned()))
        });
        assert_eq!(got.as_deref(), Ok(EXPECTED_FP));
        // any partition's value moves it
        assert_ne!(
            partitions_fingerprint(|k| Ok::<_, ()>(Some(k.to_owned()))).as_deref(),
            Ok(EXPECTED_FP)
        );
        // a failed read is no fingerprint
        assert_eq!(
            partitions_fingerprint(|_| Err::<Option<String>, _>(7)),
            Err(7)
        );
    }
}
