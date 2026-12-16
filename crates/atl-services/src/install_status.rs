// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/core/java/android/content/pm/PackageManager.java.
//! PackageManager's install result numbers and their public PackageInstaller status (frameworks/base core/java/android/content/pm/PackageManager.java: the INSTALL_* constants and installStatusToPublicStatus).

/// PackageInstaller.STATUS_*.
pub const STATUS_SUCCESS: i32 = 0;
pub const STATUS_FAILURE: i32 = 1;
const STATUS_FAILURE_ABORTED: i32 = 3;
const STATUS_FAILURE_INVALID: i32 = 4;
const STATUS_FAILURE_CONFLICT: i32 = 5;
const STATUS_FAILURE_INCOMPATIBLE: i32 = 7;

pub const INSTALL_SUCCEEDED: i32 = 1;
const INSTALL_FAILED_INVALID_APK: &str = "INSTALL_FAILED_INVALID_APK";
const INSTALL_FAILED_INTERNAL_ERROR: &str = "INSTALL_FAILED_INTERNAL_ERROR";

/// The results this install path produces: name, legacy code, public status.
const RESULTS: [(&str, i32, i32); 23] = [
    (INSTALL_FAILED_INVALID_APK, -2, STATUS_FAILURE_INVALID),
    (
        "INSTALL_FAILED_DUPLICATE_PACKAGE",
        -5,
        STATUS_FAILURE_CONFLICT,
    ),
    (
        "INSTALL_FAILED_UPDATE_INCOMPATIBLE",
        -7,
        STATUS_FAILURE_CONFLICT,
    ),
    (
        "INSTALL_FAILED_MISSING_SHARED_LIBRARY",
        -9,
        STATUS_FAILURE_INCOMPATIBLE,
    ),
    (
        "INSTALL_FAILED_VERSION_DOWNGRADE",
        -25,
        STATUS_FAILURE_INVALID,
    ),
    (
        "INSTALL_FAILED_PERMISSION_MODEL_DOWNGRADE",
        -26,
        STATUS_FAILURE_INVALID,
    ),
    ("INSTALL_PARSE_FAILED_NOT_APK", -100, STATUS_FAILURE_INVALID),
    (
        "INSTALL_PARSE_FAILED_BAD_MANIFEST",
        -101,
        STATUS_FAILURE_INVALID,
    ),
    (
        "INSTALL_PARSE_FAILED_UNEXPECTED_EXCEPTION",
        -102,
        STATUS_FAILURE_INVALID,
    ),
    (
        "INSTALL_PARSE_FAILED_NO_CERTIFICATES",
        -103,
        STATUS_FAILURE_INVALID,
    ),
    (
        "INSTALL_PARSE_FAILED_INCONSISTENT_CERTIFICATES",
        -104,
        STATUS_FAILURE_INVALID,
    ),
    (
        "INSTALL_PARSE_FAILED_CERTIFICATE_ENCODING",
        -105,
        STATUS_FAILURE_INVALID,
    ),
    (
        "INSTALL_PARSE_FAILED_BAD_PACKAGE_NAME",
        -106,
        STATUS_FAILURE_INVALID,
    ),
    (
        "INSTALL_PARSE_FAILED_BAD_SHARED_USER_ID",
        -107,
        STATUS_FAILURE_INVALID,
    ),
    (
        "INSTALL_PARSE_FAILED_MANIFEST_MALFORMED",
        -108,
        STATUS_FAILURE_INVALID,
    ),
    (
        "INSTALL_PARSE_FAILED_MANIFEST_EMPTY",
        -109,
        STATUS_FAILURE_INVALID,
    ),
    (
        "INSTALL_FAILED_CPU_ABI_INCOMPATIBLE",
        -16,
        STATUS_FAILURE_INCOMPATIBLE,
    ),
    (INSTALL_FAILED_INTERNAL_ERROR, -110, STATUS_FAILURE),
    (
        "INSTALL_FAILED_NO_MATCHING_ABIS",
        -113,
        STATUS_FAILURE_INCOMPATIBLE,
    ),
    (
        "INSTALL_FAILED_MULTI_ARCH_NOT_MATCH_ALL_NATIVE_ABIS",
        -131,
        STATUS_FAILURE,
    ),
    ("INSTALL_FAILED_ABORTED", -115, STATUS_FAILURE_ABORTED),
    (
        "INSTALL_FAILED_MISSING_SPLIT",
        -28,
        STATUS_FAILURE_INCOMPATIBLE,
    ),
    ("INSTALL_FAILED_SESSION_INVALID", -116, STATUS_FAILURE),
];

