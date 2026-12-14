// SPDX-License-Identifier: MIT
//! android.content.pm.ParceledListSlice: content/pm/BaseParceledListSlice.java writeToParcel (:172-195) / BaseParceledListSlice(Parcel) (:60-100). Wire: int32 N; for N > 0 the element class name
//! (writeParcelableCreator: writeString of the class name), then int32 1 and the element's writeToParcel for each element while the parcel is below `IBinder.getSuggestedMaxIpcSizeBytes()`; if some are
//! left, int32 0 and a binder the reader asks for the rest ([`Retriever`]).
//! The Java class is generic and AIDL names it raw, so the stubs decode it without knowing the element type: the class name on the wire picks the element codec from [`elements!`]'s table. A class with no
//! row is refused (counted, and named on stderr): inline elements carry no length, so an element no codec reads cannot be skipped. Adding an element kind is one row.

use std::ffi::CStr;
use std::io::Write;
use std::sync::OnceLock;

use binder::binder_impl::{
    Binder, BorrowedParcel, FIRST_CALL_TRANSACTION, InterfaceClass, Remotable, TransactionCode,
};
use binder::{Interface, StatusCode};

use super::FeatureInfo::FeatureInfo;
use super::InstrumentationInfo::InstrumentationInfo;
use super::PackageInfo::PackageInfo;
use super::PackageInstaller_SessionInfo::PackageInstaller_SessionInfo;
use super::PackageManager_Property::PackageManager_Property;
use super::ResolveInfo::ResolveInfo;
use super::ShortcutInfo::ShortcutInfo;
use crate::codecs::android::app::NotificationChannel::NotificationChannel;
use crate::codecs::android::app::NotificationChannelGroup::NotificationChannelGroup;
use crate::codecs::android::app::ServiceStartArgs::ServiceStartArgs;
use crate::codecs::android::app::job::JobInfo::JobInfo;
use crate::parcel::*;
use crate::parts::*;

/// `IBinder.getSuggestedMaxIpcSizeBytes()`: 64 KiB (IBinder.java).
const MAX_IPC_SIZE: i32 = 64 * 1024;

/// An element class a list can carry: its Java class name (what writeParcelableCreator writes) and its place in [`Element`].
pub trait ListElement: Part + Clone + 'static {
    const CLASS: &'static str;
    fn wrap(self) -> Element;
    fn unwrap(e: &Element) -> Option<&Self>;
}

/// The element table: one row per modelled element class (Rust type => Java class name).
macro_rules! elements {
    ($($ty:ident => $class:literal),* $(,)?) => {
        /// One element of a list, of whichever modelled class the list carries; boxed, as the classes differ widely in size (PackageInfo vs FeatureInfo).
        // nested Java classes keep their flattened names (`Outer_Inner`)
        #[allow(non_camel_case_types)]
        #[derive(Debug, Clone)]
        pub enum Element {
            $($ty(Box<$ty>),)*
        }

        impl Element {
            fn class(&self) -> &'static str {
                match self {
                    $(Element::$ty(_) => $class,)*
                }
            }
            fn write(&self, p: &mut In<'_>) -> Result<()> {
                match self {
                    $(Element::$ty(e) => e.write(p),)*
                }
            }
            /// The reader of `class`'s elements; None for a class with no row.
            fn reader(class: &str) -> Option<fn(&In<'_>) -> Result<Element>> {
                match class {
                    $($class => Some(|p| $ty::read(p).map(|v| Element::$ty(Box::new(v)))),)*
                    _ => None,
                }
            }
        }

        $(impl ListElement for $ty {
            const CLASS: &'static str = $class;
            fn wrap(self) -> Element {
                Element::$ty(Box::new(self))
            }
            fn unwrap(e: &Element) -> Option<&Self> {
                match e {
                    Element::$ty(x) => Some(x.as_ref()),
                    #[allow(unreachable_patterns)]
                    _ => None,
                }
            }
        })*
    };
}

