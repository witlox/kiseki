//! Per-tenant key cache under the I-K15 crypto-shred TTL (GH #332
//! phase 5a).
//!
//! Holds each tenant's KEK epochs and unwrapped tenant root for at most
//! the TTL, then fetches again. A crypto-shred therefore takes effect on
//! this node within the TTL, and an expired entry never stands in for a
//! failed fetch: past the TTL, no keyserver means no tenant keys (fail
//! closed). Where keys come from is the [`TenantKeyFetcher`]'s business;
//! the server's fetcher asks the keyserver's tenant key group.
//!
//! Also the [`DeltaKeySource`] for the Rev 2 delta codec. The master key
//! comes from the gateway's installed key; only its current epoch is
//! held (master-key rotation after boot is GH #358).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::naming::{NameKey, NameKeySource, NameToken, SealedAttribute, SealedName};
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_crypto::keys::{SystemMasterKey, TenantKek};
use kiseki_crypto::{LockedSecret32, NameKeys};

use crate::delta_codec::DeltaKeySource;

/// I-K15: the crypto-shred cache TTL lies in [5 s, 300 s].
pub const MIN_TTL: Duration = Duration::from_secs(5);
/// I-K15 upper bound.
pub const MAX_TTL: Duration = Duration::from_secs(300);
/// I-K15 default.
pub const DEFAULT_TTL: Duration = Duration::from_secs(60);

/// The least for a tenant with a key of its own (ADR-028 "As built", P8): what opens its keys
/// takes some seconds to answer, and the time counts from the question.
pub const MIN_TTL_OWN_KEY: Duration = Duration::from_secs(15);

/// Clamp `ttl` into I-K15's range.
#[must_use]
pub fn clamp_ttl(ttl: Duration) -> Duration {
    ttl.clamp(MIN_TTL, MAX_TTL)
}

/// The TTL the cache runs with: `ttl` itself when the verified
/// `cache_ttl_valid_secs` admits it (I-K15: 5 s to 300 s, a fraction of a
/// second counting as a whole one), else clamped into range.
#[must_use]
pub fn admitted_ttl(ttl: Duration) -> Duration {
    let secs = ttl.as_secs() + u64::from(ttl.subsec_nanos() > 0);
    if kiseki_control::tenant_policy_kernel::cache_ttl_valid_secs(secs) {
        ttl
    } else {
        clamp_ttl(ttl)
    }
}

/// What a session token has in it, and the secret of its key.
pub type OpenedSession = (zeroize::Zeroizing<Vec<u8>>, zeroize::Zeroizing<String>);

/// A session token as [`TenantKeyMaterial::seal_session`] wrote it, and the tenant that it
/// says it is of.
#[must_use]
pub fn read_session(text: &str) -> Option<(Vec<u8>, OrgId)> {
    use base64::Engine as _;
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text);
    let token = token.ok()?;
    let tenant = kiseki_crypto::s3_session::session_tenant(&token)?;
    Some((token, OrgId(uuid::Uuid::from_bytes(tenant))))
}

/// The same for a pass as [`TenantKeyMaterial::seal_pass`] wrote it.
#[must_use]
pub fn read_pass(text: &str) -> Option<(Vec<u8>, OrgId)> {
    use base64::Engine as _;
    let pass = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text);
    let pass = pass.ok()?;
    let tenant = kiseki_crypto::nfs_pass::pass_tenant(&pass)?;
    Some((pass, OrgId(uuid::Uuid::from_bytes(tenant))))
}

/// One tenant's keys: every KEK epoch and the unwrapped tenant root.
pub struct TenantKeyMaterial {
    /// Never empty.
    /// Each locked in memory and excluded from core dumps (I-O3, D26c).
    keks: BTreeMap<u64, LockedSecret32>,
    root: LockedSecret32,
    /// Derived from `root`, so names expire with it (I-L7, I-K15).
    names: NameKeys,
    /// The tenant has a key of its own: see [`Self::of_own_key`].
    own_key: Option<Duration>,
}

