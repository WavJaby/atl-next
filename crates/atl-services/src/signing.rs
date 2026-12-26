// SPDX-License-Identifier: Apache-2.0
//! Derived from the Android Open Source Project: frameworks/base/core/java/android/content/pm/SigningDetails.java, frameworks/base/services/core/java/com/android/server/pm/PackageManagerService.java, frameworks/base/services/core/java/com/android/server/pm/InstallPackageHelper.java, frameworks/base/services/core/java/com/android/server/pm/PackageManagerServiceUtils.java, frameworks/base/services/core/java/com/android/server/pm/ReconcilePackageUtils.java
//!
//! The relations between two packages' signers, translated from AOSP frameworks/base core/java/android/content/pm/SigningDetails.java and
//! PackageManagerService.hasSignatureCapability. Every signature decision with key rotation goes through here; each caller names AOSP's own capability.
//! Two certificates are equal when their bytes are (Signature.equals); a past certificate's flags never take part in that.

use std::collections::BTreeSet;

#[cfg(feature = "converter")]
use atl_parcelables::codecs::android::content::pm::PackageInfo::{Signature, SigningDetails};
use sha2::{Digest, Sha256};

/// SigningDetails.CertCapabilities: what a package still grants a previous certificate of its lineage.
pub const INSTALLED_DATA: i32 = 1;
pub const PERMISSION: i32 = 4;
pub const ROLLBACK: i32 = 8;
pub const AUTH: i32 = 16;
/// SigningDetails.PAST_CERT_EXISTS: being in the lineage is enough.
const PAST_CERT_EXISTS: i32 = 0;

/// A package's SigningDetails with the capability flags of its past certificates, which the parcel does not carry (Signature.writeToParcel writes the bytes alone).
/// No signature = UNKNOWN or unsigned: every relation is false.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lineage<'a> {
    signatures: Vec<&'a [u8]>,
    /// mPastSigningCertificates, oldest first, the current signer last; empty without a rotation
    past: Vec<(&'a [u8], i32)>,
}

impl<'a> Lineage<'a> {
    /// `capabilities`: one per past certificate of `details`; a missing one grants nothing.
    #[cfg(feature = "converter")]
    pub fn of(details: Option<&'a SigningDetails>, capabilities: &[i32]) -> Lineage<'a> {
        let Some(SigningDetails::Known {
            signatures,
            past_signing_certificates,
            ..
        }) = details
        else {
            return Lineage::default();
        };
        fn certificates(list: &Option<Vec<Option<Signature>>>) -> impl Iterator<Item = &[u8]> {
            list.iter()
                .flatten()
                .flatten()
                .filter_map(|s| s.bytes.as_deref())
        }
        let flags = capabilities.iter().copied().chain(std::iter::repeat(0));
        Lineage {
            signatures: certificates(signatures).collect(),
            past: certificates(past_signing_certificates).zip(flags).collect(),
        }
    }

    /// A stored row's lineage: each certificate stands as its digest text.
    pub fn by_digest(signers: &'a [String], past: &'a [(String, i32)]) -> Lineage<'a> {
        Lineage {
            signatures: signers.iter().map(String::as_bytes).collect(),
            past: past.iter().map(|(d, f)| (d.as_bytes(), *f)).collect(),
        }
    }