elements! {
    // IPackageManager.queryInstrumentationAsUser's reply
    InstrumentationInfo => "android.content.pm.InstrumentationInfo",
    // IPackageManager.getSystemAvailableFeatures' reply
    FeatureInfo => "android.content.pm.FeatureInfo",
    // IPackageManager.getInstalledPackages' reply
    PackageInfo => "android.content.pm.PackageInfo",
    // IPackageManager.queryIntentServices' reply
    ResolveInfo => "android.content.pm.ResolveInfo",
    // INotificationManager.createNotificationChannels / getNotificationChannels
    NotificationChannel => "android.app.NotificationChannel",
    // INotificationManager.createNotificationChannelGroups / getNotificationChannelGroups(WithoutChannels)
    NotificationChannelGroup => "android.app.NotificationChannelGroup",
    // IJobScheduler.getAllPendingJobs / getAllPendingJobsInNamespace
    JobInfo => "android.app.job.JobInfo",
    // IApplicationThread.scheduleServiceArgs: the delivered starts of a started service
    ServiceStartArgs => "android.app.ServiceStartArgs",
    // IShortcutService.setDynamicShortcuts / addDynamicShortcuts / updateShortcuts / getShortcuts
    ShortcutInfo => "android.content.pm.ShortcutInfo",
    // IPackageManager.queryProperty's reply (getClass().getName() of the nested class)
    PackageManager_Property => "android.content.pm.PackageManager$Property",
    // IPackageInstaller.getMySessions / getAllSessions
    PackageInstaller_SessionInfo => "android.content.pm.PackageInstaller$SessionInfo",
}

/// AIDL names it raw (`ParceledListSlice`) and typed (`ParceledListSlice<ApplicationStartInfo>`) alike, so the type parameter is only a marker (default `()`, as `opaque!` does for the generic ones): the
/// elements are [`Element`]s, all of one class as Java requires (writeToParcel throws on a mixed list). Impls are written out because derives would bound `T`.
pub struct ParceledListSlice<T = ()> {
    items: Vec<Element>,
    _element: std::marker::PhantomData<fn() -> T>,
}

impl<T> ParceledListSlice<T> {
    /// A list of `items`, one class.
    pub fn new<E: ListElement>(items: Vec<E>) -> Self {
        ParceledListSlice {
            items: items.into_iter().map(ListElement::wrap).collect(),
            _element: std::marker::PhantomData,
        }
    }

    /// The elements of class `E`; an element of another class is left out (a list holds one class, so a list of another class yields nothing).
    pub fn of<E: ListElement>(&self) -> impl Iterator<Item = &E> {
        self.items.iter().filter_map(E::unwrap)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl<T> Default for ParceledListSlice<T> {
    fn default() -> Self {
        ParceledListSlice {
            items: Vec::new(),
            _element: std::marker::PhantomData,
        }
    }
}

impl<T> Clone for ParceledListSlice<T> {
    fn clone(&self) -> Self {
        ParceledListSlice {
            items: self.items.clone(),
            _element: std::marker::PhantomData,
        }
    }
}

impl<T> std::fmt::Debug for ParceledListSlice<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParceledListSlice")
            .field("items", &self.items)
            .finish()
    }
}

/// Writes int32 1 and the element for each of `items` while the parcel is below [`MAX_IPC_SIZE`]; how many it wrote.
fn write_elements(p: &mut In<'_>, items: &[Element]) -> Result<usize> {
    let mut n = 0;
    for item in items {
        if p.get_data_size() >= MAX_IPC_SIZE {
            break;
        }
        w_i32(p, 1)?;
        item.write(p)?;
        n += 1;
    }
    Ok(n)
}

/// The binder a split list ends with (BaseParceledListSlice.writeToParcel's anonymous Binder): FIRST_CALL_TRANSACTION with an index answers no exception, then the elements from that index while the reply is
/// below the limit, then int32 0 if some are left. Java calls it with a plain Parcel, so its class takes no interface token.
struct Retriever {
    items: Vec<Element>,
}