/// (legacy code, public status) of result `name`; a name not listed is INSTALL_FAILED_INTERNAL_ERROR's.
pub fn of(name: &str) -> (i32, i32) {
    RESULTS
        .iter()
        .find(|r| r.0 == name)
        .map_or((-110, STATUS_FAILURE), |r| (r.1, r.2))
}

/// The number after `marker` in `text`: `<marker><number>:`.
fn number_after(text: &str, marker: &str) -> Option<i32> {
    text.split_once(marker)
        .and_then(|(_, rest)| rest.split_once(':'))
        .and_then(|(n, _)| n.parse::<i32>().ok())
}

/// The result name of the installer's refusal, its text holding `parse error <number>: <message>` (the parser's, a number not listed is INSTALL_FAILED_INVALID_APK) or `native error <number>: <name>` (the native-code
/// choice's PackageManagerException, a number not listed is INSTALL_FAILED_INTERNAL_ERROR, derivePackageAbi's catch-all); a text with neither is INSTALL_FAILED_INVALID_APK.
pub fn of_verdict(verdict: &str) -> &'static str {
    let (number, unlisted) = match number_after(verdict, "native error ") {
        Some(n) => (Some(n), INSTALL_FAILED_INTERNAL_ERROR),
        None => (
            number_after(verdict, "parse error "),
            INSTALL_FAILED_INVALID_APK,
        ),
    };
    RESULTS
        .iter()
        .find(|r| Some(r.1) == number)
        .map_or(unlisted, |r| r.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PackageManager.installStatusToPublicStatus and the constants, by hand.
    #[test]
    fn results_map_to_their_public_status() {
        assert_eq!(of("INSTALL_FAILED_VERSION_DOWNGRADE"), (-25, 4));
        assert_eq!(of("INSTALL_FAILED_UPDATE_INCOMPATIBLE"), (-7, 5));
        assert_eq!(of("INSTALL_FAILED_ABORTED"), (-115, 3));
        assert_eq!(of("INSTALL_FAILED_SOMETHING_ELSE"), (-110, 1));
    }

    #[test]
    fn a_parse_verdict_names_its_result() {
        assert_eq!(
            of_verdict("session 3: atl-installer exited 1: parse error -104: x"),
            "INSTALL_PARSE_FAILED_INCONSISTENT_CERTIFICATES"
        );
        assert_eq!(
            of_verdict("parse error -2: x"),
            "INSTALL_FAILED_INVALID_APK"
        );
        assert_eq!(of_verdict("no verdict"), "INSTALL_FAILED_INVALID_APK");
    }

    /// PackageManager.java: INSTALL_FAILED_CPU_ABI_INCOMPATIBLE = -16, INSTALL_FAILED_NO_MATCHING_ABIS = -113, INSTALL_FAILED_MULTI_ARCH_NOT_MATCH_ALL_NATIVE_ABIS = -131; installStatusToPublicStatus (:10721-10785) gives the first two
    /// STATUS_FAILURE_INCOMPATIBLE (7) and -131 the default STATUS_FAILURE (1).
    #[test]
    fn a_native_verdict_names_its_result() {
        let line = |code: i32, name: &str| {
            format!(
                "session 3: atl-installer exited exit status: 1: atl-installer: x: native error {code}: {name}"
            )
        };
        for (code, name, status) in [
            (
                -131,
                "INSTALL_FAILED_MULTI_ARCH_NOT_MATCH_ALL_NATIVE_ABIS",
                1,
            ),
            (-113, "INSTALL_FAILED_NO_MATCHING_ABIS", 7),
            (-16, "INSTALL_FAILED_CPU_ABI_INCOMPATIBLE", 7),
        ] {
            let result = of_verdict(&line(code, name));
            assert_eq!(result, name);
            assert_eq!(of(result), (code, status), "{name}");
        }
        assert_eq!(
            of_verdict(&line(-999, "unnamed")),
            "INSTALL_FAILED_INTERNAL_ERROR"
        );
    }
}
