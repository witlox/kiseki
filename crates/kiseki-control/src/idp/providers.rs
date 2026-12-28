//! The providers of one tenant, and what ends when its admin changes them
//! (ADR-059 D2, D4).
//!
//! One counter of the tenant numbers what is entered. Whoever was vouched for carries the
//! number of the key and of the provider that it was vouched for under, and both are
//! compared with the present ones each time. An id would not do: a key can go, and
//! another come under the same id.

use aws_lc_rs::digest;
use kiseki_common::rights::{Groups, Identity, Who};
use serde::{Deserialize, Serialize};

use super::kerberos::{self, NewKey, Services};
use super::{check_keys, vouched, BadProvider, Provider, Refused, SigningKey, Vouched};
use super::{is_name, CLOCKS_DIFFER_S};

/// How many providers a tenant has at most.
pub const MAX_PROVIDERS: usize = 8;
/// How long one of them may be, with its keys. Eight of them, and what is remembered of
/// keys that were taken away, fit into the tenant's record, so that there is always room
/// for ending something.
pub const MAX_PROVIDER_BYTES: usize = 4 * 1024;
/// How many keys that an admin took away are remembered, and in how many bytes.
const MAX_REMOVED: usize = 64;
const MAX_REMOVED_BYTES: usize = 5 * 1024;
/// Of how many providers that are not here now it is remembered how they named people.
const MAX_LEFT: usize = 32;

/// The providers of a tenant.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Providers {
    kept: Vec<Kept>,
    /// The last number that was given out. 0: nobody ever entered a provider.
    counter: u64,
    /// See [`Kept::ended`]; for a provider that is not here now. One that is entered
    /// (again) does not bring back what was ended.
    ended: Option<u64>,
    /// Outlives the provider, so that entering it again does not bring a key back.
    removed: Vec<Removed>,
    /// Outlives them too: the lists that name their people stay.
    left: Vec<Left>,
}

/// A provider and what has to be remembered about it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    /// As the admin entered it, with the keys of now.
    pub provider: Provider,
    /// The number of each of its keys, in their order.
    since: Vec<u64>,
    /// What was vouched for under a lower one does not count.
    pub epoch: u64,
    /// A token that was issued before this second does not count, nor one that does not
    /// say when it was issued.
    pub ended: Option<u64>,
}

/// A key that the admin took away. It does not come back under another id, nor another
/// key under its id, unless the admin says so.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Removed {
    issuer: String,
    id: String,
    /// Of the key, if it was here.
    fingerprint: Option<[u8; 32]>,
}

impl std::fmt::Debug for Removed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Removed")
    }
}

/// A provider that was here, and how it named people.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Left {
    issuer: [u8; 32],
    naming: [u8; 32],
}

impl Left {
    fn of(provider: &Provider) -> Self {
        let kerberos::Naming { claim, realm } = &provider.naming;
        let mut naming = digest::Context::new(&digest::SHA256);
        naming.update(&(claim.len() as u64).to_be_bytes());
        naming.update(claim.as_bytes());
        if let Some(realm) = realm {
            naming.update(&[1, realm.in_subject.into(), realm.ignores_case.into()]);
            naming.update(realm.name.as_bytes());
        }
        let issuer = digest::digest(&digest::SHA256, provider.issuer.as_bytes());
        let bytes = |digest: digest::Digest| {
            let mut bytes = [0; 32];
            bytes.copy_from_slice(digest.as_ref());
            bytes
        };
        Self {
            issuer: bytes(issuer),
            naming: bytes(naming.finish()),
        }
    }
}

impl std::fmt::Debug for Left {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Left")
    }
}

/// Under what somebody was vouched for.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Under {
    /// The provider.
    pub issuer: String,
    /// The number of its key.
    pub key: u64,
    /// See [`Kept::epoch`].
    pub epoch: u64,
}

impl std::fmt::Debug for Under {
    /// Without the issuer: what a tenant's providers are is its own affair (`I-Acc8`).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Under(key {}, epoch {})", self.key, self.epoch)
    }
}

