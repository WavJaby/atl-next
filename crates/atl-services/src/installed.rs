// SPDX-License-Identifier: AGPL-3.0-or-later
//! The installer's output (atl-services-types `installer_output`) decoded into the upstream types: the PackageInfo, and per component the parsed intent filters PackageInfo does not carry.
//! All or nothing: a frame defect, a parcel a codec refuses, bytes left after a value, a missing or second PackageInfo or uses-library frame, or an intents frame naming no component of its kind is an error naming it.

use std::fmt;
use std::sync::Arc;

use atl_parcelables::android::accounts::AuthenticatorDescription;
use atl_parcelables::android::content::pm::{PackageInfo, PackageManager_Property};
use atl_parcelables::android::content::{Intent, IntentFilter, SyncAdapterType};
use atl_parcelables::codecs::android::content::pm::PackageInfo::SigningDetails;
use atl_parcelables::parts::{ParsedIntentInfo, Part, r_typed_list};
use atl_services_types::compositor_registry::Splash;
use atl_services_types::installer_output::{FrameError, Kind, frames};

use crate::activity::filter_of;
use crate::broadcast;
use binder::StatusCode;
use binder::binder_impl::{Parcel, UnstructuredParcelable};

/// One component's `<intent-filter>`s, in manifest order.
#[derive(Debug, Clone)]
pub struct ComponentIntents {
    /// ActivityIntents .. ProviderIntents
    pub kind: Kind,
    /// the component's class name, as in its PackageInfo entry
    pub name: String,
    intents: Vec<ParsedIntentInfo>,
    /// `intents[i].intent_filter` in the matching rules' form, made by [`ComponentIntents::new`] alone
    forms: Vec<Option<broadcast::Filter>>,
}

impl ComponentIntents {
    pub fn new(kind: Kind, name: String, intents: Vec<ParsedIntentInfo>) -> Self {
        let forms = intents
            .iter()
            .map(|i| i.intent_filter.as_ref().map(filter_of))
            .collect();
        ComponentIntents {
            kind,
            name,
            intents,
            forms,
        }
    }

    /// The `<intent-filter>`s as parsed.
    pub fn intents(&self) -> &[ParsedIntentInfo] {
        &self.intents
    }

    /// Each entry holding a filter: the entry, its filter and the filter's matching form.
    pub fn matching(
        &self,
    ) -> impl Iterator<Item = (&ParsedIntentInfo, &IntentFilter, &broadcast::Filter)> {
        self.intents
            .iter()
            .zip(&self.forms)
            .filter_map(|(i, form)| Some((i, i.intent_filter.as_ref()?, form.as_ref()?)))
    }
}

/// One `<uses-library>` or `<uses-native-library>` as the parse keeps it: a library declared both ways is required only (ParsingPackageUtils.parseUsesLibrary, parseUsesNativeLibrary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsesLibrary {
    pub name: String,
    pub required: bool,
}

/// The manifest's `<queries>` (AndroidPackage.getQueriesPackages / getQueriesIntents / getQueriesProviders; ParsingPackageUtils:1961 adds each `;` token of an authority alone).
#[derive(Debug, Clone, Default)]
pub struct Queries {
    /// `<package android:name>`
    pub packages: Vec<String>,
    /// `<intent>`: the Intent it parses to (action, categories, data, type)
    pub intents: Vec<Intent>,
    /// `<provider android:authorities>`, one per `;` token
    pub providers: Vec<String>,
}

/// SharedLibraryNames.ORG_APACHE_HTTP_LEGACY (services/core/java/com/android/server/pm/parsing/library/SharedLibraryNames.java:35).
pub const ORG_APACHE_HTTP_LEGACY: &str = "org.apache.http.legacy";
/// Build.VERSION_CODES.P (frameworks/base/core/java/android/os/Build.java:1207): targetSdk below it gets the legacy library implicitly.
pub const VERSION_CODES_P: i32 = 28;
/// Build.VERSION_CODES.R (frameworks/base core/java/android/os/Build.java:1241): native `<uses-native-library>`s are enforced for targetSdk above it (SharedLibrariesImpl.java:102-104, `@EnabledAfter(R)`).
pub const VERSION_CODES_R: i32 = 30;

/// The libraries a package uses with the implicit one of PackageBackwardCompatibility's OrgApacheHttpLegacyUpdater (scan time, ScanPackageUtils.java:978):
/// an app targeting below P gets `org.apache.http.legacy` first among its required libraries (OrgApacheHttpLegacyUpdater.java:45-47, PackageSharedLibraryUpdater.java:88-97
/// prefixRequiredLibrary), unless it names the library already, required or optional (isLibraryPresent :58-62). Nothing else changes.
pub fn with_implicit_libraries(
    mut libraries: Vec<UsesLibrary>,
    target_sdk: i32,
) -> Vec<UsesLibrary> {
    let named = libraries.iter().any(|l| l.name == ORG_APACHE_HTTP_LEGACY);
    if target_sdk < VERSION_CODES_P && !named {
        libraries.insert(
            0,
            UsesLibrary {
                name: ORG_APACHE_HTTP_LEGACY.to_owned(),
                required: true,
            },
        );
    }
    libraries
}

#[cfg(test)]
mod implicit_library_tests {
    use super::*;

    fn lib(name: &str, required: bool) -> UsesLibrary {
        UsesLibrary {
            name: name.to_owned(),
            required,
        }
    }

    /// targetSdk 27 (below P) and no declaration: the library comes first, required (prefixRequiredLibrary's addUsesLibrary(0, ...)).
    #[test]
    fn below_p_without_declaration_gets_the_library_first_and_required() {
        assert_eq!(
            with_implicit_libraries(Vec::new(), 27),
            [lib("org.apache.http.legacy", true)]
        );
    }

    /// targetSdk 28 is P itself: the rule's `< P` test fails, nothing is added (AOSP: `targetSdkVersion < Build.VERSION_CODES.P`).
    #[test]
    fn at_p_nothing_is_added() {
        assert!(with_implicit_libraries(Vec::new(), 28).is_empty());
    }

    /// An optional declaration already names the library: isLibraryPresent checks both lists, so nothing changes.
    #[test]
    fn optional_declaration_below_p_is_kept_as_declared() {
        let declared = vec![lib("org.apache.http.legacy", false)];
        assert_eq!(with_implicit_libraries(declared.clone(), 27), declared);
    }

    /// A declaration below P also stays where the manifest put it: the required list is not reordered.
    #[test]
    fn required_declaration_below_p_is_kept_in_place() {
        let declared = vec![lib("a.req", true), lib("org.apache.http.legacy", true)];
        assert_eq!(with_implicit_libraries(declared.clone(), 27), declared);
    }

