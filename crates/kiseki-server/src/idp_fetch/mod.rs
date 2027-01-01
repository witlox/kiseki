//! ADR-059 D2: what an identity provider publishes about its signing keys, for a node
//! of the cluster and for `kiseki-admin`, which inlines this file.

use std::time::Duration;

use kiseki_control::idp::{signing_keys, SigningKey};
use reqwest::{redirect::Policy, Certificate, Client, Url};
use tokio::sync::Semaphore;

/// How much of an answer is read.
const MAX_ANSWER: usize = 64 * 1024;
/// How long one question may take, with its answer.
const TIME: Duration = Duration::from_secs(5);

/// Why there are no keys. It names neither the provider nor an address: what a tenant's
/// providers are is its own affair (`I-Acc8`).
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotFetched {
    /// Not among [`Hosts::These`].
    #[error("the operator of the cluster does not permit the host")]
    NotPermitted,
    /// It is no address that keys can be fetched from.
    #[error("what the provider says about itself is at no usable https address")]
    Address,
    /// No answer, or none over a trusted connection.
    #[error("no answer: {0}")]
    NoAnswer(String),
    /// Another answer than 200. A redirect is one, too.
    #[error("the answer was {0}")]
    Status(u16),
    /// See [`MAX_ANSWER`].
    #[error("the answer is longer than 64 KiB")]
    TooLong,
    /// The description is no JSON, or lacks something.
    #[error("the provider's description of itself cannot be read")]
    Description,
    /// The description is another provider's.
    #[error("the description names another issuer")]
    OtherIssuer,
    /// There is nothing to check a signature with in it.
    #[error("the provider publishes no usable key set: {0}")]
    Keys(String),
}

/// From where keys may be fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hosts {
    /// Wherever the tenant's admin says, on the admin's own machine.
    #[allow(dead_code)] // for `kiseki-admin`, never for a server
    Any,
    /// Names with their ports, as the operator permits them.
    These(Vec<(String, u16)>),
}

impl Hosts {
    /// A list as in `KISEKI_IDP_FETCH_HOSTS`: names separated by commas, each with a
    /// port if that is not 443.
    ///
    /// # Errors
    /// The part that is no name of a host.
    pub fn parse(list: &str) -> Result<Self, String> {
        let mut hosts = Vec::new();
        for part in list.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            // Through the same reading as the addresses that it is compared with.
            let url = Url::parse(&format!("https://{part}/")).map_err(|_| part.to_owned())?;
            let only_host = url.path() == "/" && url.query().is_none() && url.fragment().is_none();
            let nobody = url.username().is_empty() && url.password().is_none();
            match (url.host_str(), url.port_or_known_default()) {
                // Somebody who writes a star expects more than one name.
                (Some(host), Some(port)) if only_host && nobody && !part.contains(['/', '*']) => {
                    hosts.push((host.to_owned(), port));
                }
                _ => return Err(part.to_owned()),
            }
        }
        Ok(Self::These(hosts))
    }

    /// Whether nothing may be fetched.
    #[must_use]
    pub fn is_none(&self) -> bool {
        matches!(self, Self::These(hosts) if hosts.is_empty())
    }

    /// Whether it may be asked.
    #[must_use]
    #[allow(dead_code)] // `kiseki-admin` asks no key provider
    pub fn permits(&self, url: &Url) -> bool {
        self.permit(url).is_ok()
    }

    /// `Ok`: it may be asked. The number is its place in the list, if there is one.
    fn permit(&self, url: &Url) -> Result<Option<usize>, NotFetched> {
        let nobody = url.username().is_empty() && url.password().is_none();
        let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
            return Err(NotFetched::Address);
        };
        if url.scheme() != "https" || !nobody {
            return Err(NotFetched::Address);
        }
        match self {
            Self::Any => Ok(None),
            Self::These(hosts) => {
                let at = hosts.iter().position(|(h, p)| h == host && *p == port);
                at.map(Some).ok_or(NotFetched::NotPermitted)
            }
        }
    }
}

/// How many questions one host of the operator's list has at a time. One that does not
/// answer holds up its own tenants and nobody else's.
const AT_A_HOST: usize = 8;

/// Fetches them.
pub struct Fetcher {
    http: Client,
    hosts: Hosts,
    /// As many as there are hosts in the list.
    places: Vec<Semaphore>,
}