/// What a tenant's admin does to the providers.
#[derive(Clone, PartialEq, Eq)]
pub enum Change {
    /// See [`Providers::enter`].
    Enter {
        /// With its keys, or without if they stay as they are.
        provider: Provider,
        /// Also keys that were taken away.
        bring_back: bool,
        /// Also if its names then mean other people.
        means_others: bool,
    },
    /// See [`Providers::fetched`]: the admin fetched them.
    Fetched {
        /// Whose.
        issuer: String,
        /// All that it publishes.
        keys: Vec<SigningKey>,
    },
    /// See [`Providers::take_away`].
    TakeAway {
        /// Whose.
        issuer: String,
        /// Its id.
        key: String,
    },
    /// See [`Providers::remove`].
    Remove {
        /// Which.
        issuer: String,
    },
    /// The admin enters a keytab: `keys` come beside those that are there.
    AddServiceKeys {
        /// The provider that has their realm.
        issuer: String,
        /// They.
        keys: Vec<NewKey>,
    },
    /// Keys of a service go, for good.
    TakeAwayServiceKeys {
        /// The provider that has its realm.
        issuer: String,
        /// The service's principal without the realm.
        service: String,
        /// Those with this number of the KDC. `None`: all.
        version: Option<u32>,
    },
    /// See [`Providers::end_sessions`].
    End {
        /// Of which provider. `None`: of all.
        issuer: Option<String>,
    },
}

impl Providers {
    /// Makes `change` at `now`, Unix time in seconds. `services` are the tenant's.
    ///
    /// # Errors
    /// See [`BadProvider`]. Neither is to be used then.
    pub fn make(
        &mut self,
        services: &mut Services,
        change: Change,
        now: u64,
    ) -> Result<(), BadProvider> {
        match change {
            Change::Enter {
                provider,
                bring_back,
                means_others,
            } => self.enter(provider, bring_back, means_others),
            Change::Fetched { issuer, keys } => self.fetched(&issuer, keys).map(drop),
            Change::TakeAway { issuer, key } => self.take_away(&issuer, &key),
            Change::Remove { issuer } => self.remove(&issuer),
            Change::End { issuer } => self.end_sessions(issuer.as_deref(), now),
            Change::AddServiceKeys { issuer, keys } => {
                let realm = self.realm_of(&issuer)?.to_owned();
                kerberos::add(services, &realm, keys, || next(&mut self.counter))
            }
            Change::TakeAwayServiceKeys {
                issuer,
                service,
                version,
            } => kerberos::take_away(services, self.realm_of(&issuer)?, &service, version),
        }?;
        // Nobody could take them away any more without their realm.
        services.retain(|_, service| self.of_realm(&service.realm).is_some());
        Ok(())
    }

    fn realm_of(&self, issuer: &str) -> Result<&str, BadProvider> {
        let kept = self.of(issuer).ok_or(BadProvider::Unknown)?;
        let realm = kept.provider.naming.realm.as_ref();
        realm
            .map(|realm| realm.name.as_str())
            .ok_or(BadProvider::NoRealm)
    }

    /// Whether `who` is an identity of a provider here that never names anybody so
    /// ([`Naming::takes`](super::kerberos::Naming::takes)). An entry with it would say
    /// nothing of the person that its author meant.
    #[must_use]
    pub fn names_nobody(&self, who: &Who) -> bool {
        let Who::Identity { issuer, subject } = who else {
            return false;
        };
        let of = self.of(issuer);
        of.is_some_and(|kept| !kept.provider.naming.takes(subject))
    }

    /// The provider that has the Kerberos realm `name`.
    #[must_use]
    pub fn of_realm(&self, name: &str) -> Option<&Kept> {
        let has = |kept: &&Kept| {
            let realm = kept.provider.naming.realm.as_ref();
            realm.is_some_and(|realm| realm.name == name)
        };
        self.kept.iter().find(has)
    }

