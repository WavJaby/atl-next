// SPDX-License-Identifier: AGPL-3.0-or-later
//! The desktop's colour-scheme preference from the xdg-desktop-portal Settings interface (`org.freedesktop.portal.Settings`, namespace `org.freedesktop.appearance`, key `color-scheme`),
//! read the way libadwaita's `AdwSettings` does: one session-bus call for the value, the `SettingChanged` signal for later changes. GTK 4.18 (Debian 13) has no property for it.
//! `ReadOne` (portal Settings v2) first; a portal without it (v1) answers `Read`, whose reply nests the value in a second variant ([`scheme_of`] unwraps both).
//! zbus's own runtime (`default-rt`) runs the connection, driven by `zbus::block_on` from the calling thread, as the notification service does.

use std::future::poll_fn;
use std::pin::Pin;
use std::sync::mpsc::Sender;

use atl_platform_host_api::{ColorScheme, ColorSchemeError, ColorSchemeSource};
use zbus::export::futures_core::Stream;
use zbus::message::Type;
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant, Variant};

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.portal.Settings";
const NAMESPACE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";
const SIGNAL: &str = "SettingChanged";

/// The settings portal on the user's session bus. Each call connects afresh: no state, no tier (a portal that is not there is an error the caller logs once).
#[derive(Debug, Default, Clone, Copy)]
pub struct PortalColorScheme;

/// The scheme in a portal reply: a `u32`, in zero (the signal's and `ReadOne`'s variant already opened) or more nested variants (`Read`'s `v` holding the setting's own `v`). `None` for any other type.
fn scheme_of(value: &Variant<'_>) -> Option<ColorScheme> {
    match value {
        Variant::Variant(inner) => scheme_of(inner),
        Variant::U32(n) => Some(ColorScheme::from_portal(*n)),
        _ => None,
    }
}

fn err(what: &str, e: impl std::fmt::Display) -> ColorSchemeError {
    ColorSchemeError(format!("{what}: {e}"))
}

impl ColorSchemeSource for PortalColorScheme {
    fn color_scheme(&self) -> Result<ColorScheme, ColorSchemeError> {
        zbus::block_on(async {
            let bus = Connection::session()
                .await
                .map_err(|e| err("session bus", e))?;
            let call = |method| {
                bus.call_method(
                    Some(DESTINATION),
                    PATH,
                    Some(INTERFACE),
                    method,
                    &(NAMESPACE, KEY),
                )
            };
            let reply = match call("ReadOne").await {
                Ok(r) => r,
                // a v1 portal has no ReadOne; any other failure fails Read the same way, and its error is the one reported
                Err(zbus::Error::MethodError(..) | zbus::Error::FDO(_)) => {
                    call("Read").await.map_err(|e| err("Read", e))?
                }
                Err(e) => return Err(err("ReadOne", e)),
            };
            let value: OwnedVariant = reply
                .body()
                .deserialize()
                .map_err(|e| err("reply body", e))?;
            scheme_of(&value).ok_or_else(|| err(KEY, format!("not a u32: {:?}", *value)))
        })
    }

    fn watch(&self, changed: Sender<ColorScheme>) -> Result<(), ColorSchemeError> {
        let (bus, mut stream) = zbus::block_on(async {
            let bus = Connection::session()
                .await
                .map_err(|e| err("session bus", e))?;
            let rule = MatchRule::builder()
                .msg_type(Type::Signal)
                .interface(INTERFACE)
                .member(SIGNAL)
                .path(PATH)
                .arg(0, NAMESPACE)
                .arg(1, KEY)
                .build()
                .map_err(|e| err("match rule", e))?;
            let stream = MessageStream::for_match_rule(rule, &bus, None)
                .await
                .map_err(|e| err(SIGNAL, e))?;
            Ok::<_, ColorSchemeError>((bus, stream))
        })?;
        std::thread::Builder::new()
            .name("color-scheme".into())
            .spawn(move || {
                // the connection lives as long as the stream
                let _bus = bus;
                zbus::block_on(async {
                    while let Some(Ok(message)) =
                        poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await
                    {
                        let Ok((_, _, value)) = message
                            .body()
                            .deserialize::<(String, String, OwnedVariant)>()
                        else {
                            continue;
                        };
                        let Some(scheme) = scheme_of(&value) else {
                            continue;
                        };
                        if changed.send(scheme).is_err() {
                            break;
                        }
                    }
                });
            })
            .map_err(|e| err("watch thread", e))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The signal and `ReadOne` carry the u32 in one variant (already opened by the caller); `Read` wraps it in another. Both read the same; a non-u32 reads as nothing.
    #[test]
    fn the_scheme_is_found_in_either_nesting() {
        let dark = Variant::U32(1);
        assert_eq!(scheme_of(&dark), Some(ColorScheme::PreferDark));
        let nested = Variant::Variant(Box::new(Variant::Variant(Box::new(Variant::U32(2)))));
        assert_eq!(scheme_of(&nested), Some(ColorScheme::PreferLight));
        assert_eq!(
            scheme_of(&Variant::U32(0)),
            Some(ColorScheme::NoPreference),
            "0 is a value, not an absence"
        );
        assert_eq!(scheme_of(&Variant::Bool(true)), None);
        assert_eq!(scheme_of(&Variant::from("dark")), None);
    }
}
