//! The system master key on a storage node (GH #109).
//!
//! The key comes from the system key manager, `kiseki-keyserver`
//! (ADR-007 amendment 2026-12-16), over mTLS with this node's `fabric`
//! certificate. Decided 2026-12-15/16 (#109 escalation):
//!
//! - **Fail closed.** At boot the node tries for
//!   `KISEKI_MASTER_KEY_BOOT_WAIT_SECS` (default 45 s). If it has no key
//!   by then it still comes up, but not ready: `/health` answers 503,
//!   every read and write refuses with a typed `ServiceUnavailable`, and
//!   a background task keeps trying.
//! - **Memory only.** The key is never written to disk by this module.
//! - **The fixed development key** (`[0x42; 32]`) is used only when
//!   `KISEKI_DEV_INSECURE_MASTER_KEY=1` is set and no keyserver is
//!   configured, and it is logged at error level on every boot.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `KISEKI_KEYSERVER_ADDRS` | `host:port,…` of the keyservers' `KeyManagerService` |
//! | `KISEKI_KEYSERVER_CA_PATH`, `_CERT_PATH`, `_KEY_PATH` | Client certificate for the keyserver (must carry `spiffe://cluster/fabric/<id>`); default: the node's `KISEKI_CA_PATH` / `KISEKI_CERT_PATH` / `KISEKI_KEY_PATH` |
//! | `KISEKI_MASTER_KEY_BOOT_WAIT_SECS` | How long boot waits for the key (default 45) |
//! | `KISEKI_DEV_INSECURE_MASTER_KEY` | `1` = development only: use a fixed, public key |

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_keymanager::keyserver_client::{fetch_current_master_key, KeyserverClientConfig};

use crate::config::TlsFiles;

/// The public development key. Never used unless
/// `KISEKI_DEV_INSECURE_MASTER_KEY=1` and no keyserver is configured.
const DEV_INSECURE_KEY: [u8; 32] = [0x42; 32];

/// Default boot wait for the key.
const DEFAULT_BOOT_WAIT: Duration = Duration::from_secs(45);

