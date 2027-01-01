//! What the tenant key group keeps of a tenant that takes a key of its own (ADR-028, "As
//! built"), and who may change what of it. The provider is never asked here: the group learns of
//! it only what a storage node says.

use kiseki_crypto::chunk_id::digest_of;
use kiseki_proto::v1 as pb;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A proposal ends after this time.
const PROPOSED_FOR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 86_400_000;
/// So often a tenant may be marked or propose in a day. The log of the group only grows, and every
/// other step needs one of these.
const ASKED_A_DAY: usize = 24;
/// So many configurations are kept.
const KEPT: usize = 8;
/// The longest authority, in bytes, and the longest of each other text.
const LONGEST: (usize, usize) = (64 * 1024, 256);
/// The longest wrapped share. Vault's answer for 32 bytes has about 100.
const LONGEST_SHARE: usize = 4096;

/// Where a tenant's key is: in the Transit engine of a Vault.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// `https://host[:port]`.
    pub address: String,
    /// Vault's namespace. Empty: none.
    pub namespace: String,
    /// Where the `cert` login is mounted.
    pub login: String,
    /// The role to log in with.
    pub role: String,
    /// Where the Transit engine is mounted.
    pub mount: String,
    /// The name of the key.
    pub key: String,
    /// Who signs the provider's certificate, PEM. Empty: a public authority.
    pub authority: String,
}

/// Letters, digits, `_`, `-`, and dots inside.
fn is_name(text: &str) -> bool {
    let of = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
    !text.is_empty() && !text.starts_with('.') && !text.ends_with('.') && text.chars().all(of)
}

/// Names with one `/` between two of them.
fn is_path(text: &str) -> bool {
    text.split('/').all(is_name)
}

fn is_address(text: &str) -> bool {
    let Some(host) = text.strip_prefix("https://") else {
        return false;
    };
    let (host, port) = host.split_once(':').unwrap_or((host, "443"));
    let digits = port.chars().all(|c| c.is_ascii_digit());
    let port = port.parse::<u16>().is_ok_and(|p| p > 0);
    is_name(host) && !host.contains('_') && digits && port
}

impl Config {
    /// Whether it may become a part of addresses and headers.
    ///
    /// # Errors
    /// Which part may not.
    pub fn check(&self) -> Result<(), String> {
        let short = |text: &str| text.len() <= LONGEST.1;
        let names = "letters, digits, '_', '-' and dots inside";
        for (what, good, may) in [
            (
                "address",
                short(&self.address) && is_address(&self.address),
                "https://host or https://host:port",
            ),
            (
                "namespace",
                short(&self.namespace) && (self.namespace.is_empty() || is_path(&self.namespace)),
                "such names with '/' between them",
            ),
            ("login", short(&self.login) && is_name(&self.login), names),
            ("role", short(&self.role) && is_name(&self.role), names),
            ("mount", short(&self.mount) && is_name(&self.mount), names),
            ("key", short(&self.key) && is_name(&self.key), names),
            (
                "authority",
                self.authority.len() <= LONGEST.0,
                "at most 64 KiB",
            ),
        ] {
            if !good {
                return Err(format!("{what} has to be {may}"));
            }
        }
        Ok(())
    }

    /// Stands for all of it. Whoever fills or adopts a proposal says which one they mean by this.
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        let Self {
            address,
            namespace,
            login,
            role,
            mount,
            key,
            authority,
        } = self;
        let mut all = b"kiseki-own-key-config-v1".to_vec();
        for text in [address, namespace, login, role, mount, key, authority] {
            all.extend_from_slice(&(text.len() as u64).to_be_bytes());
            all.extend_from_slice(text.as_bytes());
        }
        digest_of(&all)
    }
}

impl From<&Config> for pb::OwnKeyConfig {
    fn from(of: &Config) -> Self {
        let of = of.clone();
        Self {
            address: of.address,
            namespace: of.namespace,
            login: of.login,
            role: of.role,
            mount: of.mount,
            key: of.key,
            authority: of.authority,
        }
    }
}

impl From<pb::OwnKeyConfig> for Config {
    fn from(of: pb::OwnKeyConfig) -> Self {
        Self {
            address: of.address,
            namespace: of.namespace,
            login: of.login,
            role: of.role,
            mount: of.mount,
            key: of.key,
            authority: of.authority,
        }
    }
}

/// The tenant's share as its provider wrapped it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    /// What the provider gave.
    pub wrapped: Vec<u8>,
    /// [`kiseki_crypto::own_key::check`] of it.
    pub check: [u8; 32],
}

/// A configuration that is in force, or was.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Adopted {
    /// That of its proposal.
    pub id: Uuid,
    /// Where the key is.
    pub config: Config,
    /// The share under that key.
    pub share: Share,
    /// Since when, by the clock of the group's leader then.
    pub since_ms: u64,
}