impl std::fmt::Debug for TenantKeyMaterial {
    // I-K8: never print key material.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantKeyMaterial")
            .field("kek_epochs", &self.keks.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl TenantKeyMaterial {
    /// Keys from their parts.
    ///
    /// # Errors
    /// `KeyUnavailable` if `keks` is empty.
    pub fn new(keks: BTreeMap<u64, [u8; 32]>, root: [u8; 32]) -> Result<Self, DeltaCodecError> {
        if keks.is_empty() {
            return Err(DeltaCodecError::KeyUnavailable);
        }
        Ok(Self {
            keks: keks
                .into_iter()
                .map(|(e, k)| (e, LockedSecret32::new(k)))
                .collect(),
            names: name_keys(&root)?,
            own_key: None,
            root: LockedSecret32::new(root),
        })
    }

    /// Keys borrowed from their source, copied straight into locked memory
    /// with no intermediate unlocked collection (review of PR #502).
    ///
    /// # Errors
    /// `KeyUnavailable` if there is no KEK.
    pub fn from_parts<'a>(
        keks: impl IntoIterator<Item = (u64, &'a [u8; 32])>,
        root: &[u8; 32],
    ) -> Result<Self, DeltaCodecError> {
        let keks: BTreeMap<u64, LockedSecret32> = keks
            .into_iter()
            .map(|(e, k)| (e, LockedSecret32::new(*k)))
            .collect();
        if keks.is_empty() {
            return Err(DeltaCodecError::KeyUnavailable);
        }
        Ok(Self {
            keks,
            names: name_keys(root)?,
            own_key: None,
            root: LockedSecret32::new(*root),
        })
    }

    /// The tenant has a key of its own (ADR-028), and its provider was asked for the share in
    /// these `before` they were fetched. They have to be given up as much earlier.
    #[must_use]
    pub fn of_own_key(mut self, before: Duration) -> Self {
        self.own_key = Some(before);
        self
    }

    /// For how long they may be used if that is `ttl` by the configuration.
    fn ttl(&self, ttl: Duration) -> Duration {
        self.own_key.map_or(ttl, |_| ttl.max(MIN_TTL_OWN_KEY))
    }

    /// When the oldest answer that they come from was asked for, if they were fetched at `at`.
    fn asked(&self, at: Instant) -> Instant {
        at.checked_sub(self.own_key.unwrap_or_default())
            .unwrap_or(at)
    }

    /// The newest KEK.
    #[must_use]
    pub fn current_kek(&self) -> TenantKek {
        let (e, k) = self
            .keks
            .last_key_value()
            .expect("TenantKeyMaterial::keks is never empty");
        TenantKek::new(*k.as_bytes(), KeyEpoch(*e))
    }

    /// The KEK at `epoch`, if this tenant has one.
    #[must_use]
    pub fn kek(&self, epoch: KeyEpoch) -> Option<TenantKek> {
        self.keks
            .get(&epoch.0)
            .map(|k| TenantKek::new(*k.as_bytes(), epoch))
    }

    /// The tenant root (ADR-003 Rev 2): the secret behind the tenant's
    /// dedup and chunk-secret scope keys.
    #[must_use]
    pub fn root(&self) -> &[u8; 32] {
        self.root.as_bytes()
    }

    /// The secret of the S3 access key `id` of `tenant`, whose keys these are,
    /// as a client writes it (ADR-058 D1).
    ///
    /// # Errors
    /// `KeyUnavailable` if key derivation failed.
    pub fn access_key_secret(
        &self,
        tenant: OrgId,
        id: &str,
    ) -> Result<zeroize::Zeroizing<String>, DeltaCodecError> {
        use base64::Engine as _;
        let secret =
            kiseki_crypto::access_key::access_key_secret(self.root(), tenant.0.as_bytes(), id)
                .map_err(|_| DeltaCodecError::KeyUnavailable)?;
        let text = base64::engine::general_purpose::STANDARD.encode(&secret[..]);
        Ok(zeroize::Zeroizing::new(text))
    }

    /// A session token of `tenant`, whose keys these are, with `what` in it, as a client
    /// sends it (ADR-059 D4).
    ///
    /// # Errors
    /// `KeyUnavailable` if there are no random bytes.
    pub fn seal_session(&self, tenant: OrgId, what: &[u8]) -> Result<String, DeltaCodecError> {
        use base64::Engine as _;
        let token = kiseki_crypto::s3_session::seal_session(self.root(), tenant.0.as_bytes(), what)
            .map_err(|_| DeltaCodecError::KeyUnavailable)?;
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token))
    }

