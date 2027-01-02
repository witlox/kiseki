//! What a program opens a bucket with.

use std::path::PathBuf;

use kiseki_common::ids::OrgId;

use super::Failure;
use crate::client_cache_kernel::{CACHE_MODE_BYPASS, CACHE_MODE_ORGANIC, CACHE_MODE_PINNED};
use crate::cluster::{connected, tls_and_tenant, WITHOUT_CERTIFICATE};
use crate::disk_cache::CacheOptions;
use crate::native_remote::NativeRemoteGateway;
use crate::token_file::TokenFile;

/// A node lets 32 connections in from one address, and a mount takes 16 of them. Programs run side
/// by side on a compute node, so one of them takes fewer.
const CONNECTIONS: usize = 2;
/// More than these a node does not let in.
const MOST_CONNECTIONS: usize = 32;

/// The options of `kiseki-client mount`, as far as they make sense without a mount. What is `None`
/// is taken from the environment variable that the mount reads, too.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// `host:port` of a storage node (the native protocol, 9103), or several with commas: the first
    /// one that answers is used.
    pub address: String,
    /// The cluster's CA, a PEM file. `KISEKI_CA_PATH`.
    pub ca_file: Option<PathBuf>,
    /// The tenant's certificate. `KISEKI_CERT_PATH`.
    pub cert_file: Option<PathBuf>,
    /// Its key. `KISEKI_KEY_PATH`.
    pub key_file: Option<PathBuf>,
    /// A token that says who in the tenant this is. `KISEKI_TOKEN_FILE`.
    pub token_file: Option<PathBuf>,
    /// The bucket, or `default`.
    pub bucket: Option<String>,
    /// How many connections to the node, or 2.
    pub connections: Option<usize>,
    /// Where to keep what was read (ADR-031 §12), or nowhere. `KISEKI_CACHE_DIR`.
    pub cache_dir: Option<PathBuf>,
    /// `organic`, `pinned` or `bypass`. `KISEKI_CACHE_MODE`.
    pub cache_mode: Option<String>,
    /// At most so much of it. `KISEKI_CACHE_L2_MAX`.
    pub cache_max_bytes: Option<u64>,
    /// The pool that `kiseki-client stage` made for this program. `KISEKI_CACHE_POOL_ID`.
    pub cache_pool_id: Option<String>,
}

fn wrong(why: impl Into<String>) -> Failure {
    Failure::new(libc::EINVAL, why)
}

/// The environment variable `name`, unless the program said something itself.
fn or_variable(given: Option<String>, name: &str) -> Result<Option<String>, Failure> {
    match given.map_or_else(|| std::env::var(name), Ok) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(wrong(format!("{name} is no text"))),
    }
}

/// The number of a mode. A word that is none is an error: a program that asked for `bypass` with a
/// slip of the pen must not have its data on a disk.
fn mode_of(name: &str) -> Result<u8, Failure> {
    match name {
        "organic" => Ok(CACHE_MODE_ORGANIC),
        "pinned" => Ok(CACHE_MODE_PINNED),
        "bypass" => Ok(CACHE_MODE_BYPASS),
        other => Err(wrong(format!(
            "the cache mode {other:?} is unknown: it is organic, pinned or bypass"
        ))),
    }
}

impl Options {
    /// The cache that is asked for, if any.
    pub(super) fn cache(&self) -> Result<Option<CacheOptions>, Failure> {
        let variable = || std::env::var_os("KISEKI_CACHE_DIR").map(PathBuf::from);
        let dir = self.cache_dir.clone().or_else(variable);
        let mode = or_variable(self.cache_mode.clone(), "KISEKI_CACHE_MODE")?;
        let mode = mode.as_deref().map(mode_of).transpose()?;
        let max_bytes = match self.cache_max_bytes {
            Some(bytes) => Some(bytes),
            None => or_variable(None, "KISEKI_CACHE_L2_MAX")?
                .map(|text| {
                    let wrong = || wrong("KISEKI_CACHE_L2_MAX is no number of bytes");
                    text.parse().map_err(|_| wrong())
                })
                .transpose()?,
        };
        let pool = or_variable(self.cache_pool_id.clone(), "KISEKI_CACHE_POOL_ID")?;
        let Some(dir) = dir else {
            let needs_one = self.cache_mode.is_some() && mode != Some(CACHE_MODE_BYPASS);
            if needs_one || self.cache_max_bytes.is_some() || self.cache_pool_id.is_some() {
                return Err(wrong(
                    "a cache needs a directory: set the cache directory, or ask for no cache",
                ));
            }
            return Ok(None);
        };
        let cache = CacheOptions {
            dir,
            mode,
            max_bytes,
            pool,
        };
        Ok(Some(cache))
    }