impl From<&Adopted> for pb::OwnKeyInForce {
    fn from(of: &Adopted) -> Self {
        Self {
            id: of.id.as_bytes().to_vec(),
            config: Some((&of.config).into()),
            wrapped_share: of.share.wrapped.clone(),
            check: of.share.check.to_vec(),
            since_ms: of.since_ms,
        }
    }
}

impl Adopted {
    /// As a keyserver sent it. `None`: it is incomplete, or no configuration at all.
    #[must_use]
    pub fn read(of: pb::OwnKeyInForce) -> Option<Self> {
        let config = Config::from(of.config?);
        config.check().ok()?;
        Some(Self {
            id: Uuid::from_slice(&of.id).ok()?,
            config,
            share: Share {
                check: of.check.try_into().ok()?,
                wrapped: of.wrapped_share,
            },
            since_ms: of.since_ms,
        })
    }
}

/// What the tenant's admin asked for. It is not in force.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    /// Its id.
    pub id: Uuid,
    /// Where the key is.
    pub config: Config,
    /// Only who knows what this is the hash of can fill it.
    pub secret_hash: [u8; 32],
    /// When, by the leader's clock.
    pub at_ms: u64,
    /// What a storage node put in, and which one.
    pub filled: Option<(Share, String)>,
}

/// One step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    /// The tenant takes a key of its own.
    Mark {
        /// Now.
        at_ms: u64,
    },
    /// It does not, after all.
    Unmark,
    /// Its admin asks for a configuration.
    Propose {
        /// A new one.
        id: Uuid,
        /// Where the key is.
        config: Config,
        /// See [`Proposal::secret_hash`].
        secret_hash: [u8; 32],
        /// The leader's clock.
        at_ms: u64,
    },
    /// A storage node has wrapped the share.
    Fill {
        /// Which proposal.
        id: Uuid,
        /// What the admin gave that node.
        secret: [u8; 32],
        /// The share.
        share: Share,
        /// The node, by the name in its certificate.
        by: String,
        /// The leader's clock.
        at_ms: u64,
    },
    /// Its admin puts a proposal into force.
    Adopt {
        /// Which one.
        id: Uuid,
        /// [`Config::digest`] of what it has to be.
        digest: [u8; 32],
        /// The leader's clock.
        at_ms: u64,
    },
    /// Its admin has no use any more for a configuration that was in force.
    Drop {
        /// Which one.
        id: Uuid,
    },
}

impl Step {
    /// Whether it has all that it is about, as one that is not in the log yet must. In the log of
    /// a member that has destroyed the tenant's keys a share is empty.
    #[must_use]
    pub fn is_whole(&self) -> bool {
        !matches!(self, Self::Fill { share, .. } if share.wrapped.is_empty())
    }
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Mark { .. } => write!(f, "mark"),
            Self::Unmark => write!(f, "unmark"),
            Self::Propose { id, .. } => write!(f, "propose {id}"),
            Self::Fill { id, by, .. } => write!(f, "fill {id}, by {by}"),
            Self::Adopt { id, .. } => write!(f, "adopt {id}"),
            Self::Drop { id } => write!(f, "drop {id}"),
        }
    }
}

/// What the group has of a tenant that is marked, or was.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnKey {
    /// It takes a key of its own. If not, it has Internal keys, or none yet.
    pub is_marked: bool,
    /// A node has wrapped a share for it. The storage nodes know that one from then on, and take no
    /// Internal keys for this tenant any more (P3).
    pub has_share: bool,
    /// What is asked for.
    pub proposal: Option<Proposal>,
    /// What was in force, and last what is.
    pub adopted: Vec<Adopted>,
    /// When it was marked or its admin proposed in the last day.
    pub asked_ms: Vec<u64>,
}

fn over(proposal: &Proposal, at_ms: u64) -> bool {
    at_ms.saturating_sub(proposal.at_ms) > PROPOSED_FOR_MS
}

impl OwnKey {
    /// What is in force.
    #[must_use]
    pub fn in_force(&self) -> Option<&Adopted> {
        self.adopted.last()
    }

    /// Whether the tenant may get `share`. Once it has keys they are derived from the share that
    /// is in force, and another one opens nothing.
    fn may_have(&self, share: &Share, has_keys: bool) -> Result<(), String> {
        let differs = |now: &Adopted| now.share.check != share.check;
        if has_keys && self.in_force().is_none_or(differs) {
            return Err("the share is not the one that the tenant's keys come from".into());
        }
        Ok(())
    }

    /// The proposal `id`, if it is there and has not ended.
    fn proposed(&self, id: Uuid, at_ms: u64) -> Result<&Proposal, String> {
        let proposal = self.proposal.as_ref().filter(|p| p.id == id);
        let proposal = proposal.filter(|p| !over(p, at_ms));
        proposal.ok_or_else(|| format!("there is no proposal {id}, or it has ended"))
    }

