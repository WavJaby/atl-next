// SPDX-License-Identifier: AGPL-3.0-or-later
//! Refusals: a parcelable (or a part of one) without a codec refuses to encode or decode, counted per Java name so a run shows what it met.
//! The impls expand libbinder_rs's impl_(de)serialize_for_unstructured_parcelable, which name `Option` / `StatusCode` unqualified: hence the imports in each `const _` block, and the
//! generator's `_` suffix on a Java class of such a name (bp2ninja aidlcrates.go rustName).

use binder::StatusCode;

/// An opaque type's only field: libbinder_rs reads arrays in place only of types whose Option is no larger (Deserialize::ASSERT_UNINIT_SIZE_AND_ALIGNMENT), so a zero-size marker will not do.
pub type Niche = std::num::NonZeroU8;
pub const NICHE: Niche = Niche::MIN;

/// Counts one refusal of `what` (a Java class or field) as `refused-parcel <what>` (atl-diag) and returns the status to fail with.
/// A refusal reaches the caller only as BAD_VALUE (Java: IllegalArgumentException), so `what` is also the cause the reply hook prints on that API's line.
pub fn refuse(what: &'static str) -> StatusCode {
    atl_diag::set_cause(what);
    atl_diag::count(atl_diag::REFUSED_PARCEL, what, None);
    StatusCode::BAD_VALUE
}

/// An unstructured parcelable without a codec: `opaque!(Name, "java.Name")` or `opaque!(Name<T>, "java.Name")`.
#[macro_export]
macro_rules! opaque {
    ($name:ident, $java:literal) => {
        #[doc = concat!("`", $java, "`: no codec; encoding or decoding one is refused and counted (`refused`).")]
        #[derive(Debug, Clone, PartialEq)]
        pub struct $name {
            _private: $crate::Niche,
        }
        impl std::default::Default for $name {
            fn default() -> Self {
                $name { _private: $crate::NICHE }
            }
        }
        const _: () = {
            use binder::StatusCode;
            use std::option::Option;
            impl binder::binder_impl::UnstructuredParcelable for $name {
                fn write_to_parcel(&self, _: &mut binder::binder_impl::BorrowedParcel<'_>) -> std::result::Result<(), StatusCode> {
                    Err($crate::refuse($java))
                }
                fn from_parcel(_: &binder::binder_impl::BorrowedParcel<'_>) -> std::result::Result<Self, StatusCode> {
                    Err($crate::refuse($java))
                }
            }
            binder::impl_serialize_for_unstructured_parcelable!($name);
            binder::impl_deserialize_for_unstructured_parcelable!($name);
        };
    };
    ($name:ident < $($t:ident),+ >, $java:literal) => {
        #[doc = concat!("`", $java, "`: no codec; encoding or decoding one is refused and counted (`refused`).")]
        #[derive(Debug, Clone, PartialEq)]
        // defaults: framework AIDL also names generic parcelables raw (`ParceledListSlice`, `AndroidFuture`), which Java allows
        pub struct $name<$($t = ()),+> {
            _private: ($crate::Niche, std::marker::PhantomData<($($t,)+)>),
        }
        impl<$($t),+> std::default::Default for $name<$($t),+> {
            fn default() -> Self {
                $name { _private: ($crate::NICHE, std::marker::PhantomData) }
            }
        }
        const _: () = {
            use binder::StatusCode;
            use std::option::Option;
            impl<$($t),+> binder::binder_impl::UnstructuredParcelable for $name<$($t),+> {
                fn write_to_parcel(&self, _: &mut binder::binder_impl::BorrowedParcel<'_>) -> std::result::Result<(), StatusCode> {
                    Err($crate::refuse($java))
                }
                fn from_parcel(_: &binder::binder_impl::BorrowedParcel<'_>) -> std::result::Result<Self, StatusCode> {
                    Err($crate::refuse($java))
                }
            }
            binder::impl_serialize_for_unstructured_parcelable!($name<$($t),+>);
            binder::impl_deserialize_for_unstructured_parcelable!($name<$($t),+>);
        };
    };
}

/// A hand-written codec (a `parts::Part`) as an unstructured parcelable: UnstructuredParcelable, Serialize, Deserialize.
#[macro_export]
macro_rules! codec {
    ($name:ident) => {
        const _: () = {
            use binder::StatusCode;
            use std::option::Option;
            impl binder::binder_impl::UnstructuredParcelable for $name {
                fn write_to_parcel(
                    &self,
                    p: &mut binder::binder_impl::BorrowedParcel<'_>,
                ) -> std::result::Result<(), StatusCode> {
                    $crate::parts::Part::write(self, p)
                }
                fn from_parcel(
                    p: &binder::binder_impl::BorrowedParcel<'_>,
                ) -> std::result::Result<Self, StatusCode> {
                    $crate::parts::Part::read(p)
                }
            }
            binder::impl_serialize_for_unstructured_parcelable!($name);
            binder::impl_deserialize_for_unstructured_parcelable!($name);
        };
    };
}