    /// The past certificates with their flags, oldest first, the current signer last.
    pub fn past(&self) -> &[(&'a [u8], i32)] {
        &self.past
    }

    fn unknown(&self) -> bool {
        self.signatures.is_empty()
    }

    /// The lineage without its last entry, the current signer (which holds every capability).
    fn previous(&self) -> &[(&'a [u8], i32)] {
        self.past.split_last().map_or(&[], |(_, previous)| previous)
    }

    /// signaturesMatchExactly (Signature.areExactArraysMatch): the same number, each in the other.
    fn matches_exactly(&self, other: &Lineage) -> bool {
        self.signatures.len() == other.signatures.len()
            && self.signatures.iter().all(|s| other.signatures.contains(s))
            && other.signatures.iter().all(|s| self.signatures.contains(s))
    }

    /// hasCertificateInternal: a previous certificate granted all of `flags`, or the one current signer.
    fn has_certificate(&self, is: impl Fn(&[u8]) -> bool, flags: i32) -> bool {
        self.previous()
            .iter()
            .any(|(cert, granted)| is(cert) && granted & flags == flags)
            || matches!(self.signatures.as_slice(), [signer] if is(signer))
    }

    /// hasSha256Certificate(digest): `digest` is the one current signer's or, whatever its capabilities, a previous one's.
    pub fn has_sha256_certificate(&self, digest: &[u8]) -> bool {
        self.has_certificate(
            |cert| Sha256::digest(cert).as_slice() == digest,
            PAST_CERT_EXISTS,
        )
    }

    /// checkCapability(old, flags): `old` is signed by this package's signer, or by a previous one this package still grants `flags`. Several signers cannot rotate: an exact match only.
    pub fn check_capability(&self, old: &Lineage, flags: i32) -> bool {
        match old.signatures.as_slice() {
            _ if self.unknown() => false,
            [] => false,
            [signer] => self.has_certificate(|cert| cert == *signer, flags),
            _ => self.matches_exactly(old),
        }
    }

    /// hasAncestorOrSelf(old): `old`'s signer is this package's or one it rotated from, whatever its capabilities.
    pub fn has_ancestor_or_self(&self, old: &Lineage) -> bool {
        self.check_capability(old, PAST_CERT_EXISTS)
    }

    /// hasCommonSignerWithCapability(other, flags): this package's signer, or a previous one it still grants `flags`, is anywhere in `other`'s lineage.
    pub fn has_common_signer_with_capability(&self, other: &Lineage, flags: i32) -> bool {
        if self.unknown() || other.unknown() {
            return false;
        }
        if self.signatures.len() > 1 || other.signatures.len() > 1 {
            return self.matches_exactly(other);
        }
        let theirs: BTreeSet<&[u8]> = if other.past.is_empty() {
            other.signatures.iter().copied().collect()
        } else {
            other.past.iter().map(|(cert, _)| *cert).collect()
        };
        self.has_certificate(|cert| theirs.contains(cert), flags)
    }

    /// PackageManagerService.hasSignatureCapability(server, client, capability) (:6843-6850), `self` the server: the client's signer still holds `capability` here, or the client rotated from the server's.
    pub fn has_signature_capability(&self, client: &Lineage, capability: i32) -> bool {
        self.check_capability(client, capability) || client.has_ancestor_or_self(self)
    }

    /// PackageManagerService.isPlatformSigned (:6805-6818), `self` the package.
    pub fn is_platform_signed(&self, platform: &Lineage) -> bool {
        self.has_ancestor_or_self(platform) || platform.check_capability(self, PERMISSION)
    }

    /// The update rule (InstallPackageHelper :2033-2051, PackageManagerServiceUtils.verifySignatures :529-546), `self` the new code: it grants the installed signer its data, or the installed code allows
    /// a rollback to it. Not modelled: PackageInstaller rollbacks (`isRollback`), upgrade key sets.
    pub fn may_replace(&self, installed: &Lineage) -> bool {
        self.check_capability(installed, INSTALLED_DATA)
            || installed.check_capability(self, ROLLBACK)
    }

    /// mergeLineageWith(other, MERGE_RESTRICTED_CAPABILITY): the longer of two lineages of one line, a certificate of both keeping only what both grant. Unrelated or diverged: `self`.
    /// A shared user's SigningDetails are this over its packages (ReconcilePackageUtils :216-244: a joining package's own flags, then the restricted merge with every other member = the same intersection).
    pub fn merge_restricted(self, other: Lineage<'a>) -> Lineage<'a> {
        if self.past.is_empty() {
            return if !other.past.is_empty() && other.has_ancestor_or_self(&self) {
                other
            } else {
                self
            };
        }
        if other.past.is_empty() {
            return self;
        }
        let (newer, older) = if self.has_ancestor_or_self(&other) {
            (&self, &other)
        } else if other.has_ancestor_or_self(&self) {
            (&other, &self)
        } else {
            return self;
        };
        // both walked from the older one's current signer back to the oldest certificate
        let Some(common) = older
            .past
            .last()
            .and_then(|(signer, _)| newer.past.iter().rposition(|(cert, _)| cert == signer))
        else {
            return self;
        };
        let shared = newer.past[..=common]
            .iter()
            .rev()
            .zip(older.past.iter().rev())
            .take_while(|(a, b)| a.0 == b.0)
            .count();
        let (newer_rest, older_rest) = (common + 1 - shared, older.past.len() - shared);
        if newer_rest > 0 && older_rest > 0 {
            return self;
        }
        let mut past = newer.past[..newer_rest].to_vec();
        past.extend(&older.past[..older_rest]);
        past.extend(
            newer.past[newer_rest..=common]
                .iter()
                .zip(&older.past[older_rest..])
                .map(|((cert, a), (_, b))| (*cert, a & b)),
        );
        past.extend(&newer.past[common + 1..]);
        Lineage {
            signatures: newer.signatures.clone(),
            past,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &[u8] = b"a";
    const B: &[u8] = b"b";
    const C: &[u8] = b"c";
    /// apksigner's default for a previous signer: everything but ROLLBACK (INSTALLED_DATA | SHARED_USER_ID | PERMISSION | AUTH).
    const DEFAULT: i32 = 1 | 2 | 4 | 16;

    fn by(signers: &[&'static [u8]]) -> Lineage<'static> {
        Lineage {
            signatures: signers.to_vec(),
            past: Vec::new(),
        }
    }

    /// A lineage, oldest first; its last certificate signs. The last one's own flags are 0: no rule may read them.
    fn line(past: &[(&'static [u8], i32)], signer: &'static [u8]) -> Lineage<'static> {
        let mut past = past.to_vec();
        past.push((signer, 0));
        Lineage {
            signatures: vec![signer],
            past,
        }
    }

    /// The test table of account access (AUTH), both directions, from AOSP's rule.
    #[test]
    fn signature_capability_follows_the_lineage_both_ways() {
        let (old, new) = (by(&[A]), line(&[(A, DEFAULT)], B));
        let withdrawn = line(&[(A, DEFAULT & !AUTH)], B);
        assert!(old.has_signature_capability(&new, AUTH));
        assert!(new.has_signature_capability(&old, AUTH));
        assert!(!withdrawn.has_signature_capability(&old, AUTH));
        // the withdrawn flag is the server's to read, not the client's
        assert!(old.has_signature_capability(&withdrawn, AUTH));
        for other in [&old, &new, &withdrawn] {
            assert!(!other.has_signature_capability(&by(&[C]), AUTH));
            assert!(!by(&[C]).has_signature_capability(other, AUTH));
        }
        // two rotations of one key are not each other's ancestor
        let fork = line(&[(A, DEFAULT)], C);
        assert!(!new.has_signature_capability(&fork, AUTH));
    }

    #[test]
    fn a_capability_is_only_the_one_asked_for() {
        let new = line(&[(A, AUTH)], B);
        assert!(new.check_capability(&by(&[A]), AUTH));
        assert!(!new.check_capability(&by(&[A]), PERMISSION));
        assert!(!new.check_capability(&by(&[A]), AUTH | PERMISSION));
        // the current signer holds all of them, whatever its entry says
        assert!(new.check_capability(&by(&[B]), PERMISSION));
    }

    #[test]
    fn several_signers_match_as_a_set_and_never_partly() {
        assert!(by(&[A, B]).check_capability(&by(&[B, A]), AUTH));
        assert!(!by(&[A, B]).check_capability(&by(&[A]), AUTH));
        assert!(!by(&[A]).check_capability(&by(&[A, B]), AUTH));
        assert!(!by(&[A, B]).has_common_signer_with_capability(&by(&[A]), PERMISSION));
    }

    #[test]
    fn unknown_signers_match_nothing() {
        let none = Lineage::default();
        #[cfg(feature = "converter")]
        for details in [None, Some(&SigningDetails::Unknown)] {
            assert_eq!(Lineage::of(details, &[]), none);
        }
        for other in [&none, &by(&[A])] {
            assert!(!none.has_signature_capability(other, AUTH));
            assert!(!other.has_signature_capability(&none, AUTH));
            assert!(!none.has_common_signer_with_capability(other, PERMISSION));
            assert!(!other.may_replace(&none) && !none.may_replace(other));
        }
    }

    #[test]
    fn a_common_signer_needs_the_definers_grant() {
        // two rotations of A: only A is in both
        let (definer, app) = (line(&[(A, DEFAULT)], B), line(&[(A, 0)], C));
        assert!(definer.has_common_signer_with_capability(&app, PERMISSION));
        assert!(!app.has_common_signer_with_capability(&definer, PERMISSION));
    }

    #[test]
    fn an_update_keeps_data_or_is_an_allowed_rollback() {
        let (old, new) = (by(&[A]), line(&[(A, DEFAULT)], B));
        assert!(new.may_replace(&old));
        assert!(!old.may_replace(&new));
        assert!(old.may_replace(&line(&[(A, ROLLBACK)], B)));
        assert!(!line(&[(A, DEFAULT & !INSTALLED_DATA)], B).may_replace(&old));
        assert!(!by(&[C]).may_replace(&old));
    }

    #[test]
    fn a_digest_matches_one_signer_or_its_lineage() {
        // printf a | sha256sum
        let a = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb";
        let a: Vec<u8> = (0..32)
            .map(|i| u8::from_str_radix(&a[2 * i..2 * i + 2], 16).expect("hex"))
            .collect();
        assert!(by(&[A]).has_sha256_certificate(&a));
        assert!(line(&[(A, 0)], B).has_sha256_certificate(&a));
        assert!(!by(&[A, B]).has_sha256_certificate(&a));
        assert!(!by(&[B]).has_sha256_certificate(&a));
    }

    #[test]
    fn a_shared_users_lineage_is_the_longest_with_the_common_grants() {
        let (auth, no_auth) = (line(&[(A, DEFAULT)], B), line(&[(A, DEFAULT & !AUTH)], B));
        for merged in [
            auth.clone().merge_restricted(no_auth.clone()),
            no_auth.clone().merge_restricted(auth.clone()),
        ] {
            assert_eq!(merged, no_auth);
        }
        assert_eq!(by(&[A]).merge_restricted(auth.clone()), auth);
        // A -> B with B -> C: one line A -> B -> C; B keeps what both entries grant (none here: a current signer's own flags are 0 in these)
        let newer = line(&[(B, DEFAULT)], C);
        let merged = auth.clone().merge_restricted(newer);
        assert_eq!(merged.signatures, [C]);
        assert_eq!(merged.past, [(A, DEFAULT), (B, 0), (C, 0)]);
        // unrelated: the first member's
        assert_eq!(by(&[A]).merge_restricted(by(&[C])), by(&[A]));
    }
}