    /// Takes away one key, for good: what it vouched for ends, and fetching does not
    /// bring it back, under whichever id. It may be one that is not here, if the provider
    /// publishes it, or the last one: then the provider vouches for nobody.
    ///
    /// # Errors
    /// `Unknown`; `Claims` if it is no id.
    pub fn take_away(&mut self, issuer: &str, key: &str) -> Result<(), BadProvider> {
        let at = self.position(issuer).ok_or(BadProvider::Unknown)?;
        if !is_name(key) {
            return Err(BadProvider::Claims);
        }
        let kept = &mut self.kept[at];
        let here = kept.provider.keys.iter().find(|k| k.id == key);
        let gone = Removed {
            issuer: issuer.to_owned(),
            id: key.to_owned(),
            fingerprint: here.map(|key| key.public.fingerprint()),
        };
        let stays = |key: &SigningKey| !gone.is(issuer, key);
        let keys = kept.provider.keys.iter().filter(|key| stays(key));
        let keys = keys.cloned().collect();
        kept.put_keys(keys, &mut self.counter);
        // Once there is no room to remember one, nothing is fetched any more.
        let known = |known: &Removed| {
            let same = known.issuer == gone.issuer && known.id == gone.id;
            same && (gone.fingerprint.is_none() || gone.fingerprint == known.fingerprint)
        };
        if !self.is_full() && !self.removed.iter().any(known) {
            self.removed.push(gone);
        }
        Ok(())
    }

    /// The ids of the keys of `issuer` that were taken away.
    pub fn taken_away<'a>(&'a self, issuer: &'a str) -> impl Iterator<Item = &'a str> {
        let of = self
            .removed
            .iter()
            .filter(move |gone| gone.issuer == issuer);
        of.map(|gone| gone.id.as_str())
    }

    fn is_gone(&self, issuer: &str, key: &SigningKey) -> bool {
        self.removed.iter().any(|gone| gone.is(issuer, key))
    }

    /// Whether a key may have been taken away without a trace. Nothing is fetched then.
    #[must_use]
    pub fn is_full(&self) -> bool {
        let bytes = |gone: &Removed| gone.issuer.len() + gone.id.len() + 40;
        self.removed.len() >= MAX_REMOVED
            || self.removed.iter().map(bytes).sum::<usize>() >= MAX_REMOVED_BYTES
    }

    /// All of them.
    #[must_use]
    pub fn all(&self) -> &[Kept] {
        &self.kept
    }

