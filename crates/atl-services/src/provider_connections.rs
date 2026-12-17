// SPDX-License-Identifier: AGPL-3.0-or-later
//! ContentProviderConnection: what one client process holds of one provider, as stable and unstable reference counts behind a binder token the client names it by
//! (ContentProviderHelper incProviderCountLocked / decProviderCountLocked, refContentProvider; ContentProviderConnection.adjustCounts).
//! A stable reference means the client cannot outlive the provider, an unstable one that it can. A provider with a live connection holds its process.
//! Not modelled: killing the stable clients of a dying provider and telling its unstable ones (removeDyingProviderLocked :1832-1871); the connection is only marked dead.

use binder::{ExceptionCode, SpIBinder, Status};

/// decProviderCountLocked's delay before the last reference goes, so that a quick re-acquire does not churn the provider (:1511-1517).
pub(crate) const REMOVE_DELAY_MS: u64 = 5_000;

/// (package, class) of a provider.
pub(crate) type ProviderKey = (String, String);

struct Connection {
    id: u64,
    token: SpIBinder,
    provider: ProviderKey,
    client: i32,
    stable: i32,
    unstable: i32,
    /// its provider's record is gone
    dead: bool,
}

/// What removeContentProvider leaves to do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Release {
    /// another reference remains: this one is gone already
    Done,
    /// the last one: [`Connections::finish`] of this connection after [`REMOVE_DELAY_MS`]
    Later(u64),
}

#[derive(Default)]
pub(crate) struct Connections {
    list: Vec<Connection>,
    last_id: u64,
}

fn state_error(what: String) -> Status {
    Status::new_exception_str(ExceptionCode::ILLEGAL_STATE, Some(what))
}

impl Connections {
    /// incProviderCountLocked: one more reference on `client`'s connection to the live `provider`, which is made when there is none. Its token.
    pub(crate) fn acquire(
        &mut self,
        provider: &ProviderKey,
        client: i32,
        stable: bool,
    ) -> SpIBinder {
        let i = match self
            .list
            .iter()
            .position(|c| !c.dead && c.client == client && &c.provider == provider)
        {
            Some(i) => i,
            None => {
                self.last_id += 1;
                self.list.push(Connection {
                    id: self.last_id,
                    token: crate::token::new(),
                    provider: provider.clone(),
                    client,
                    stable: 0,
                    unstable: 0,
                    dead: false,
                });
                self.list.len() - 1
            }
        };
        let c = &mut self.list[i];
        if stable {
            c.stable += 1;
        } else {
            c.unstable += 1;
        }
        c.token.clone()
    }

    /// The token of `client`'s live connection to `provider`.
    pub(crate) fn token_of(&self, provider: &ProviderKey, client: i32) -> Option<SpIBinder> {
        self.list
            .iter()
            .find(|c| !c.dead && c.client == client && &c.provider == provider)
            .map(|c| c.token.clone())
    }

    /// The connection a call names: a null one is a NullPointerException, a binder that is none of ours an IllegalArgumentException.
    fn named(
        &mut self,
        method: &str,
        token: Option<&SpIBinder>,
    ) -> binder::Result<&mut Connection> {
        let Some(token) = token else {
            return Err(Status::new_exception_str(
                ExceptionCode::NULL_POINTER,
                Some("connection is null"),
            ));
        };
        self.list
            .iter_mut()
            .find(|c| &c.token == token)
            .ok_or_else(|| {
                Status::new_exception_str(
                    ExceptionCode::ILLEGAL_ARGUMENT,
                    Some(format!("{method}: not a ContentProviderConnection")),
                )
            })
    }

    /// refContentProvider: adds the (possibly negative) increments; neither count may drop below 0, nor both reach it. Whether the provider is still alive.
    pub(crate) fn adjust(
        &mut self,
        token: Option<&SpIBinder>,
        stable: i32,
        unstable: i32,
    ) -> binder::Result<bool> {
        let c = self.named("refContentProvider", token)?;
        let s = c.stable.saturating_add(stable);
        if s < 0 {
            return Err(state_error(format!("stableCount < 0: {s}")));
        }
        let u = c.unstable.saturating_add(unstable);
        if u < 0 {
            return Err(state_error(format!("unstableCount < 0: {u}")));
        }
        if s.saturating_add(u) <= 0 {
            return Err(state_error(format!(
                "ref counts can't go to zero here: stable={s} unstable={u}"
            )));
        }
        (c.stable, c.unstable) = (s, u);
        Ok(!c.dead)
    }