    /// At P a declared library is only what the manifest says, same as below P without the rule.
    #[test]
    fn at_p_declared_libraries_are_unchanged() {
        let declared = vec![lib("a.req", true), lib("b.opt", false)];
        assert_eq!(with_implicit_libraries(declared.clone(), 28), declared);
    }

    /// Below P the implicit library goes in front of the manifest's libraries, which keep their order (required first, as the installer lists them).
    #[test]
    fn below_p_prefixes_before_the_manifest_order() {
        let declared = vec![lib("b.req", true), lib("a.opt", false)];
        assert_eq!(
            with_implicit_libraries(declared, 27),
            [
                lib("org.apache.http.legacy", true),
                lib("b.req", true),
                lib("a.opt", false)
            ]
        );
    }
}

/// A decoded installer output.
#[derive(Debug, Clone)]
pub struct Installed {
    pub package: PackageInfo,
    pub intents: Vec<ComponentIntents>,
    /// required ones first, each list in manifest order
    pub libraries: Vec<UsesLibrary>,
    /// the `<uses-native-library>`s, the same order and rule; enforced by the install for targetSdk above R only
    pub native_libraries: Vec<UsesLibrary>,
    /// manifest `forceQueryable` (AndroidPackage.isForceQueryable)
    pub force_queryable: bool,
    pub queries: Queries,
    /// manifest `<protected-broadcast>`s (AndroidPackage.getProtectedBroadcasts), as parsed: the install keeps them for a system package only
    pub protected_broadcasts: Vec<String>,
    /// manifest `<property>`s, application ones first, then per component kind (PackageProperty.addAllProperties order)
    pub properties: Vec<Declared>,
    /// the `<account-authenticator>`s the installer read, in service order (AccountAuthenticatorCache)
    pub authenticators: Vec<Authenticator>,
    /// the `<sync-adapter>`s the installer read, in service order (SyncAdaptersCache)
    pub sync_adapters: Vec<SyncAdapter>,
    /// the MAIN/LAUNCHER candidate activities in PackageInfo order, enabled or not
    pub launcher: Vec<LauncherActivity>,
    /// the activities whose theme leaves the one below them visible (ActivityRecord.mOccludesParent false)
    pub see_through: Vec<String>,
    /// the capability flags of the PackageInfo's past signing certificates, one each (signing.rs `Lineage`)
    pub past_capabilities: Vec<i32>,
}

/// One launcher candidate: what a launcher shows of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherActivity {
    /// the class name, an activity of the PackageInfo
    pub name: String,
    /// the manifest's `enabled`: the component's state until setComponentEnabledSetting changes it
    pub enabled: bool,
    /// (BCP-47 locale, label): the default configuration's first, its locale empty, then one per locale of the APKs
    pub labels: Vec<(String, String)>,
    /// PNG; None when the installer ran without `--launcher-icons`
    pub icon: Option<Vec<u8>>,
    /// The theme's starting window, when eligible.
    pub splash: Option<StartingWindow>,
}

/// A launcher activity's starting window, as its theme gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartingWindow {
    /// windowDisablePreview: no starting window when an app starts the activity
    pub disable_preview: bool,
    pub splash: Arc<Splash>,
}

impl StartingWindow {
    /// What a start shows. `by_app`: another app's start; the desktop's launch is Android's Home or SystemUI source, which shows it whatever the theme asks (ActivityRecord#validateStartingWindowTheme).
    pub fn shown(&self, by_app: bool) -> Option<Arc<Splash>> {
        (!(by_app && self.disable_preview)).then(|| Arc::clone(&self.splash))
    }
}

/// One authenticator: the service that declares it and the description read from its XML.
#[derive(Debug, Clone, PartialEq)]
pub struct Authenticator {
    pub service: String,
    pub description: AuthenticatorDescription,
}

/// One sync adapter: the service that declares it and what its XML says.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncAdapter {
    pub service: String,
    pub adapter: SyncAdapterType,
}

/// PackageManager.TYPE_ACTIVITY .. TYPE_APPLICATION (PackageManager.java:854-862): where a `<property>` is declared, queryProperty's `componentType`.
pub const TYPE_ACTIVITY: i32 = 1;
pub const TYPE_RECEIVER: i32 = 2;
pub const TYPE_SERVICE: i32 = 3;
pub const TYPE_PROVIDER: i32 = 4;
pub const TYPE_APPLICATION: i32 = 5;
/// The PackageFields frame's property lists, in order.
const PROPERTY_LOCATIONS: [i32; 5] = [
    TYPE_APPLICATION,
    TYPE_ACTIVITY,
    TYPE_PROVIDER,
    TYPE_RECEIVER,
    TYPE_SERVICE,
];

/// One manifest `<property>` and where it is declared (a TYPE_* above).
#[derive(Debug, Clone, PartialEq)]
pub struct Declared {
    pub location: i32,
    pub property: PackageManager_Property,
}