    /// What is in the session token `token`, if it was made with these keys, and the secret
    /// of the key that goes with it, as a client writes it. `None`: it was not.
    #[must_use]
    pub fn open_session(&self, token: &[u8]) -> Option<OpenedSession> {
        use base64::Engine as _;
        use kiseki_crypto::s3_session::{open_session, session_secret, session_tenant};
        let what = open_session(self.root(), token).ok()?;
        let secret = session_secret(self.root(), &session_tenant(token)?, token).ok()?;
        let text = base64::engine::general_purpose::STANDARD.encode(&secret[..]);
        Some((what, zeroize::Zeroizing::new(text)))
    }

    /// A pass for NFS of `tenant`, whose keys these are, with `what` in it, as a certificate
    /// has it (ADR-059 D3).
    ///
    /// # Errors
    /// `KeyUnavailable` if there are no random bytes.
    pub fn seal_pass(&self, tenant: OrgId, what: &[u8]) -> Result<String, DeltaCodecError> {
        use base64::Engine as _;
        let pass = kiseki_crypto::nfs_pass::seal_pass(self.root(), tenant.0.as_bytes(), what)
            .map_err(|_| DeltaCodecError::KeyUnavailable)?;
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pass))
    }

    /// What is in the pass `pass`, if it was made with these keys.
    #[must_use]
    pub fn open_pass(&self, pass: &[u8]) -> Option<zeroize::Zeroizing<Vec<u8>>> {
        kiseki_crypto::nfs_pass::open_pass(self.root(), pass).ok()
    }

    /// Who asks, as a record of the audit log has it: only these keys, which are `tenant`'s,
    /// open it (`I-Acc8`).
    ///
    /// # Errors
    /// `KeyUnavailable` if there are no random bytes.
    pub fn seal_identity(&self, tenant: OrgId, who: &[u8]) -> Result<String, DeltaCodecError> {
        use base64::Engine as _;
        let seal = kiseki_crypto::audit_identity::seal_identity;
        let sealed = seal(self.root(), tenant.0.as_bytes(), who)
            .map_err(|_| DeltaCodecError::KeyUnavailable)?;
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sealed))
    }

    /// Who is in what [`Self::seal_identity`] gave. `None`: it was not sealed with these keys.
    #[must_use]
    pub fn open_identity(&self, sealed: &str) -> Option<zeroize::Zeroizing<Vec<u8>>> {
        use base64::Engine as _;
        let sealed = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sealed);
        kiseki_crypto::audit_identity::open_identity(self.root(), &sealed.ok()?).ok()
    }

    /// What stands for whoever is `who` of `tenant`, whose keys these are, in a client's cache
    /// (ADR-031 §12 K8). A rotation of the KEK does not change it.
    ///
    /// # Errors
    /// `KeyUnavailable` if key derivation failed.
    pub fn cache_owner(&self, tenant: OrgId, who: &[u8]) -> Result<[u8; 16], DeltaCodecError> {
        kiseki_crypto::cache_owner::cache_owner(self.root(), tenant.0.as_bytes(), who)
            .map_err(|_| DeltaCodecError::KeyUnavailable)
    }

    /// Whether every key here was locked in memory (D26c's condition).
    #[must_use]
    pub fn mlocked(&self) -> bool {
        self.root.mlocked()
            && self.names.mlocked()
            && self.keks.values().all(LockedSecret32::mlocked)
    }
}