    pub(super) fn bucket(&self) -> &str {
        self.bucket.as_deref().unwrap_or("default")
    }

    /// The nodes, without the `kiseki://` that a mount has in front of them.
    fn nodes(&self) -> Result<Vec<String>, Failure> {
        let of = |node: &str| {
            let node = node.trim();
            let node = node.strip_prefix("kiseki://").unwrap_or(node);
            let node = node.trim_end_matches('/');
            let has_port = node
                .rsplit_once(':')
                .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
            if node.contains("://") || !has_port {
                return Err(wrong(format!(
                    "the address {node:?} is not HOST:PORT of a storage node, such as \
                     node1.example.org:9103"
                )));
            }
            Ok(node.to_owned())
        };
        self.address.split(',').map(of).collect()
    }

    /// Connects to the first node that takes this program.
    pub(super) async fn connected(&self) -> Result<(NativeRemoteGateway, OrgId), Failure> {
        // What `main` does for a program of ours.
        kiseki_crypto::approved::module(kiseki_transport::config::tls_is_fips()).map_err(wrong)?;
        let nodes = self.nodes()?;
        let pool = self.connections.unwrap_or(CONNECTIONS);
        if !(1..=MOST_CONNECTIONS).contains(&pool) {
            return Err(wrong(format!(
                "{pool} connections: it is from 1 to {MOST_CONNECTIONS}"
            )));
        }
        let file = |given: &Option<PathBuf>, name| {
            let variable = || std::env::var_os(name).map(PathBuf::from);
            given.clone().or_else(variable)
        };
        let (tls, tenant) = tls_and_tenant(
            file(&self.ca_file, "KISEKI_CA_PATH"),
            file(&self.cert_file, "KISEKI_CERT_PATH"),
            file(&self.key_file, "KISEKI_KEY_PATH"),
            WITHOUT_CERTIFICATE,
        )
        .map_err(wrong)?;
        let token = file(&self.token_file, "KISEKI_TOKEN_FILE");
        if token.is_some() && tls.is_none() {
            return Err(wrong(
                "a token needs TLS (CA, certificate and key): whoever sees it can use it",
            ));
        }
        let tokens = match token {
            Some(file) => {
                let opened = TokenFile::open(file).await;
                Some(opened.map_err(|e| Failure::of_io("the token file", &e))?)
            }
            None => None,
        };
        let hint = if tls.is_none() {
            "; no certificate was given, and a cluster with TLS refuses that"
        } else {
            ""
        };
        let mut last = None;
        for node in nodes {
            let server = connected(node.clone(), tls.clone(), tenant, pool, tokens.clone());
            match server.await {
                Ok(server) => return Ok((server, tenant)),
                Err(e) => {
                    let failed = Failure::of_io(&format!("cannot connect to {node}"), &e);
                    last = Some(Failure::new(failed.errno, format!("{}{hint}", failed.why)));
                }
            }
        }
        Err(last.unwrap_or_else(|| wrong("no address was given")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_is_a_host_and_a_port() {
        let nodes = |address: &str| {
            let address = address.to_owned();
            let options = Options {
                address,
                ..Options::default()
            };
            options.nodes()
        };
        let two = nodes("kiseki://node1:9103/, [::1]:9103").unwrap();
        assert_eq!(two, ["node1:9103", "[::1]:9103"]);
        for address in ["", "node1", "node1:", ":9103", "http://node1:9000", "a:1,"] {
            let why = nodes(address).unwrap_err();
            assert_eq!(why.errno, libc::EINVAL, "{address}");
        }
    }

    #[test]
    fn a_cache_mode_that_nobody_knows_is_an_error() {
        let with = |mode: &str, dir: Option<&str>| {
            let options = Options {
                cache_mode: Some(mode.to_owned()),
                cache_dir: dir.map(PathBuf::from),
                ..Options::default()
            };
            options.cache()
        };
        let cache = with("pinned", Some("/c")).unwrap().unwrap();
        assert_eq!(cache.mode, Some(CACHE_MODE_PINNED));
        for mode in ["Bypass", "none", ""] {
            let why = with(mode, Some("/c")).unwrap_err();
            assert!(why.why.contains("unknown"), "{}", why.why);
        }
        assert!(with("bypass", None).unwrap().is_none());
        assert!(with("organic", None).is_err(), "it would keep nothing");
    }

    /// A program of ours does not start then, and a library says it here. Without an address, what
    /// passes the check fails at the next one.
    #[tokio::test]
    async fn a_fips_build_of_a_part_opens_nothing() {
        let is_part = kiseki_crypto::approved::FIPS && !kiseki_transport::config::tls_is_fips();
        let why = Options::default().connected().await.err().unwrap().why;
        assert_eq!(why.contains("its TLS is not"), is_part, "{why}");
    }
}