/// Why an output does not decode; `frame` is the frame's index.
#[derive(Debug)]
pub enum DecodeError {
    Frame(FrameError),
    /// a codec refused the parcel (`refused`: the refusal names it counted, atl-parcelables `refuse`) or the parcel ended early
    Parcel {
        frame: usize,
        kind: Kind,
        status: StatusCode,
        refused: Vec<String>,
    },
    /// the value ended before its frame did
    Trailing {
        frame: usize,
        kind: Kind,
        consumed: i32,
        size: i32,
    },
    NoPackage,
    SecondPackage {
        frame: usize,
    },
    NoPackageFields,
    SecondPackageFields {
        frame: usize,
    },
    /// a `<uses-library>` or `<uses-native-library>` list that is null or holds a null name
    NullInLibraries {
        frame: usize,
    },
    /// a `<queries>` list that is null or holds a null entry
    NullInQueries {
        frame: usize,
    },
    /// a `<protected-broadcast>` list that is null or holds a null name
    NullInProtectedBroadcasts {
        frame: usize,
    },
    /// a `<property>` list that is null or holds a null element
    NullInProperties {
        frame: usize,
    },
    /// an intents frame without a class name, with a null list or a null element
    NullInIntents {
        frame: usize,
    },
    UnknownComponent {
        frame: usize,
        kind: Kind,
        name: String,
    },
    /// the SigningCapabilities flags are not one per past signing certificate: a lineage is never read without its capabilities
    SigningCapabilities {
        certificates: usize,
        flags: usize,
    },
    /// a launcher frame without a class name, with a negative label count, no default label first or a null locale or label
    BadLauncher {
        frame: usize,
        kind: Kind,
    },
    /// a second LauncherActivity or LauncherIcon frame of one class
    SecondLauncher {
        frame: usize,
        kind: Kind,
        name: String,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Frame(e) => e.fmt(f),
            DecodeError::Parcel {
                frame,
                kind,
                status,
                refused,
            } => {
                write!(
                    f,
                    "installer output: frame {frame} ({kind:?}) refused: {status:?}, refused {refused:?}"
                )
            }
            DecodeError::Trailing {
                frame,
                kind,
                consumed,
                size,
            } => {
                write!(
                    f,
                    "installer output: frame {frame} ({kind:?}) decoded {consumed} of {size} bytes"
                )
            }
            DecodeError::NoPackage => write!(f, "installer output: no PackageInfo frame"),
            DecodeError::SecondPackage { frame } => {
                write!(f, "installer output: a second PackageInfo at frame {frame}")
            }
            DecodeError::NoPackageFields => write!(f, "installer output: no uses-library frame"),
            DecodeError::SecondPackageFields { frame } => {
                write!(
                    f,
                    "installer output: a second uses-library frame at frame {frame}"
                )
            }
            DecodeError::NullInLibraries { frame } => write!(
                f,
                "installer output: frame {frame}: null uses-library or uses-native-library list or name"
            ),
            DecodeError::NullInIntents { frame } => write!(
                f,
                "installer output: frame {frame}: null class name or intent"
            ),
            DecodeError::NullInQueries { frame } => write!(
                f,
                "installer output: frame {frame}: null <queries> list or entry"
            ),
            DecodeError::NullInProtectedBroadcasts { frame } => write!(
                f,
                "installer output: frame {frame}: null <protected-broadcast> list or name"
            ),
            DecodeError::NullInProperties { frame } => write!(
                f,
                "installer output: frame {frame}: null <property> list or entry"
            ),
            DecodeError::UnknownComponent { frame, kind, name } => {
                write!(
                    f,
                    "installer output: frame {frame}: no {kind:?} component {name}"
                )
            }
            DecodeError::SigningCapabilities {
                certificates,
                flags,
            } => write!(
                f,
                "installer output: {flags} signing capability flags for {certificates} past certificates"
            ),
            DecodeError::BadLauncher { frame, kind } => write!(
                f,
                "installer output: frame {frame}: {kind:?} with a null or missing value"
            ),
            DecodeError::SecondLauncher { frame, kind, name } => write!(
                f,
                "installer output: frame {frame}: a second {kind:?} of {name}"
            ),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decodes a whole output.
pub fn decode(data: &[u8]) -> Result<Installed, DecodeError> {
    let frames = frames(data).map_err(DecodeError::Frame)?;
    let mut package = None;
    let mut fields = None;
    let mut intents = Vec::new();
    let mut authenticators = Vec::new();
    let mut sync_adapters = Vec::new();
    let mut launcher: Vec<(usize, LauncherActivity)> = Vec::new();
    let mut icons = Vec::new();
    let mut see_through = Vec::new();
    let mut past_capabilities = Vec::new();
    for (frame, f) in frames.iter().enumerate() {
        let parcel = |status| parcel_error(frame, f.kind, status, Vec::new());
        let p = Parcel::unmarshal(f.parcel).map_err(parcel)?;
        let before = parcel_refusals();
        let decoded = read(&p, f.kind);
        let decoded =
            decoded.map_err(|status| parcel_error(frame, f.kind, status, new_refusals(&before)))?;
        if p.get_data_position() != p.get_data_size() {
            return Err(DecodeError::Trailing {
                frame,
                kind: f.kind,
                consumed: p.get_data_position(),
                size: p.get_data_size(),
            });
        }
        match decoded {
            Value::Package(info) => {
                if package.replace(*info).is_some() {
                    return Err(DecodeError::SecondPackage { frame });
                }
            }
            Value::Fields(f) => {
                let libraries = declared_libraries(f.required, f.optional, frame)?;
                let native_libraries =
                    declared_libraries(f.native_required, f.native_optional, frame)?;
                let intents = f
                    .query_intents
                    .ok_or(DecodeError::NullInQueries { frame })?
                    .into_iter()
                    .collect::<Option<Vec<_>>>()
                    .ok_or(DecodeError::NullInQueries { frame })?;
                let queries = Queries {
                    packages: strings(f.query_packages, frame)?,
                    intents,
                    providers: strings(f.query_providers, frame)?,
                };
                let protected = f
                    .protected_broadcasts
                    .ok_or(DecodeError::NullInProtectedBroadcasts { frame })?
                    .into_iter()
                    .collect::<Option<Vec<_>>>()
                    .ok_or(DecodeError::NullInProtectedBroadcasts { frame })?;
                let mut properties = Vec::new();
                for (location, list) in PROPERTY_LOCATIONS.into_iter().zip(f.properties) {
                    for property in list.ok_or(DecodeError::NullInProperties { frame })? {
                        properties.push(Declared {
                            location,
                            property: property.ok_or(DecodeError::NullInProperties { frame })?,
                        });
                    }
                }
                if fields
                    .replace((
                        libraries,
                        native_libraries,
                        f.force_queryable,
                        queries,
                        protected,
                        properties,
                    ))
                    .is_some()
                {
                    return Err(DecodeError::SecondPackageFields { frame });
                }
            }
            Value::Authenticator(service, description) => {
                let service = service.ok_or(DecodeError::NullInIntents { frame })?;
                authenticators.push((
                    frame,
                    Authenticator {
                        service,
                        description: *description,
                    },
                ));
            }
            Value::SyncAdapter(service, adapter) => {
                let service = service.ok_or(DecodeError::NullInIntents { frame })?;
                sync_adapters.push((frame, SyncAdapter { service, adapter }));
            }
            Value::Launcher(name, enabled, labels, splash) => {
                let bad = || DecodeError::BadLauncher {
                    frame,
                    kind: f.kind,
                };
                let name = name.ok_or_else(bad)?;
                let labels = labels
                    .ok_or_else(bad)?
                    .into_iter()
                    .map(|(tag, label)| Some((tag?, label?)))
                    .collect::<Option<Vec<_>>>()
                    .filter(|l| l.first().is_some_and(|(tag, _)| tag.is_empty()))
                    .ok_or_else(bad)?;
                if launcher.iter().any(|(_, a)| a.name == name) {
                    return Err(DecodeError::SecondLauncher {
                        frame,
                        kind: f.kind,
                        name,
                    });
                }
                launcher.push((
                    frame,
                    LauncherActivity {
                        name,
                        enabled,
                        labels,
                        icon: None,
                        splash,
                    },
                ));
            }
            Value::SeeThrough(names) => {
                for name in names.into_iter().flatten() {
                    see_through.push((frame, name.ok_or(DecodeError::NullInIntents { frame })?));
                }
            }
            Value::Capabilities(flags) => past_capabilities.extend(flags),
            Value::Icon(name, png) => {
                let bad = || DecodeError::BadLauncher {
                    frame,
                    kind: f.kind,
                };
                icons.push((frame, name.ok_or_else(bad)?, png.ok_or_else(bad)?));
            }
            Value::Intents(name, list) => {
                let name = name.ok_or(DecodeError::NullInIntents { frame })?;
                let list = list
                    .into_iter()
                    .collect::<Option<Vec<_>>>()
                    .ok_or(DecodeError::NullInIntents { frame })?;
                intents.push((frame, ComponentIntents::new(f.kind, name, list)));
            }
        }
    }
    let package = package.ok_or(DecodeError::NoPackage)?;
    let certificates = match &package.signing_info {
        Some(SigningDetails::Known {
            past_signing_certificates: Some(past),
            ..
        }) => past.len(),
        _ => 0,
    };
    if certificates != past_capabilities.len() {
        return Err(DecodeError::SigningCapabilities {
            certificates,
            flags: past_capabilities.len(),
        });
    }
    let (libraries, native_libraries, force_queryable, queries, protected_broadcasts, properties) =
        fields.ok_or(DecodeError::NoPackageFields)?;
    let intents = intents
        .into_iter()
        .map(|(frame, c)| {
            if component_names(&package, c.kind).any(|n| n == c.name) {
                Ok(c)
            } else {
                Err(DecodeError::UnknownComponent {
                    frame,
                    kind: c.kind,
                    name: c.name,
                })
            }
        })
        .collect::<Result<_, _>>()?;
    let authenticators = authenticators
        .into_iter()
        .map(|(frame, a)| {
            if component_names(&package, Kind::ServiceIntents).any(|n| n == a.service) {
                Ok(a)
            } else {
                Err(DecodeError::UnknownComponent {
                    frame,
                    kind: Kind::Authenticators,
                    name: a.service,
                })
            }
        })
        .collect::<Result<_, _>>()?;
    let sync_adapters = sync_adapters
        .into_iter()
        .map(|(frame, a)| {
            if component_names(&package, Kind::ServiceIntents).any(|n| n == a.service) {
                Ok(a)
            } else {
                Err(DecodeError::UnknownComponent {
                    frame,
                    kind: Kind::SyncAdapters,
                    name: a.service,
                })
            }
        })
        .collect::<Result<_, _>>()?;
    let see_through = see_through
        .into_iter()
        .map(|(frame, name)| {
            if component_names(&package, Kind::ActivityIntents).any(|n| n == name) {
                Ok(name)
            } else {
                Err(DecodeError::UnknownComponent {
                    frame,
                    kind: Kind::SeeThroughActivities,
                    name,
                })
            }
        })
        .collect::<Result<_, _>>()?;
    for (frame, name, png) in icons {
        let Some((_, activity)) = launcher.iter_mut().find(|(_, a)| a.name == name) else {
            return Err(DecodeError::UnknownComponent {
                frame,
                kind: Kind::LauncherIcon,
                name,
            });
        };
        if activity.icon.replace(png).is_some() {
            return Err(DecodeError::SecondLauncher {
                frame,
                kind: Kind::LauncherIcon,
                name,
            });
        }
    }
    let launcher = launcher
        .into_iter()
        .map(|(frame, a)| {
            if component_names(&package, Kind::ActivityIntents).any(|n| n == a.name) {
                Ok(a)
            } else {
                Err(DecodeError::UnknownComponent {
                    frame,
                    kind: Kind::LauncherActivity,
                    name: a.name,
                })
            }
        })
        .collect::<Result<_, _>>()?;
    Ok(Installed {
        see_through,
        package,
        intents,
        libraries,
        native_libraries,
        force_queryable,
        queries,
        protected_broadcasts,
        properties,
        authenticators,
        sync_adapters,
        launcher,
        past_capabilities,
    })
}

type StringList = Option<Vec<Option<String>>>;

/// One library pair of a PackageFields frame (`<uses-library>` or `<uses-native-library>`, required then optional): a null list or name is refused. The parse's rule
/// (ParsingPackageUtils.parseUsesLibrary :2772-2797 for natives, the same shape for Java): a name declared both ways is required only, no duplicates, required first.
fn declared_libraries(
    required: StringList,
    optional: StringList,
    frame: usize,
) -> Result<Vec<UsesLibrary>, DecodeError> {
    let mut out: Vec<UsesLibrary> = Vec::new();
    for (names, is_required) in [(required, true), (optional, false)] {
        for name in names.ok_or(DecodeError::NullInLibraries { frame })? {
            let name = name.ok_or(DecodeError::NullInLibraries { frame })?;
            if !out.iter().any(|l| l.name == name) {
                out.push(UsesLibrary {
                    name,
                    required: is_required,
                });
            }
        }
    }
    Ok(out)
}

/// The PackageFields parcel's lists and flag, as written.
struct Fields {
    required: StringList,
    optional: StringList,
    native_required: StringList,
    native_optional: StringList,
    force_queryable: bool,
    query_packages: StringList,
    query_providers: StringList,
    query_intents: Option<Vec<Option<Intent>>>,
    protected_broadcasts: StringList,
    /// one list per PROPERTY_LOCATIONS entry
    properties: [Option<Vec<Option<PackageManager_Property>>>; 5],
}

enum Value {
    Package(Box<PackageInfo>),
    Intents(Option<String>, Vec<Option<ParsedIntentInfo>>),
    Fields(Box<Fields>),
    Authenticator(Option<String>, Box<AuthenticatorDescription>),
    SyncAdapter(Option<String>, SyncAdapterType),
    /// class name, enabled, (locale, label) pairs (None: a negative count), starting window
    Launcher(
        Option<String>,
        bool,
        Option<Vec<(Option<String>, Option<String>)>>,
        Option<StartingWindow>,
    ),
    Icon(Option<String>, Option<Vec<u8>>),
    SeeThrough(Option<Vec<Option<String>>>),
    Capabilities(Vec<i32>),
}

fn read(p: &Parcel, kind: Kind) -> Result<Value, StatusCode> {
    let b = p.borrowed_ref();
    Ok(match kind {
        Kind::Package => Value::Package(Box::new(PackageInfo::from_parcel(b)?)),
        // Parcel.writeStringList: the count (-1 for null), then writeString per element -- the binder crate's Option<Vec<Option<String>>> layout
        Kind::PackageFields => Value::Fields(Box::new(Fields {
            required: b.read()?,
            optional: b.read()?,
            native_required: b.read()?,
            native_optional: b.read()?,
            force_queryable: b.read()?,
            query_packages: b.read()?,
            query_providers: b.read()?,
            query_intents: r_typed_list(b)?,
            protected_broadcasts: b.read()?,
            properties: [
                r_typed_list(b)?,
                r_typed_list(b)?,
                r_typed_list(b)?,
                r_typed_list(b)?,
                r_typed_list(b)?,
            ],
        })),
        // Parcel.writeString of the class name, then AuthenticatorDescription.writeToParcel (no presence flag)
        Kind::Authenticators => {
            let service: Option<String> = b.read()?;
            Value::Authenticator(service, Box::new(AuthenticatorDescription::read(b)?))
        }
        // the same shape, SyncAdapterType.writeToParcel
        Kind::SyncAdapters => {
            let service: Option<String> = b.read()?;
            Value::SyncAdapter(service, SyncAdapterType::read(b)?)
        }
        Kind::LauncherActivity => {
            let name = b.read()?;
            let enabled = b.read()?;
            let count: i32 = b.read()?;
            // a negative count is None; a count past the parcel's end fails at the first missing string
            let labels = match u32::try_from(count) {
                Ok(n) => Some(
                    (0..n)
                        .map(|_| Ok((b.read()?, b.read()?)))
                        .collect::<Result<Vec<_>, StatusCode>>()?,
                ),
                Err(_) => None,
            };
            let splash = if b.read::<bool>()? {
                let disable_preview = b.read()?;
                let background: i32 = b.read()?;
                Some(StartingWindow {
                    disable_preview,
                    splash: Arc::new(Splash {
                        background: background as u32,
                        icon_dp: b.read()?,
                        icon: b.read()?,
                    }),
                })
            } else {
                None
            };
            Value::Launcher(name, enabled, labels, splash)
        }
        Kind::LauncherIcon => Value::Icon(b.read()?, b.read()?),
        // a count, then writeString each: the layout of writeStringList
        Kind::SeeThroughActivities => Value::SeeThrough(b.read()?),
        Kind::SigningCapabilities => {
            let count: i32 = b.read()?;
            Value::Capabilities((0..count).map(|_| b.read()).collect::<Result<_, _>>()?)
        }
        _ => {
            let name: Option<String> = b.read()?;
            let list = r_typed_list(b)?.ok_or(StatusCode::UNEXPECTED_NULL)?;
            Value::Intents(name, list)
        }
    })
}

/// A `<queries>` string list: null, or a null entry, is refused.
fn strings(list: StringList, frame: usize) -> Result<Vec<String>, DecodeError> {
    list.ok_or(DecodeError::NullInQueries { frame })?
        .into_iter()
        .map(|s| s.ok_or(DecodeError::NullInQueries { frame }))
        .collect()
}

fn parcel_error(frame: usize, kind: Kind, status: StatusCode, refused: Vec<String>) -> DecodeError {
    DecodeError::Parcel {
        frame,
        kind,
        status,
        refused,
    }
}

/// This process's parcelable refusals so far (atl-parcelables `refuse` counts them as `refused-parcel <what>`): (what, count).
fn parcel_refusals() -> Vec<(String, u64)> {
    atl_diag::counts()
        .into_iter()
        .filter(|(outcome, _, _)| outcome == atl_diag::REFUSED_PARCEL)
        .map(|(_, what, n)| (what, n))
        .collect()
}

/// The refusal names whose count grew since `before`.
fn new_refusals(before: &[(String, u64)]) -> Vec<String> {
    parcel_refusals()
        .into_iter()
        .filter(|(name, n)| {
            before
                .iter()
                .find(|(b, _)| b == name)
                .is_none_or(|(_, m)| n > m)
        })
        .map(|(name, _)| name)
        .collect()
}

/// The class names of the PackageInfo's components of an intents kind.
pub fn component_names(package: &PackageInfo, kind: Kind) -> Box<dyn Iterator<Item = &str> + '_> {
    fn names<'a, T: 'a>(
        list: &'a Option<Vec<Option<T>>>,
        name: fn(&T) -> &Option<String>,
    ) -> Box<dyn Iterator<Item = &'a str> + 'a> {
        Box::new(
            list.iter()
                .flatten()
                .flatten()
                .filter_map(move |c| name(c).as_deref()),
        )
    }
    match kind {
        Kind::ActivityIntents => names(&package.activities, |c| &c.component.item.name),
        Kind::ReceiverIntents => names(&package.receivers, |c| &c.component.item.name),
        Kind::ServiceIntents => names(&package.services, |c| &c.component.item.name),
        Kind::ProviderIntents => names(&package.providers, |c| &c.component.item.name),
        Kind::Package
        | Kind::PackageFields
        | Kind::Authenticators
        | Kind::SyncAdapters
        | Kind::LauncherActivity
        | Kind::LauncherIcon
        | Kind::SeeThroughActivities
        | Kind::SigningCapabilities => Box::new(std::iter::empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atl_parcelables::android::content::pm::ApplicationInfo;
    use atl_parcelables::codecs::android::content::pm::PackageManager_Property::PropertyValue;
    use atl_parcelables::parts::{Part, w_typed_list};
    use atl_services_types::installer_output::write_frame;

    fn app() -> ApplicationInfo {
        let mut ai = ApplicationInfo::default();
        ai.item.package_name = Some("com.example.app".into());
        ai.target_sdk_version = 35;
        ai
    }

    /// A PackageInfo with one activity sharing the package's ApplicationInfo, so the activity's copy is a back-reference.
    fn package_bytes() -> Vec<u8> {
        let mut activity = atl_parcelables::android::content::pm::ActivityInfo::default();
        activity.component.item.name = Some("com.example.app.Main".into());
        activity.component.application_info = Arc::new(app());
        let info = PackageInfo {
            package_name: Some("com.example.app".into()),
            application_info: Some(app()),
            activities: Some(vec![Some(activity)]),
            ..Default::default()
        };
        let mut p = Parcel::new();
        info.write(&mut p.borrowed()).expect("encode");
        p.marshal().expect("marshal")
    }

    /// A package-fields frame as the installer writes it: the `<uses-library>` pair, the `<uses-native-library>` pair (`natives`), forceQueryable, the `<queries>` packages, providers and intents, then the `<protected-broadcast>`s.
    fn fields_bytes_with(
        required: &[&str],
        optional: &[&str],
        natives: (&[&str], &[&str]),
        force_queryable: bool,
        queries: &Queries,
        protected: &[&str],
    ) -> Vec<u8> {
        let mut p = fields_parcel(
            required,
            optional,
            natives,
            force_queryable,
            queries,
            protected,
        );
        for _ in PROPERTY_LOCATIONS {
            w_typed_list::<PackageManager_Property>(&mut p.borrowed(), &Some(Vec::new()))
                .expect("properties");
        }
        p.marshal().expect("marshal")
    }

    /// The PackageFields parcel up to and without its property lists.
    fn fields_parcel(
        required: &[&str],
        optional: &[&str],
        natives: (&[&str], &[&str]),
        force_queryable: bool,
        queries: &Queries,
        protected: &[&str],
    ) -> Parcel {
        let list = |v: &[&str]| Some(v.iter().map(|s| Some((*s).to_owned())).collect::<Vec<_>>());
        let strings = |v: &[String]| Some(v.iter().map(|s| Some(s.clone())).collect::<Vec<_>>());
        let intents: Vec<Option<Intent>> = queries.intents.iter().cloned().map(Some).collect();
        let mut p = Parcel::new();
        p.write(&list(required)).expect("required");
        p.write(&list(optional)).expect("optional");
        p.write(&list(natives.0)).expect("native required");
        p.write(&list(natives.1)).expect("native optional");
        p.write(&force_queryable).expect("forceQueryable");
        p.write(&strings(&queries.packages))
            .expect("query packages");
        p.write(&strings(&queries.providers))
            .expect("query providers");
        w_typed_list(&mut p.borrowed(), &Some(intents)).expect("query intents");
        p.write(&list(protected)).expect("protected broadcasts");
        p
    }

    fn property(name: &str, class: Option<&str>, value: PropertyValue) -> PackageManager_Property {
        PackageManager_Property {
            name: Some(name.to_owned()),
            package_name: Some("a".to_owned()),
            class_name: class.map(str::to_owned),
            value,
        }
    }

    /// The five lists map to TYPE_APPLICATION, ACTIVITY, PROVIDER, RECEIVER, SERVICE in that order (PackageProperty.addAllProperties); a null list or element is refused.
    #[test]
    fn decodes_properties_by_location() {
        let app = property("p.app", None, PropertyValue::Boolean(true));
        let activity = property(
            "p.act",
            Some("a.Main"),
            PropertyValue::String(Some("v".into())),
        );
        let service = property("p.svc", Some("a.Svc"), PropertyValue::Resource(0x7f01_0000));
        let lists = [
            vec![app.clone()],
            vec![activity.clone()],
            vec![],
            vec![],
            vec![service.clone()],
        ];
        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
        let mut p = fields_parcel(&[], &[], (&[], &[]), false, &Queries::default(), &[]);
        for l in &lists {
            w_typed_list(
                &mut p.borrowed(),
                &Some(l.iter().cloned().map(Some).collect()),
            )
            .expect("list");
        }
        write_frame(
            &mut out,
            Kind::PackageFields,
            &p.marshal().expect("marshal"),
        )
        .expect("frame");
        let want = [(5, app), (1, activity), (3, service)]
            .map(|(location, property)| Declared { location, property });
        assert_eq!(decode(&out).expect("decode").properties, want);

        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
        let mut p = fields_parcel(&[], &[], (&[], &[]), false, &Queries::default(), &[]);
        for _ in 0..5 {
            w_typed_list::<PackageManager_Property>(&mut p.borrowed(), &None).expect("list");
        }
        write_frame(
            &mut out,
            Kind::PackageFields,
            &p.marshal().expect("marshal"),
        )
        .expect("frame");
        assert!(matches!(
            decode(&out),
            Err(DecodeError::NullInProperties { .. })
        ));
    }

    fn fields_bytes(required: &[&str], optional: &[&str], force_queryable: bool) -> Vec<u8> {
        fields_bytes_with(
            required,
            optional,
            (&[], &[]),
            force_queryable,
            &Queries::default(),
            &[],
        )
    }

    #[test]
    fn decodes_protected_broadcasts() {
        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
        let fields = fields_bytes_with(
            &[],
            &[],
            (&[], &[]),
            false,
            &Queries::default(),
            &["a.P", "a.Q"],
        );
        write_frame(&mut out, Kind::PackageFields, &fields).expect("frame");
        assert_eq!(
            decode(&out).expect("decode").protected_broadcasts,
            ["a.P", "a.Q"]
        );
    }

    /// A lineage comes with one flags word per past certificate; without its frame, or with another count, the output is refused, never read as "no capability".
    #[test]
    fn past_certificates_need_their_capabilities() {
        use atl_parcelables::codecs::android::content::pm::PackageInfo::Signature;
        let sig = |b: u8| {
            Some(Signature {
                bytes: Some(vec![b]),
            })
        };
        let info = PackageInfo {
            package_name: Some("com.example.app".into()),
            application_info: Some(app()),
            signing_info: Some(SigningDetails::Known {
                signatures: Some(vec![sig(2)]),
                scheme_version: 3,
                public_keys: None,
                past_signing_certificates: Some(vec![sig(1), sig(2)]),
            }),
            ..Default::default()
        };
        let mut p = Parcel::new();
        info.write(&mut p.borrowed()).expect("encode");
        let package = p.marshal().expect("marshal");
        let decoded = |flags: Option<&[i32]>| {
            let mut out = Vec::new();
            write_frame(&mut out, Kind::Package, &package).expect("frame");
            write_frame(
                &mut out,
                Kind::PackageFields,
                &fields_bytes(&[], &[], false),
            )
            .expect("frame");
            if let Some(flags) = flags {
                let mut p = Parcel::new();
                p.write(&(flags.len() as i32)).expect("count");
                for f in flags {
                    p.write(f).expect("flags");
                }
                write_frame(
                    &mut out,
                    Kind::SigningCapabilities,
                    &p.marshal().expect("marshal"),
                )
                .expect("frame");
            }
            decode(&out).map(|i| i.past_capabilities)
        };
        assert_eq!(decoded(Some(&[23, 31])).expect("decode"), [23, 31]);
        for flags in [None, Some(&[23][..])] {
            assert!(matches!(
                decoded(flags),
                Err(DecodeError::SigningCapabilities {
                    certificates: 2,
                    ..
                })
            ));
        }
    }

    fn libraries_bytes(required: &[&str], optional: &[&str]) -> Vec<u8> {
        fields_bytes(required, optional, false)
    }

    #[test]
    fn decodes_force_queryable() {
        for want in [false, true] {
            let mut out = Vec::new();
            write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
            write_frame(&mut out, Kind::PackageFields, &fields_bytes(&[], &[], want))
                .expect("frame");
            assert_eq!(decode(&out).expect("decode").force_queryable, want);
        }
    }

    /// `<queries>` come back as the installer wrote them: the package name, the intent's Intent parcel, the provider authority.
    #[test]
    fn decodes_queries() {
        let queries = Queries {
            packages: vec!["org.a".into()],
            intents: vec![Intent {
                action: Some("com.example.BIND".into()),
                ..Default::default()
            }],
            providers: vec!["auth.one".into()],
        };
        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
        write_frame(
            &mut out,
            Kind::PackageFields,
            &fields_bytes_with(&[], &[], (&[], &[]), false, &queries, &[]),
        )
        .expect("frame");
        let got = decode(&out).expect("decode").queries;
        assert_eq!(got.packages, ["org.a"]);
        assert_eq!(got.providers, ["auth.one"]);
        assert_eq!(got.intents.len(), 1);
        assert_eq!(got.intents[0].action.as_deref(), Some("com.example.BIND"));
    }

    /// A null `<queries>` package list is refused by name (frame 1), not read as no queries.
    #[test]
    fn null_queries_list_is_refused() {
        let none: Option<Vec<Option<String>>> = None;
        let empty: Option<Vec<Option<String>>> = Some(Vec::new());
        let mut p = Parcel::new();
        p.write(&empty).expect("required");
        p.write(&empty).expect("optional");
        p.write(&empty).expect("native required");
        p.write(&empty).expect("native optional");
        p.write(&false).expect("forceQueryable");
        p.write(&none).expect("query packages");
        p.write(&none).expect("query providers");
        w_typed_list::<Intent>(&mut p.borrowed(), &Some(Vec::new())).expect("query intents");
        p.write(&empty).expect("protected broadcasts");
        for _ in PROPERTY_LOCATIONS {
            w_typed_list::<PackageManager_Property>(&mut p.borrowed(), &Some(Vec::new()))
                .expect("properties");
        }
        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
        write_frame(
            &mut out,
            Kind::PackageFields,
            &p.marshal().expect("marshal"),
        )
        .expect("frame");
        assert!(matches!(
            decode(&out),
            Err(DecodeError::NullInQueries { frame: 1 })
        ));
    }

    fn output(package: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, package).expect("frame");
        write_frame(&mut out, Kind::PackageFields, &libraries_bytes(&[], &[])).expect("frame");
        out
    }

    /// The see-through frame names activities of the package; another name is refused, no frame is none.
    #[test]
    fn decodes_the_see_through_activities() {
        let with = |name: &str| {
            let mut out = Vec::new();
            write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
            let fields = libraries_bytes(&[], &[]);
            write_frame(&mut out, Kind::PackageFields, &fields).expect("frame");
            let mut p = Parcel::new();
            p.write(&1i32).expect("write");
            p.write(name).expect("write");
            let bytes = p.marshal().expect("marshal");
            write_frame(&mut out, Kind::SeeThroughActivities, &bytes).expect("frame");
            decode(&out)
        };
        assert_eq!(
            with("com.example.app.Main").expect("decode").see_through,
            ["com.example.app.Main"]
        );
        assert!(with("com.example.app.Gone").is_err());
    }

    /// A LauncherActivity frame as the installer writes it (installer_output): name, enabled, (locale, label) pairs, no starting window.
    fn launcher_frame(out: &mut Vec<u8>, name: &str, enabled: bool, labels: &[(&str, &str)]) {
        let mut p = Parcel::new();
        p.write(name).expect("name");
        p.write(&enabled).expect("enabled");
        p.write(&i32::try_from(labels.len()).expect("count"))
            .expect("count");
        for (locale, label) in labels {
            p.write(*locale).expect("locale");
            p.write(*label).expect("label");
        }
        p.write(&false).expect("splash presence");
        write_frame(out, Kind::LauncherActivity, &p.marshal().expect("marshal")).expect("frame");
    }

    /// The frame's starting window: windowDisablePreview is carried, and withholds the splash from an app's start only.
    #[test]
    fn a_disabled_preview_counts_for_an_apps_start_only() {
        for disable_preview in [false, true] {
            let mut p = Parcel::new();
            p.write("com.example.app.Main").expect("name");
            p.write(&true).expect("enabled");
            p.write(&1i32).expect("labels");
            p.write("").expect("default locale");
            p.write("App").expect("default label");
            p.write(&true).expect("splash presence");
            p.write(&disable_preview).expect("disable preview");
            p.write(&(0xFF20_6090_u32 as i32)).expect("background");
            p.write(&192i32).expect("icon dp");
            p.write(&Some(vec![1u8, 2, 3])).expect("icon");
            let mut out = output(&package_bytes());
            write_frame(
                &mut out,
                Kind::LauncherActivity,
                &p.marshal().expect("marshal"),
            )
            .expect("frame");
            let installed = decode(&out).expect("decode");
            let window = installed.launcher[0]
                .splash
                .as_ref()
                .expect("starting window");
            let splash = Splash {
                background: 0xFF20_6090,
                icon_dp: 192,
                icon: Some(vec![1, 2, 3]),
            };
            assert_eq!(window.shown(false).as_deref(), Some(&splash));
            assert_eq!(window.shown(true).is_none(), disable_preview);
        }
    }

    fn icon_frame(out: &mut Vec<u8>, name: &str, png: &[u8]) {
        let mut p = Parcel::new();
        p.write(name).expect("name");
        p.write(&png.to_vec()).expect("png");
        write_frame(out, Kind::LauncherIcon, &p.marshal().expect("marshal")).expect("frame");
    }

    #[test]
    fn decodes_launcher_frames() {
        const MAIN: &str = "com.example.app.Main";
        let labels = [("", "App"), ("de", "Anwendung")];
        let mut out = output(&package_bytes());
        launcher_frame(&mut out, MAIN, false, &labels);
        let got = decode(&out).expect("without icon");
        assert_eq!(
            got.launcher,
            [LauncherActivity {
                name: MAIN.into(),
                enabled: false,
                labels: vec![
                    (String::new(), "App".into()),
                    ("de".into(), "Anwendung".into())
                ],
                icon: None,
                splash: None,
            }]
        );
        // 5 bytes: the byte array's padding to 4 must be consumed with it
        icon_frame(&mut out, MAIN, &[1, 2, 3, 4, 5]);
        let got = decode(&out).expect("with icon");
        assert_eq!(got.launcher[0].icon.as_deref(), Some(&[1, 2, 3, 4, 5][..]));
        icon_frame(&mut out, MAIN, &[1]);
        assert!(matches!(
            decode(&out),
            Err(DecodeError::SecondLauncher { frame: 4, .. })
        ));
    }

    #[test]
    fn inconsistent_launcher_frames_are_refused() {
        let with = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut out = output(&package_bytes());
            f(&mut out);
            decode(&out).map(|_| ()).map_err(|e| e.to_string())
        };
        let refused = |r: Result<(), String>, want: &str| {
            let e = r.expect_err(want);
            assert!(e.contains(want), "{e}");
        };
        let one = [("", "App")];
        refused(
            with(&|o| icon_frame(o, "com.example.app.Main", &[1])),
            "no LauncherIcon component",
        );
        refused(
            with(&|o| launcher_frame(o, "com.example.app.Other", true, &one)),
            "no LauncherActivity component",
        );
        refused(
            with(&|o| {
                launcher_frame(o, "com.example.app.Main", true, &one);
                launcher_frame(o, "com.example.app.Main", true, &one);
            }),
            "a second LauncherActivity",
        );
        refused(
            with(&|o| launcher_frame(o, "com.example.app.Main", true, &[("de", "App")])),
            "null or missing value",
        );
    }

    #[test]
    fn decodes_uses_libraries_required_first() {
        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
        write_frame(
            &mut out,
            Kind::PackageFields,
            &libraries_bytes(&["a.req"], &["b.opt", "c.opt"]),
        )
        .expect("frame");
        let got = decode(&out).expect("decode").libraries;
        let lib = |name: &str, required| UsesLibrary {
            name: name.to_owned(),
            required,
        };
        assert_eq!(
            got,
            [lib("a.req", true), lib("b.opt", false), lib("c.opt", false)]
        );
    }

    /// The `<uses-native-library>` pair follows the `<uses-library>` pair in the frame (PackageImpl.writeToParcel :3204-3205): the Java lists decode as before, and the frame is read whole.
    #[test]
    fn decodes_native_libraries_after_the_java_ones() {
        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
        write_frame(
            &mut out,
            Kind::PackageFields,
            &fields_bytes_with(
                &["a.req"],
                &["b.opt"],
                (&["n.req"], &["n.opt"]),
                false,
                &Queries::default(),
                &[],
            ),
        )
        .expect("frame");
        let got = decode(&out).expect("decode");
        let lib = |name: &str, required| UsesLibrary {
            name: name.to_owned(),
            required,
        };
        assert_eq!(got.libraries, [lib("a.req", true), lib("b.opt", false)]);
        assert_eq!(
            got.native_libraries,
            [lib("n.req", true), lib("n.opt", false)]
        );
    }

    /// A name declared both ways is required only, in each pair (ParsingPackageUtils.java:2783-2793: `removeUsesOptionalNativeLibrary` on a required one, a
    /// repeat kept once); the required ones stay first in their order.
    #[test]
    fn a_library_declared_both_ways_is_required_only() {
        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
        write_frame(
            &mut out,
            Kind::PackageFields,
            &fields_bytes_with(
                &["j.both"],
                &["j.both", "j.opt"],
                (&["n.both", "n.req"], &["n.both", "n.opt", "n.opt"]),
                false,
                &Queries::default(),
                &[],
            ),
        )
        .expect("frame");
        let got = decode(&out).expect("decode");
        let lib = |name: &str, required| UsesLibrary {
            name: name.to_owned(),
            required,
        };
        assert_eq!(got.libraries, [lib("j.both", true), lib("j.opt", false)]);
        assert_eq!(
            got.native_libraries,
            [lib("n.both", true), lib("n.req", true), lib("n.opt", false)]
        );
    }

    #[test]
    fn missing_or_second_uses_libraries_is_refused() {
        let mut out = Vec::new();
        write_frame(&mut out, Kind::Package, &package_bytes()).expect("frame");
        assert!(matches!(decode(&out), Err(DecodeError::NoPackageFields)));
        let mut out = output(&package_bytes());
        write_frame(&mut out, Kind::PackageFields, &libraries_bytes(&[], &[])).expect("frame");
        assert!(matches!(
            decode(&out),
            Err(DecodeError::SecondPackageFields { frame: 2 })
        ));
    }

    #[test]
    fn decodes_a_squashed_package() {
        let got = decode(&output(&package_bytes())).expect("decode");
        let activity = got.package.activities.unwrap().remove(0).unwrap();
        // the back-reference resolved to the package's own ApplicationInfo
        assert_eq!(activity.component.application_info.target_sdk_version, 35);
        assert_eq!(
            activity
                .component
                .application_info
                .item
                .package_name
                .as_deref(),
            Some("com.example.app")
        );
    }

    #[test]
    fn truncated_parcel_is_refused() {
        let bytes = package_bytes();
        let cut = &bytes[..bytes.len() - 8];
        assert!(matches!(
            decode(&output(cut)),
            Err(DecodeError::Parcel {
                frame: 0,
                kind: Kind::Package,
                ..
            })
        ));
    }

    #[test]
    fn corrupt_frame_length_is_refused() {
        let mut out = output(&package_bytes());
        out[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            decode(&out),
            Err(DecodeError::Frame(FrameError::LengthPastEnd { at: 0, .. }))
        ));
    }