impl Remotable for Retriever {
    fn get_descriptor() -> &'static str {
        "atl.ParceledListSliceRetriever"
    }

    fn on_transact(
        &self,
        code: TransactionCode,
        data: &BorrowedParcel<'_>,
        reply: &mut BorrowedParcel<'_>,
    ) -> Result<()> {
        if code != FIRST_CALL_TRANSACTION {
            return Err(StatusCode::UNKNOWN_TRANSACTION);
        }
        let from = usize::try_from(r_i32(data)?).map_err(|_| StatusCode::BAD_VALUE)?;
        let rest = self.items.get(from..).ok_or(StatusCode::BAD_VALUE)?;
        w_i32(reply, 0)?; // Parcel.writeNoException
        if write_elements(reply, rest)? < rest.len() {
            w_i32(reply, 0)?;
        }
        Ok(())
    }

    fn on_dump(&self, _: &mut dyn Write, _: &[&CStr]) -> Result<()> {
        Ok(())
    }

    fn on_shell_command(&self, _: &mut dyn Write, _: &mut dyn Write, _: &[&CStr]) -> Result<i32> {
        Err(StatusCode::UNKNOWN_TRANSACTION)
    }

    fn get_class() -> InterfaceClass {
        static CLASS: OnceLock<InterfaceClass> = OnceLock::new();
        *CLASS.get_or_init(|| InterfaceClass::new::<Binder<Retriever>>().without_interface_token())
    }
}

impl<T> Part for ParceledListSlice<T> {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, len_i32(self.items.len())?)?;
        let Some(first) = self.items.first() else {
            return Ok(());
        };
        let class = first.class();
        w_str16(p, &Some(class.to_owned()))?;
        if self.items.iter().any(|item| item.class() != class) {
            return Err(crate::refuse(
                "android.content.pm.ParceledListSlice (mixed classes)",
            ));
        }
        let inline = write_elements(p, &self.items)?;
        if inline < self.items.len() {
            w_i32(p, 0)?;
            let rest = Retriever {
                items: self.items.clone(),
            };
            w_binder(p, &Some(Binder::new(rest).as_binder()))?;
        }
        Ok(())
    }

    /// The inline form only: every element follows (the int32 1 before each). A list the sender split (an int32 0 and a binder to fetch the rest) or of a class with no row is refused.
    fn read(p: &In<'_>) -> Result<Self> {
        let n = r_i32(p)?;
        if n <= 0 {
            return Ok(ParceledListSlice::default());
        }
        let class = r_str16(p)?.unwrap_or_default();
        let Some(read) = Element::reader(&class) else {
            let _ = writeln!(
                std::io::stderr(),
                "parcelables: ParceledListSlice element class {class} has no codec"
            );
            return Err(crate::refuse(
                "android.content.pm.ParceledListSlice (element class)",
            ));
        };
        let items = (0..n)
            .map(|_| match r_i32(p)? {
                1 => read(p),
                _ => Err(crate::refuse(
                    "android.content.pm.ParceledListSlice (split list)",
                )),
            })
            .collect::<Result<_>>()?;
        Ok(ParceledListSlice {
            items,
            _element: std::marker::PhantomData,
        })
    }
}

// crate::codec! for a generic type (its names are those of the macro's non-generic arm)
const _: () = {
    use binder::StatusCode;
    use std::option::Option;
    impl<T> binder::binder_impl::UnstructuredParcelable for ParceledListSlice<T> {
        fn write_to_parcel(
            &self,
            p: &mut binder::binder_impl::BorrowedParcel<'_>,
        ) -> std::result::Result<(), StatusCode> {
            Part::write(self, p)
        }
        fn from_parcel(
            p: &binder::binder_impl::BorrowedParcel<'_>,
        ) -> std::result::Result<Self, StatusCode> {
            Part::read(p)
        }
    }
    binder::impl_serialize_for_unstructured_parcelable!(ParceledListSlice<T>);
    binder::impl_deserialize_for_unstructured_parcelable!(ParceledListSlice<T>);
};