    /// removeContentProvider (decProviderCountLocked with its delay).
    pub(crate) fn release(
        &mut self,
        token: Option<&SpIBinder>,
        stable: bool,
    ) -> binder::Result<Release> {
        let c = self.named("removeContentProvider", token)?;
        if c.stable + c.unstable <= 1 {
            return Ok(Release::Later(c.id));
        }
        if stable {
            c.stable -= 1;
        } else {
            c.unstable -= 1;
        }
        Ok(Release::Done)
    }

    /// handleProviderRemoval: drops the reference; the connection goes when none is left (a re-acquire during the delay keeps it). Whether it went.
    pub(crate) fn finish(&mut self, id: u64, stable: bool) -> bool {
        let Some(i) = self.list.iter().position(|c| c.id == id) else {
            return false;
        };
        let c = &mut self.list[i];
        if stable {
            c.stable -= 1;
        } else {
            c.unstable -= 1;
        }
        if c.stable + c.unstable != 0 {
            return false;
        }
        self.list.remove(i);
        true
    }

    /// The provider a connection is to.
    pub(crate) fn provider_of(&mut self, token: Option<&SpIBinder>) -> binder::Result<ProviderKey> {
        self.named("unstableProviderDied", token)
            .map(|c| c.provider.clone())
    }

    /// A client process ended: its connections go.
    pub(crate) fn client_gone(&mut self, client: i32) {
        self.list.retain(|c| c.client != client);
    }

    /// A provider's record went: its connections are dead (their clients still hold the tokens).
    pub(crate) fn provider_gone(&mut self, provider: &ProviderKey) {
        for c in &mut self.list {
            if &c.provider == provider {
                c.dead = true;
            }
        }
    }

    /// Whether some client holds `provider`.
    pub(crate) fn held(&self, provider: &ProviderKey) -> bool {
        self.list.iter().any(|c| !c.dead && &c.provider == provider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ProviderKey {
        (
            "com.example.p".to_owned(),
            "com.example.p.Provider".to_owned(),
        )
    }

    fn exception(r: binder::Result<bool>) -> ExceptionCode {
        r.expect_err("refused").exception_code()
    }

    #[test]
    fn counts_move_by_the_increments_and_never_to_zero_by_ref() {
        let mut all = Connections::default();
        let t = all.acquire(&key(), 7, true);
        assert_eq!(
            all.acquire(&key(), 7, false),
            t,
            "one connection per client"
        );
        assert_ne!(all.acquire(&key(), 8, true), t);
        // stable 1, unstable 1 -> stable 0, unstable 2
        assert!(all.adjust(Some(&t), -1, 1).expect("alive"));
        assert_eq!(
            exception(all.adjust(Some(&t), -1, 0)),
            ExceptionCode::ILLEGAL_STATE
        );
        assert_eq!(
            exception(all.adjust(Some(&t), 0, -3)),
            ExceptionCode::ILLEGAL_STATE
        );
        assert_eq!(
            exception(all.adjust(Some(&t), 0, -2)),
            ExceptionCode::ILLEGAL_STATE
        );
        assert_eq!(
            exception(all.adjust(None, 1, 0)),
            ExceptionCode::NULL_POINTER
        );
        let other = crate::token::new();
        assert_eq!(
            exception(all.adjust(Some(&other), 1, 0)),
            ExceptionCode::ILLEGAL_ARGUMENT
        );
    }

    #[test]
    fn the_last_reference_goes_after_the_delay_unless_reacquired() {
        let mut all = Connections::default();
        let t = all.acquire(&key(), 7, true);
        all.acquire(&key(), 7, true);
        assert_eq!(all.release(Some(&t), true).expect("known"), Release::Done);
        let Release::Later(id) = all.release(Some(&t), true).expect("known") else {
            panic!("the last reference waits");
        };
        assert!(all.held(&key()));
        all.acquire(&key(), 7, false);
        assert!(!all.finish(id, true), "re-acquired during the delay");
        assert!(all.held(&key()));
        let Release::Later(id) = all.release(Some(&t), false).expect("known") else {
            panic!("the last reference waits");
        };
        assert!(all.finish(id, false));
        assert!(!all.held(&key()));
    }

    #[test]
    fn a_dead_provider_or_client_ends_the_hold() {
        let mut all = Connections::default();
        let t = all.acquire(&key(), 7, false);
        all.provider_gone(&key());
        assert!(!all.held(&key()));
        assert!(!all.adjust(Some(&t), 1, 0).expect("still known"), "dead");
        assert_ne!(
            all.acquire(&key(), 7, false),
            t,
            "a new provider, a new connection"
        );
        all.client_gone(7);
        assert!(!all.held(&key()));
    }
}