    #[test]
    fn back_reference_to_no_copy_is_refused() {
        let mut bytes = package_bytes();
        // the activity's ApplicationInfo is the last back-reference offset written: a positive int that is not 0. Find it by re-encoding with the activity's copy unsquashed
        // (a different target SDK) -- the two encodings differ from that int on.
        let first_diff = {
            let mut activity = atl_parcelables::android::content::pm::ActivityInfo::default();
            activity.component.item.name = Some("com.example.app.Main".into());
            let mut other = app();
            other.target_sdk_version = 34;
            activity.component.application_info = Arc::new(other);
            let info = PackageInfo {
                package_name: Some("com.example.app".into()),
                application_info: Some(app()),
                activities: Some(vec![Some(activity)]),
                ..Default::default()
            };
            let mut p = Parcel::new();
            info.write(&mut p.borrowed()).expect("encode");
            let full = p.marshal().expect("marshal");
            bytes
                .iter()
                .zip(&full)
                .position(|(a, b)| a != b)
                .expect("encodings differ")
        };
        // the differing int, aligned: the offset (squashed) vs 0 (full copy)
        let at = first_diff / 4 * 4;
        let offset = i32::from_ne_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
        assert!(
            offset > 0,
            "expected a back-reference at byte {at}, found {offset}"
        );
        // point it 4 bytes further back: no copy starts there
        bytes[at..at + 4].copy_from_slice(&(offset + 4).to_ne_bytes());
        match decode(&output(&bytes)) {
            Err(DecodeError::Parcel { refused, .. }) => assert!(
                refused.iter().any(|r| r
                    == "android.content.pm.ApplicationInfo (back-reference to no earlier copy)"),
                "{refused:?}"
            ),
            other => panic!("expected a refused back-reference, got {other:?}"),
        }
    }

    #[test]
    fn intents_of_an_unknown_component_are_refused() {
        let mut out = output(&package_bytes());
        let mut p = Parcel::new();
        p.write(&Some("com.example.app.Other".to_owned()))
            .expect("name");
        p.write(&0i32).expect("empty list");
        write_frame(
            &mut out,
            Kind::ActivityIntents,
            &p.marshal().expect("marshal"),
        )
        .expect("frame");
        assert!(matches!(
            decode(&out),
            Err(DecodeError::UnknownComponent { frame: 2, .. })
        ));
    }
}