fn name_keys(root: &[u8; 32]) -> Result<NameKeys, DeltaCodecError> {
    NameKeys::derive(root).map_err(|_| DeltaCodecError::KeyUnavailable)
}

impl NameKey for TenantKeyMaterial {
    fn token(&self, ns: NamespaceId, name: &str) -> NameToken {
        NameToken(self.names.token(ns.0.as_bytes(), name))
    }

    fn seal(&self, ns: NamespaceId, name: &str) -> Result<SealedName, DeltaCodecError> {
        let token = NameKey::token(self, ns, name);
        let sealed = self
            .names
            .seal_name(&token.0, name)
            .map_err(|_| DeltaCodecError::KeyUnavailable)?;
        Ok(SealedName { token, sealed })
    }

    fn open(&self, sealed: &SealedName) -> Result<String, DeltaCodecError> {
        self.names
            .open_name(&sealed.token.0, &sealed.sealed)
            .map_err(|_| DeltaCodecError::Undecryptable)
    }

    fn seal_attribute(
        &self,
        id: CompositionId,
        value: &str,
    ) -> Result<SealedAttribute, DeltaCodecError> {
        self.names
            .seal_attribute(id.0.as_bytes(), value)
            .map(SealedAttribute)
            .map_err(|_| DeltaCodecError::KeyUnavailable)
    }

    fn open_attribute(
        &self,
        id: CompositionId,
        sealed: &SealedAttribute,
    ) -> Result<String, DeltaCodecError> {
        self.names
            .open_attribute(id.0.as_bytes(), &sealed.0)
            .map_err(|_| DeltaCodecError::Undecryptable)
    }

    fn seal_rights(&self, set_by: uuid::Uuid, list: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        self.names
            .seal_rights(set_by.as_bytes(), list)
            .map_err(|_| DeltaCodecError::KeyUnavailable)
    }

    fn open_rights(&self, set_by: uuid::Uuid, sealed: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        self.names
            .open_rights(set_by.as_bytes(), sealed)
            .map_err(|_| DeltaCodecError::Undecryptable)
    }

    fn check(&self) -> [u8; 32] {
        self.names.check()
    }
}

#[async_trait::async_trait]
impl NameKeySource for TenantKeyCache {
    async fn name_key(&self, tenant: OrgId) -> Result<Arc<dyn NameKey>, DeltaCodecError> {
        Ok(self.tenant(tenant).await?)
    }
}

/// Fetches a tenant's keys, creating them on first use.
#[async_trait::async_trait]
pub trait TenantKeyFetcher: Send + Sync {
    /// `TenantShredded` once crypto-shredded; `KeyUnavailable` when no
    /// key source answers.
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError>;
}

type KekAndRoot = ([u8; 32], [u8; 32]);

/// Tenant keys generated and held in this process: random per tenant,
/// never persisted, never shredded. Lost with the process, so only for
/// an in-memory gateway with no keyserver (tests, embedded use). The
/// server uses its keyserver-backed fetcher.
#[derive(Default)]
pub struct InProcessTenantKeys {
    /// Per tenant: (KEK, root).
    keys: Mutex<HashMap<OrgId, KekAndRoot>>,
}

#[async_trait::async_trait]
impl TenantKeyFetcher for InProcessTenantKeys {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        let (kek, root) = {
            let mut keys = self
                .keys
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(k) = keys.get(&tenant) {
                *k
            } else {
                let random = || {
                    kiseki_crypto::object_key::ObjectSecret::random()
                        .map(|s| *s.as_bytes())
                        .map_err(|_| DeltaCodecError::KeyUnavailable)
                };
                let k = (random()?, random()?);
                keys.insert(tenant, k);
                k
            }
        };
        TenantKeyMaterial::new(BTreeMap::from([(1, kek)]), root)
    }
}