    /// Whether the tenant has none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.kept.is_empty()
    }

    /// Enters `provider`, or puts it in the place of the one with the same issuer, whose
    /// keys it keeps if it comes without. A key that was taken away comes back only if
    /// `bring_back` says so, and what it vouched for before stays ended. One that is or was
    /// there gets another [`Naming`](kerberos::Naming) only if `means_others` says so.
    ///
    /// # Errors
    /// See [`BadProvider`]. Nothing is changed then.
    pub fn enter(
        &mut self,
        mut provider: Provider,
        bring_back: bool,
        means_others: bool,
    ) -> Result<(), BadProvider> {
        provider.check()?;
        let at = self.position(&provider.issuer);
        let realm = provider.naming.realm.as_ref();
        let has_it = realm.and_then(|realm| self.of_realm(&realm.name));
        if has_it.is_some_and(|kept| kept.provider.issuer != provider.issuer) {
            return Err(BadProvider::RealmTaken);
        }
        if !means_others && self.named_otherwise(at, &provider) {
            return Err(BadProvider::MeansOthers);
        }
        let here = at.map_or(&[][..], |at| &self.kept[at].provider.keys);
        if provider.keys.is_empty() && at.is_some() {
            provider.keys = here.to_vec();
        } else {
            check_keys(&provider.keys)?;
        }
        if provider.bytes() > MAX_PROVIDER_BYTES {
            return Err(BadProvider::TooLarge);
        }
        let gone = |key: &SigningKey| {
            self.is_gone(&provider.issuer, key) || (self.is_full() && !here.contains(key))
        };
        if !bring_back && provider.keys.iter().any(gone) {
            return Err(BadProvider::TakenAway);
        }
        if at.is_none() && self.kept.len() == MAX_PROVIDERS {
            return Err(BadProvider::TooMany);
        }
        let back = |gone: &Removed| {
            let mut keys = provider.keys.iter();
            keys.any(|key| gone.is(&provider.issuer, key))
        };
        self.removed.retain(|gone| !back(gone));
        let keys = std::mem::take(&mut provider.keys);
        let at = if let Some(at) = at {
            let before = &self.kept[at].provider;
            if asks_otherwise(before, &provider) {
                self.kept[at].epoch = next(&mut self.counter);
            }
            let keys = std::mem::take(&mut self.kept[at].provider.keys);
            self.kept[at].provider = Provider { keys, ..provider };
            at
        } else {
            let left = Left::of(&provider);
            self.left.retain(|other| other.issuer != left.issuer);
            self.kept.push(Kept {
                provider,
                since: Vec::new(),
                epoch: next(&mut self.counter),
                ended: self.ended,
            });
            self.kept.len() - 1
        };
        self.kept[at].put_keys(keys, &mut self.counter);
        Ok(())
    }

    /// Whether the provider, which is at `at` or not here, named people otherwise than
    /// `provider` does. Once there is no room to remember it, it may have.
    fn named_otherwise(&self, at: Option<usize>, provider: &Provider) -> bool {
        if let Some(at) = at {
            return self.kept[at].provider.naming != provider.naming;
        }
        let now = Left::of(provider);
        let before = self.left.iter().find(|left| left.issuer == now.issuer);
        before.map_or(self.left.len() >= MAX_LEFT, |before| *before != now)
    }

    /// Takes what the provider publishes now for its keys, except those that the admin
    /// took away. Answers whether that changed anything.
    ///
    /// # Errors
    /// The last good set stays then (`F-Acc1`): `Unknown`; `NoKey`, `Keys`; `TooLarge`;
    /// `TooManyRemoved`.
    pub fn fetched(
        &mut self,
        issuer: &str,
        mut keys: Vec<SigningKey>,
    ) -> Result<bool, BadProvider> {
        let at = self.position(issuer).ok_or(BadProvider::Unknown)?;
        check_keys(&keys)?;
        if self.is_full() {
            return Err(BadProvider::TooManyRemoved);
        }
        // It may be that none is left. What the provider no longer publishes still ends.
        keys.retain(|key| !self.is_gone(issuer, key));
        let kept = &mut self.kept[at];
        if keys == kept.provider.keys {
            return Ok(false);
        }
        let others = kept.provider.bytes() - bytes_of(&kept.provider.keys);
        if others + bytes_of(&keys) > MAX_PROVIDER_BYTES {
            return Err(BadProvider::TooLarge);
        }
        kept.put_keys(keys, &mut self.counter);
        Ok(true)
    }

    /// Takes a provider out, and with it all that it vouched for.
    ///
    /// # Errors
    /// `Unknown`.
    pub fn remove(&mut self, issuer: &str) -> Result<(), BadProvider> {
        let at = self.position(issuer).ok_or(BadProvider::Unknown)?;
        let gone = self.kept.remove(at);
        if self.left.len() < MAX_LEFT {
            self.left.push(Left::of(&gone.provider));
        }
        self.ended = self.ended.max(gone.ended);
        Ok(())
    }

    /// Nothing that was issued before `now` counts, for one provider or for all, also for
    /// those that are not here now and are entered later. It takes the 5 s more by which
    /// the provider's clock may be ahead.
    ///
    /// # Errors
    /// `Unknown`, also if there never was one: the tenant must not become one that had.
    pub fn end_sessions(&mut self, issuer: Option<&str>, now: u64) -> Result<(), BadProvider> {
        if issuer.map_or(self.counter == 0, |issuer| self.position(issuer).is_none()) {
            return Err(BadProvider::Unknown);
        }
        let ended = Some(now.saturating_add(CLOCKS_DIFFER_S));
        let epoch = next(&mut self.counter);
        if issuer.is_none() {
            self.ended = self.ended.max(ended);
        }
        for kept in &mut self.kept {
            if issuer.is_none_or(|issuer| issuer == kept.provider.issuer) {
                kept.epoch = epoch;
                kept.ended = kept.ended.max(ended);
            }
        }
        Ok(())
    }

    /// Who shows `token`, and under what that holds. `now` is Unix time in seconds.
    ///
    /// # Errors
    /// See [`Refused`].
    pub fn vouched(&self, token: &str, now: u64) -> Result<(Vouched, Under), Refused> {
        let who = vouched(token, self.kept.iter().map(|kept| &kept.provider), now)?;
        let kept = self
            .of(&who.identity.issuer)
            .ok_or(Refused::UnknownIssuer)?;
        if kept
            .ended
            .is_some_and(|ended| who.issued.is_none_or(|at| at < ended))
        {
            return Err(Refused::Ended);
        }
        let under = Under {
            issuer: who.identity.issuer.clone(),
            key: kept.number_of(&who.key).ok_or(Refused::UnknownKey)?,
            epoch: kept.epoch,
        };
        Ok((who, under))
    }

    /// Whether what was vouched for under `under` still counts. It says nothing of when
    /// it expires.
    #[must_use]
    pub fn still_counts(&self, under: &Under) -> bool {
        let of = self.of(&under.issuer);
        self.is_still_of(&under.issuer, under.epoch)
            && of.is_some_and(|kept| kept.since.contains(&under.key))
    }

    /// Whether nothing ended what was vouched for by `issuer` in `epoch`, whatever key it was
    /// under.
    #[must_use]
    pub fn is_still_of(&self, issuer: &str, epoch: u64) -> bool {
        self.of(issuer).is_some_and(|kept| epoch >= kept.epoch)
    }

    /// Whom a ticket names that the KDC of `realm` gave to `name`, a principal without its realm,
    /// who logged in at `at`, in seconds of Unix time; and the epoch in which that holds. A ticket
    /// does not say their groups.
    ///
    /// # Errors
    /// See [`Refused`].
    pub fn vouched_by_ticket(
        &self,
        realm: &str,
        name: &str,
        at: u64,
    ) -> Result<(Identity, u64), Refused> {
        let kept = self.of_realm(realm).ok_or(Refused::UnknownIssuer)?;
        let subject = kept.provider.naming.of_ticket(name);
        let subject = subject.ok_or(Refused::Claim)?;
        if kept.ended.is_some_and(|ended| at < ended) {
            return Err(Refused::Ended);
        }
        let who = Identity {
            issuer: kept.provider.issuer.clone(),
            subject,
            groups: Groups::Unknown,
        };
        Ok((who, kept.epoch))
    }

    /// Whether `under` is of a later change than any that is in here, so that these are
    /// not the providers of now.
    #[must_use]
    pub fn are_older_than(&self, under: &Under) -> bool {
        under.key.max(under.epoch) > self.counter
    }

    pub(super) fn of(&self, issuer: &str) -> Option<&Kept> {
        self.kept.iter().find(|kept| kept.provider.issuer == issuer)
    }

    fn position(&self, issuer: &str) -> Option<usize> {
        self.kept
            .iter()
            .position(|kept| kept.provider.issuer == issuer)
    }
}