/// Where this node's master key comes from.
#[derive(Debug, Clone)]
pub enum MasterKeySource {
    /// The key manager, over mTLS.
    Keyserver(KeyserverClientConfig),
    /// The fixed development key (explicit opt-in only).
    DevInsecure,
    /// Nothing usable configured; the node stays keyless and not ready.
    Unconfigured(String),
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

impl MasterKeySource {
    /// Read the source from the environment, falling back to the node's
    /// own TLS files for the keyserver client certificate.
    #[must_use]
    pub fn from_env(node_tls: Option<&TlsFiles>) -> Self {
        let addrs: Vec<String> = std::env::var("KISEKI_KEYSERVER_ADDRS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_owned)
            .collect();
        let dev = std::env::var("KISEKI_DEV_INSECURE_MASTER_KEY").as_deref() == Ok("1");
        if addrs.is_empty() {
            return if dev {
                Self::DevInsecure
            } else {
                Self::Unconfigured(
                    "KISEKI_KEYSERVER_ADDRS is not set (and KISEKI_DEV_INSECURE_MASTER_KEY is not 1)"
                        .into(),
                )
            };
        }
        if dev {
            tracing::warn!("KISEKI_DEV_INSECURE_MASTER_KEY ignored: a keyserver is configured");
        }
        let explicit = (
            env_path("KISEKI_KEYSERVER_CA_PATH"),
            env_path("KISEKI_KEYSERVER_CERT_PATH"),
            env_path("KISEKI_KEYSERVER_KEY_PATH"),
        );
        let (ca_path, cert_path, key_path) = match (explicit, node_tls) {
            ((Some(ca), Some(cert), Some(key)), _) => (ca, cert, key),
            ((None, None, None), Some(t)) => {
                (t.ca_path.clone(), t.cert_path.clone(), t.key_path.clone())
            }
            ((None, None, None), None) => {
                return Self::Unconfigured(
                    "KISEKI_KEYSERVER_ADDRS is set but this node has no client certificate \
                     (set KISEKI_KEYSERVER_CA_PATH/_CERT_PATH/_KEY_PATH or the node TLS files)"
                        .into(),
                )
            }
            _ => {
                return Self::Unconfigured(
                    "set all of KISEKI_KEYSERVER_CA_PATH, _CERT_PATH and _KEY_PATH, or none".into(),
                )
            }
        };
        Self::Keyserver(KeyserverClientConfig {
            addrs,
            ca_path,
            cert_path,
            key_path,
        })
    }
}

/// `KISEKI_MASTER_KEY_BOOT_WAIT_SECS`, default 45 s.
#[must_use]
pub fn boot_wait_from_env() -> Duration {
    std::env::var("KISEKI_MASTER_KEY_BOOT_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(DEFAULT_BOOT_WAIT, Duration::from_secs)
}

/// One attempt. `Ok(None)` for an unconfigured source.
async fn try_once(source: &MasterKeySource) -> Result<Option<SystemMasterKey>, String> {
    match source {
        MasterKeySource::Keyserver(cfg) => fetch_current_master_key(cfg).await.map(Some),
        MasterKeySource::DevInsecure => {
            Ok(Some(SystemMasterKey::new(DEV_INSECURE_KEY, KeyEpoch(1))))
        }
        MasterKeySource::Unconfigured(_) => Ok(None),
    }
}

/// Boot: try for up to `wait`. `None` means the node comes up keyless.
pub async fn acquire_at_boot(source: &MasterKeySource, wait: Duration) -> Option<SystemMasterKey> {
    match source {
        MasterKeySource::DevInsecure => {
            tracing::error!(
                "KISEKI_DEV_INSECURE_MASTER_KEY=1: sealing data under a FIXED, PUBLIC \
                 development key. Anyone can decrypt it. Never use this outside development (GH #109)."
            );
        }
        MasterKeySource::Unconfigured(why) => {
            tracing::error!(
                reason = %why,
                "no system master key source: this node will refuse all data (GH #109)"
            );
            return None;
        }
        MasterKeySource::Keyserver(cfg) => {
            tracing::info!(keyservers = ?cfg.addrs, "fetching the system master key");
        }
    }
    let deadline = Instant::now() + wait;
    let mut backoff = Duration::from_millis(250);
    loop {
        match try_once(source).await {
            Ok(Some(k)) => {
                tracing::info!(epoch = k.epoch.0, "system master key obtained");
                return Some(k);
            }
            Ok(None) => return None,
            Err(e) if Instant::now() + backoff < deadline => {
                tracing::warn!(error = %e, "system master key not yet available; retrying");
            }
            Err(e) => {
                tracing::error!(
                    error = %e,
                    waited = ?wait,
                    "no system master key at boot: coming up NOT READY and refusing data; \
                     retrying in the background (GH #109)"
                );
                return None;
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

/// After a keyless boot: keep trying, and call `install` once with the
/// key. Does nothing for an unconfigured source.
pub fn spawn_background_acquisition(
    source: MasterKeySource,
    install: Arc<dyn Fn(SystemMasterKey) + Send + Sync>,
) {
    if matches!(source, MasterKeySource::Unconfigured(_)) {
        return;
    }
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            match try_once(&source).await {
                Ok(Some(k)) => {
                    tracing::info!(epoch = k.epoch.0, "system master key obtained; node ready");
                    install(k);
                    return;
                }
                Ok(None) => return,
                Err(e) => {
                    tracing::warn!(error = %e, "system master key still unavailable; retrying");
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(10));
        }
    });
}

/// A random key that stands in, before the real key arrives, only for
/// derivations that must exist at boot (native signing keys, the pNFS
/// layout MAC). It never seals data — the gateway refuses without the
/// real key — and is replaced, not rotated, when the real key arrives,
/// so nothing minted under it outlives that moment.
///
/// # Panics
/// If the system CSPRNG fails.
#[must_use]
pub fn ephemeral_boot_key() -> SystemMasterKey {
    let mut m = [0u8; 32];
    aws_lc_rs::rand::fill(&mut m).expect("CSPRNG");
    SystemMasterKey::new(m, KeyEpoch(0))
}