    fn propose(&mut self, new: Proposal) -> Result<(), String> {
        new.config.check()?;
        let at = new.at_ms;
        self.ask(at)?;
        self.proposal = Some(new);
        Ok(())
    }

    fn ask(&mut self, at_ms: u64) -> Result<(), String> {
        self.asked_ms.retain(|t| at_ms.saturating_sub(*t) < DAY_MS);
        if self.asked_ms.len() >= ASKED_A_DAY {
            return Err(format!(
                "a tenant may be marked or propose {ASKED_A_DAY} times in a day"
            ));
        }
        self.asked_ms.push(at_ms);
        Ok(())
    }

    fn fill(
        &mut self,
        (id, secret): (Uuid, &[u8; 32]),
        (share, by): (&Share, &str),
        at_ms: u64,
        has_keys: bool,
    ) -> Result<(), String> {
        let proposal = self.proposed(id, at_ms)?;
        if digest_of(secret) != proposal.secret_hash {
            return Err("the tenant's admin did not ask this node".into());
        }
        if let Some((has, _)) = &proposal.filled {
            // If it is the same one, the answer was lost.
            let same = has == share;
            return same.then_some(()).ok_or("it is filled already".into());
        }
        // An empty one is of a tenant whose keys are destroyed: [`Step::is_whole`].
        if share.wrapped.len() > LONGEST_SHARE {
            return Err("that is no wrapped share".into());
        }
        self.may_have(share, has_keys)?;
        if let Some(proposal) = &mut self.proposal {
            proposal.filled = Some((share.clone(), by.to_owned()));
        }
        self.has_share = true;
        Ok(())
    }

    fn adopt(
        &mut self,
        id: Uuid,
        digest: &[u8; 32],
        at_ms: u64,
        has_keys: bool,
    ) -> Result<(), String> {
        let is_it = |config: &Config| config.digest() == *digest;
        if self
            .in_force()
            .is_some_and(|now| now.id == id && is_it(&now.config))
        {
            // The answer was lost.
            return Ok(());
        }
        let proposal = self.proposed(id, at_ms)?;
        if !is_it(&proposal.config) {
            return Err("it is not the configuration that the tenant's admin means".into());
        }
        let (share, _) = proposal.filled.as_ref().ok_or("no node has filled it")?;
        // The tenant may have got its keys since.
        self.may_have(share, has_keys)?;
        let new = Adopted {
            id,
            config: proposal.config.clone(),
            share: share.clone(),
            since_ms: at_ms,
        };
        // Without keys nothing was ever stored under another share.
        self.adopted.retain(|a| a.share.check == new.share.check);
        if self.adopted.len() >= KEPT {
            return Err(format!(
                "{KEPT} configurations are kept: drop one that is not needed any more"
            ));
        }
        self.adopted.push(new);
        self.proposal = None;
        Ok(())
    }

    fn drop(&mut self, id: Uuid) -> Result<(), String> {
        if self.in_force().is_some_and(|now| now.id == id) {
            return Err("it is in force".into());
        }
        let before = self.adopted.len();
        self.adopted.retain(|a| a.id != id);
        if self.adopted.len() == before {
            return Err(format!("there is no configuration {id}"));
        }
        Ok(())
    }
}

/// What there is of a tenant after `step`, if `own` is what there is now.
///
/// # Errors
/// Why it is not taken. Then nothing changes.
pub fn after(own: Option<&OwnKey>, step: &Step, has_keys: bool) -> Result<OwnKey, String> {
    let mut now = own.cloned().unwrap_or_default();
    let has = "the tenant has keys already, and what is stored is under them";
    match step {
        Step::Mark { .. } if now.is_marked => {}
        Step::Mark { .. } if has_keys => return Err(has.into()),
        Step::Mark { at_ms } => {
            now.ask(*at_ms)?;
            now.is_marked = true;
        }
        Step::Unmark if !now.is_marked => {}
        Step::Unmark if has_keys => return Err(has.into()),
        Step::Unmark if now.has_share => {
            return Err("a node has wrapped a share for the tenant already".into())
        }
        Step::Unmark => (now.is_marked, now.proposal) = (false, None),
        _ if !now.is_marked => {
            return Err("the tenant is not marked to take a key of its own".into())
        }
        Step::Propose {
            id,
            config,
            secret_hash,
            at_ms,
        } => now.propose(Proposal {
            id: *id,
            config: config.clone(),
            secret_hash: *secret_hash,
            at_ms: *at_ms,
            filled: None,
        })?,
        Step::Fill {
            id,
            secret,
            share,
            by,
            at_ms,
        } => now.fill((*id, secret), (share, by), *at_ms, has_keys)?,
        Step::Adopt { id, digest, at_ms } => now.adopt(*id, digest, *at_ms, has_keys)?,
        Step::Drop { id } => now.drop(*id)?,
    }
    Ok(now)
}

#[cfg(test)]
mod tests;