/// Whether key material may be served: always when locking is not
/// required (test and dev profiles warn instead), else only when it is
/// locked in memory. `I-O3` as amended by D26c puts the node gateway in a
/// tenant's trust domain only on that condition, which `I-T3` rests on.
#[must_use]
pub const fn key_material_admitted(locking_required: bool, mlocked: bool) -> bool {
    !locking_required || mlocked
}

pub(crate) type MasterKeyFn =
    Arc<dyn Fn() -> Option<Arc<crate::master_keys::MasterKeyRing>> + Send + Sync>;
type ClockFn = Arc<dyn Fn() -> Instant + Send + Sync>;

/// The cache.
pub struct TenantKeyCache {
    fetcher: Arc<dyn TenantKeyFetcher>,
    master: MasterKeyFn,
    ttl: Duration,
    clock: ClockFn,
    entries: Arc<Mutex<Entries>>,
    /// Refuse key material that is not locked in memory (production).
    locking_required: bool,
    /// The last answer about each tenant's key ([`Self::key_age`]).
    key_states: Mutex<HashMap<OrgId, Arc<tokio::sync::Mutex<Option<KeyStateAnswer>>>>>,
}

#[derive(Clone, Copy)]
struct KeyStateAnswer {
    asked: Instant,
    answered: Instant,
    answer: Result<(), DeltaCodecError>,
}

/// One answer about a tenant's key serves every client that asks within
/// this time, so that a node's mounts cost its keyserver one request a
/// second, not one each. The answer says how old it is.
const KEY_STATE_REUSE: Duration = Duration::from_secs(1);

type Entries = HashMap<OrgId, (Instant, Arc<TenantKeyMaterial>)>;

impl TenantKeyCache {
    /// A cache over `fetcher`, holding entries for `ttl` (clamped to
    /// I-K15's range). `master` returns the gateway's installed master
    /// key, `None` while the node is keyless.
    #[must_use]
    pub fn new(fetcher: Arc<dyn TenantKeyFetcher>, master: MasterKeyFn, ttl: Duration) -> Self {
        Self {
            fetcher,
            master,
            ttl: admitted_ttl(ttl),
            clock: Arc::new(Instant::now),
            entries: Arc::new(Mutex::new(HashMap::new())),
            locking_required: false,
            key_states: Mutex::new(HashMap::new()),
        }
    }

    /// Refuse to serve key material that is not locked in memory. Set under
    /// the production profile (`I-O3`, D26c).
    #[must_use]
    pub fn with_locked_keys_required(mut self, required: bool) -> Self {
        self.locking_required = required;
        self
    }

    /// `Ok` if key material locked as `mlocked` may be used.
    ///
    /// # Errors
    /// `KeyUnavailable` when locking is required and the material is not
    /// locked.
    pub fn admit_locked(&self, mlocked: bool) -> Result<(), DeltaCodecError> {
        if key_material_admitted(self.locking_required, mlocked) {
            Ok(())
        } else {
            tracing::error!(
                "tenant key material could not be locked in memory; refusing to use it \
                 (I-O3, D26c): raise RLIMIT_MEMLOCK or grant CAP_IPC_LOCK"
            );
            Err(DeltaCodecError::KeyUnavailable)
        }
    }

    /// Replace the clock (tests).
    #[must_use]
    pub fn with_clock(mut self, clock: ClockFn) -> Self {
        self.clock = clock;
        self
    }

    /// `tenant`'s keys: cached if fetched within the TTL, else fetched.
    ///
    /// # Errors
    /// The fetcher's verdict when a fetch is needed and fails. A shred
    /// verdict also evicts the entry.
    pub async fn tenant(&self, tenant: OrgId) -> Result<Arc<TenantKeyMaterial>, DeltaCodecError> {
        self.tenant_until(tenant).await.map(|(keys, _)| keys)
    }