impl Fetcher {
    /// Trusts the public certificate authorities, and those in `more`, a PEM text.
    ///
    /// # Errors
    /// What is wrong with `more`.
    pub fn new(hosts: Hosts, more: Option<&[u8]>) -> Result<Self, String> {
        // Does nothing if the program has chosen already.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut http = Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .timeout(TIME)
            // A connection for each question. A provider may close one that is kept just when
            // the next question is on its way, and the next try is a minute later.
            .pool_max_idle_per_host(0)
            .user_agent("kiseki");
        if let Some(pem) = more {
            let authorities = Certificate::from_pem_bundle(pem).map_err(|e| e.to_string())?;
            if authorities.is_empty() {
                return Err("there is no certificate in it".into());
            }
            for authority in authorities {
                http = http.add_root_certificate(authority);
            }
        }
        let http = http.build().map_err(|e| e.to_string())?;
        let listed = match &hosts {
            Hosts::Any => 0,
            Hosts::These(hosts) => hosts.len(),
        };
        let places = std::iter::repeat_with(|| Semaphore::new(AT_A_HOST));
        let places = places.take(listed).collect();
        Ok(Self {
            http,
            hosts,
            places,
        })
    }

    /// As the operator of a cluster says. `None`: nothing may be fetched.
    ///
    /// # Errors
    /// What is wrong, and with which variable.
    #[allow(dead_code)] // `kiseki-admin` has no such configuration
    pub fn from_config(hosts: &str, ca: Option<&std::path::Path>) -> Result<Option<Self>, String> {
        let hosts = Hosts::parse(hosts)
            .map_err(|part| format!("KISEKI_IDP_FETCH_HOSTS: {part:?} is not host or host:port"))?;
        if hosts.is_none() {
            return Ok(None);
        }
        let wrong = |e: String| format!("KISEKI_IDP_FETCH_CA: {e}");
        let more = ca.map(std::fs::read).transpose();
        let more = more.map_err(|e| wrong(e.to_string()))?;
        Self::new(hosts, more.as_deref()).map(Some).map_err(wrong)
    }

    /// Whether the keys of `issuer` may be fetched, as far as its own address says.
    #[must_use]
    #[allow(dead_code)] // an admin asks for one provider, whatever its host
    pub fn permits(&self, issuer: &str) -> bool {
        Url::parse(issuer).is_ok_and(|url| self.hosts.permit(&url).is_ok())
    }

    /// The key set that `issuer` publishes now (`OpenID` Connect Discovery 1.0, §4), as
    /// it is.
    ///
    /// # Errors
    /// See [`NotFetched`].
    pub async fn key_set(&self, issuer: &str) -> Result<String, NotFetched> {
        let url = Url::parse(issuer).map_err(|_| NotFetched::Address)?;
        if url.query().is_some() || url.fragment().is_some() {
            return Err(NotFetched::Address);
        }
        let base = issuer.strip_suffix('/').unwrap_or(issuer);
        let about = format!("{base}/.well-known/openid-configuration");
        let about = Url::parse(&about).map_err(|_| NotFetched::Address)?;
        let about: serde_json::Value =
            serde_json::from_slice(&self.get(about).await?).map_err(|_| NotFetched::Description)?;
        let text = |name: &str| about.get(name).and_then(serde_json::Value::as_str);
        if text("issuer").ok_or(NotFetched::Description)? != issuer {
            return Err(NotFetched::OtherIssuer);
        }
        let keys = text("jwks_uri").ok_or(NotFetched::Description)?;
        let keys = Url::parse(keys).map_err(|_| NotFetched::Address)?;
        let set = self.get(keys).await?;
        String::from_utf8(set).map_err(|_| NotFetched::Keys("it is no text".into()))
    }

    /// The keys in it.
    ///
    /// # Errors
    /// See [`NotFetched`]. An answer without a usable key is one, and not an empty set.
    #[allow(dead_code)] // `kiseki-admin` sends the set as it is
    pub async fn keys(&self, issuer: &str) -> Result<Vec<SigningKey>, NotFetched> {
        let set = self.key_set(issuer).await?;
        signing_keys(&set).map_err(|e| NotFetched::Keys(e.to_string()))
    }

    async fn get(&self, url: Url) -> Result<Vec<u8>, NotFetched> {
        let at = self.hosts.permit(&url)?;
        let _place = match at.and_then(|at| self.places.get(at)) {
            Some(places) => places.acquire().await.ok(),
            None => None,
        };
        let no_answer = |e: reqwest::Error| {
            let why = if e.is_timeout() {
                "it took too long"
            } else if e.is_connect() {
                "no trusted connection"
            } else {
                "the connection failed"
            };
            NotFetched::NoAnswer(why.into())
        };
        let mut answer = self.http.get(url).send().await.map_err(no_answer)?;
        if answer.status() != reqwest::StatusCode::OK {
            return Err(NotFetched::Status(answer.status().as_u16()));
        }
        let mut body = Vec::new();
        while let Some(part) = answer.chunk().await.map_err(no_answer)? {
            if body.len() + part.len() > MAX_ANSWER {
                return Err(NotFetched::TooLong);
            }
            body.extend_from_slice(&part);
        }
        Ok(body)
    }
}

#[cfg(test)]
pub(crate) mod tests;