impl Kept {
    /// Puts `keys` in the place of those that are here. One that is here already keeps
    /// its number; any other gets a new one.
    fn put_keys(&mut self, keys: Vec<SigningKey>, counter: &mut u64) {
        let before = self.provider.keys.iter().zip(&self.since);
        let number = |key: &SigningKey| {
            let mut before = before.clone();
            let same = before.find(|(old, _)| *old == key);
            same.map_or_else(|| next(counter), |(_, number)| *number)
        };
        self.since = keys.iter().map(number).collect();
        self.provider.keys = keys;
    }

    fn number_of(&self, id: &str) -> Option<u64> {
        let at = self.provider.keys.iter().position(|key| key.id == id)?;
        self.since.get(at).copied()
    }
}

impl Removed {
    fn is(&self, issuer: &str, key: &SigningKey) -> bool {
        self.issuer == issuer
            && (self.id == key.id || self.fingerprint == Some(key.public.fingerprint()))
    }
}

impl Provider {
    fn bytes(&self) -> usize {
        let texts = [
            &self.issuer,
            &self.audience,
            &self.groups_claim,
            &self.group_prefix,
        ];
        let conditions = self.conditions.iter().map(|(c, v)| c.len() + v.len());
        let texts = texts.iter().map(|text| text.len());
        texts.chain(conditions).sum::<usize>() + self.naming.len() + bytes_of(&self.keys)
    }
}

fn bytes_of(keys: &[SigningKey]) -> usize {
    keys.iter().map(|key| key.id.len() + key.public.len()).sum()
}

fn next(counter: &mut u64) -> u64 {
    *counter += 1;
    *counter
}

/// Whether `after` lets in other tokens than `before` did, or reads other names or groups in
/// them.
fn asks_otherwise(before: &Provider, after: &Provider) -> bool {
    before.audience != after.audience
        || before.conditions != after.conditions
        || before.groups_claim != after.groups_claim
        || before.group_prefix != after.group_prefix
        || before.naming != after.naming
}

#[cfg(test)]
mod tests;