    /// [`Self::tenant`], plus the instant the entry expires. Anything
    /// opened with these keys (cached plaintext) must not outlive it: a
    /// crypto-shred then takes effect within the TTL (I-K15, I-CC12).
    ///
    /// # Errors
    /// As [`Self::tenant`].
    pub async fn tenant_until(
        &self,
        tenant: OrgId,
    ) -> Result<(Arc<TenantKeyMaterial>, Instant), DeltaCodecError> {
        let now = (self.clock)();
        if let Some((at, keys)) = self.lock().get(&tenant) {
            let ttl = keys.ttl(self.ttl);
            if now.saturating_duration_since(*at) < ttl {
                return Ok((Arc::clone(keys), *at + ttl));
            }
        }
        self.refetch(tenant).await
    }

    /// The KEK at `epoch` (or the current one) and the instant its entry
    /// expires. An epoch newer than the cached entry refetches once.
    ///
    /// # Errors
    /// The fetcher's verdict; `KeyUnavailable` if the tenant has no such
    /// epoch.
    pub async fn kek_until(
        &self,
        tenant: OrgId,
        epoch: Option<KeyEpoch>,
    ) -> Result<(TenantKek, Instant), DeltaCodecError> {
        let (keys, until) = self.tenant_until(tenant).await?;
        let Some(epoch) = epoch else {
            let kek = keys.current_kek();
            self.admit_locked(kek.mlocked())?;
            return Ok((kek, until));
        };
        if let Some(k) = keys.kek(epoch) {
            self.admit_locked(k.mlocked())?;
            return Ok((k, until));
        }
        // Sealed under a KEK newer than the cached entry: the KEK rotated
        // since this node fetched. One refetch.
        let (keys, until) = self.refetch(tenant).await?;
        let k = keys.kek(epoch).ok_or(DeltaCodecError::KeyUnavailable)?;
        self.admit_locked(k.mlocked())?;
        Ok((k, until))
    }

    async fn refetch(
        &self,
        tenant: OrgId,
    ) -> Result<(Arc<TenantKeyMaterial>, Instant), DeltaCodecError> {
        // The TTL counts from the question: a shred may be committed while
        // the answer is on its way (I-K15).
        let at = (self.clock)();
        match self.fetcher.fetch(tenant).await {
            Ok(keys) => {
                if let Err(e) = self.admit_locked(keys.mlocked()) {
                    self.lock().remove(&tenant);
                    return Err(e);
                }
                let (keys, until) = self.keep(tenant, at, keys);
                // The answer may have taken longer than it is good for.
                if until <= (self.clock)() {
                    self.lock().remove(&tenant);
                    return Err(DeltaCodecError::KeyUnavailable);
                }
                Ok((keys, until))
            }
            Err(e) => {
                // On a shred, or past the TTL, the old entry must not serve again. Before, it
                // may: this was asked for a newer epoch, and no answer says nothing about the
                // keys that are here.
                let now = (self.clock)();
                let mut entries = self.lock();
                let is_over = |(at, keys): &(Instant, Arc<TenantKeyMaterial>)| {
                    now.saturating_duration_since(*at) >= keys.ttl(self.ttl)
                };
                if e == DeltaCodecError::TenantShredded || entries.get(&tenant).is_some_and(is_over)
                {
                    entries.remove(&tenant);
                }
                Err(e)
            }
        }
    }

    /// Hold `keys`, which were asked for at `at`.
    fn keep(
        &self,
        tenant: OrgId,
        at: Instant,
        keys: TenantKeyMaterial,
    ) -> (Arc<TenantKeyMaterial>, Instant) {
        let (at, ttl) = (keys.asked(at), keys.ttl(self.ttl));
        let keys = Arc::new(keys);
        self.lock().insert(tenant, (at, Arc::clone(&keys)));
        self.expire_at_ttl(tenant, at, ttl);
        (keys, at + ttl)
    }

    /// I-CC12: asks the key source whether `tenant` still has its keys, and
    /// returns how long ago it was asked. Never answered from the cached
    /// keys: those may outlive a shred by the TTL.
    ///
    /// # Errors
    /// `TenantShredded` once shredded; `KeyUnavailable` when no key source
    /// answers, which says nothing about the keys.
    pub async fn key_age(&self, tenant: OrgId) -> Result<Duration, DeltaCodecError> {
        let came = (self.clock)();
        let state = Arc::clone(lock_entries(&self.key_states).entry(tenant).or_default());
        // One question per tenant at a time; who waited shares the answer.
        let mut state = state.lock().await;
        let now = (self.clock)();
        if let Some(s) = *state {
            let age = now.saturating_duration_since(s.asked);
            if s.answered >= came || (s.answer.is_ok() && age < KEY_STATE_REUSE) {
                return s.answer.map(|()| age);
            }
        }
        let answer = self.fetcher.fetch(tenant).await;
        let answered = (self.clock)();
        let asked = answer.as_ref().map_or(now, |keys| keys.asked(now));
        *state = Some(KeyStateAnswer {
            asked,
            answered,
            answer: answer.as_ref().map(|_| ()).map_err(|e| *e),
        });
        match answer {
            // What was just answered holds for the keys that are here too, or a tenant whose
            // provider takes long would be asked twice for the same.
            Ok(keys) if keys.mlocked() && self.is_resident(tenant) => {
                self.keep(tenant, now, keys);
            }
            Ok(_) => {}
            Err(e) => {
                if e == DeltaCodecError::TenantShredded {
                    self.lock().remove(&tenant);
                }
                return Err(e);
            }
        }
        Ok(answered.saturating_duration_since(asked))
    }

    /// The tenants whose keys are in memory.
    #[must_use]
    pub fn residents(&self) -> Vec<OrgId> {
        self.lock().keys().copied().collect()
    }

    /// Whether `tenant`'s keys are in memory (tests, I-K15).
    #[must_use]
    pub fn is_resident(&self, tenant: OrgId) -> bool {
        self.lock().contains_key(&tenant)
    }

    /// I-K15: drop the entry fetched at `at` once the TTL has passed,
    /// whether or not the tenant is read again, so a shredded tenant's KEK
    /// does not stay in memory. A newer entry (a refetch) is left alone.
    /// Outside a Tokio runtime the entry expires on its next access only.
    fn expire_at_ttl(&self, tenant: OrgId, at: Instant, ttl: Duration) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let entries = Arc::downgrade(&self.entries);
        // Some of it is over already.
        let left = (at + ttl).saturating_duration_since((self.clock)());
        rt.spawn(async move {
            tokio::time::sleep(left).await;
            if let Some(entries) = entries.upgrade() {
                let mut map = lock_entries(&entries);
                if map.get(&tenant).is_some_and(|(t, _)| *t == at) {
                    map.remove(&tenant);
                }
            }
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        lock_entries(&self.entries)
    }
}

fn lock_entries<T>(entries: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // A poisoned map only ever holds whole entries: keep using it.
    entries
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[async_trait::async_trait]
impl DeltaKeySource for TenantKeyCache {
    async fn master_key(
        &self,
        epoch: Option<KeyEpoch>,
    ) -> Result<SystemMasterKey, DeltaCodecError> {
        // GH #358: any epoch the node holds opens; an epoch it does not
        // hold (not yet fetched, or cut over) is unavailable, not wrong.
        let ring = (self.master)().ok_or(DeltaCodecError::KeyUnavailable)?;
        let m = match epoch {
            Some(e) => ring.get(e).ok_or(DeltaCodecError::KeyUnavailable)?,
            None => ring.current(),
        };
        Ok(SystemMasterKey::new(*m.material(), m.epoch))
    }

    async fn tenant_kek(
        &self,
        tenant: OrgId,
        epoch: Option<KeyEpoch>,
    ) -> Result<TenantKek, DeltaCodecError> {
        self.kek_until(tenant, epoch).await.map(|(k, _)| k)
    }
}
