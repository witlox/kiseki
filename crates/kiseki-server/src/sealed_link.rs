//! This node's sealed link (ADR-056 L6): its settings, its counters, and its listener.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kiseki_gateway::native::san_interceptor::AuditSink;
use kiseki_gateway::native::sealed_link::limits::Limits;
use kiseki_gateway::native::sealed_link::tickets::LEAST_ROOM;
use kiseki_gateway::native::sealed_link::{Counters, SealedLink};
use prometheus::{Histogram, HistogramOpts, IntCounterVec, IntGauge, Opts, Registry};

const ADDR: &str = "KISEKI_NATIVE_SEALED_ADDR";
const ADVERTISE: &str = "KISEKI_NATIVE_SEALED_ADVERTISE";
const ROOM: &str = "KISEKI_NATIVE_SEALED_ROOM_BYTES";
const DEFAULT_ROOM: u64 = 1 << 30;

/// What is set for it.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Where it listens.
    at: String,
    /// What clients are told.
    address: String,
    room: u64,
    limits: Limits,
}

impl Settings {
    /// From the variables that `get` gives. `None`: this node has no sealed link.
    ///
    /// # Errors
    /// One of them is not what it has to be. A limit that is not understood protects nothing.
    pub fn of(get: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let Some(at) = get(ADDR).filter(|at| !at.is_empty()) else {
            return match get(ADVERTISE).filter(|told| !told.is_empty()) {
                Some(_) => Err(format!("{ADVERTISE} is set, and {ADDR} is not")),
                None => Ok(None),
            };
        };
        let host_and_port = |name: &str, of: &str| {
            let split = of.rsplit_once(':');
            let split = split.filter(|(host, _)| !host.is_empty());
            let port = split.and_then(|(_, port)| port.parse::<u16>().ok());
            port.ok_or_else(|| format!("{name} takes HOST:PORT, and not {of}"))
        };
        let port = host_and_port(ADDR, &at)?;
        let is_nobodys = at
            .parse::<SocketAddr>()
            .is_ok_and(|at| at.ip().is_unspecified());
        let address = match get(ADVERTISE).filter(|told| !told.is_empty()) {
            Some(address) => {
                if host_and_port(ADVERTISE, &address)? == 0 {
                    return Err(format!("{ADVERTISE} needs a port"));
                }
                address
            }
            None if is_nobodys || port == 0 => {
                return Err(format!(
                    "{ADDR} is {at}, which no client can connect to: {ADVERTISE} has to say where \
                     they find it"
                ))
            }
            None => at.clone(),
        };
        let number = |name: &str, default: u64, least: u64| match get(name) {
            None => Ok(default),
            Some(set) => {
                let number = set.parse().ok().filter(|number| *number >= least);
                number
                    .ok_or_else(|| format!("{name} takes a number from {least} on, and not {set}"))
            }
        };
        let limit = |name: &str, default: u32| {
            let set = number(name, default.into(), 1)?;
            u32::try_from(set).map_err(|_| format!("{name} is too much: {set}"))
        };
        let usual = Limits::default();
        let cooldown = u64::try_from(usual.cooldown.as_millis()).unwrap_or(u64::MAX);
        Ok(Some(Self {
            at,
            address,
            room: number(ROOM, DEFAULT_ROOM, LEAST_ROOM)?,
            limits: Limits {
                rate: limit("KISEKI_NATIVE_CXI_ATTEST_RATE_PER_SOURCE", usual.rate)?,
                failures: limit("KISEKI_NATIVE_CXI_ATTEST_FAIL_THRESHOLD", usual.failures)?,
                cooldown: Duration::from_millis(number(
                    "KISEKI_NATIVE_CXI_ATTEST_COOLDOWN_MS",
                    cooldown,
                    1,
                )?),
                workers: limit("KISEKI_NATIVE_CXI_VERIFY_WORKERS", usual.workers)?,
                queue: limit("KISEKI_NATIVE_CXI_VERIFY_QUEUE_DEPTH", usual.queue)?,
                links: limit("KISEKI_NATIVE_SEALED_LINKS_PER_SOURCE", usual.links)?,
            },
        }))
    }

    /// Listens. Who shows a certificate is checked as on this node's TLS listeners, by the CA and
    /// the revocation list in `tls`.
    ///
    /// # Errors
    /// The cluster has no TLS, so nobody could prove anything. Or a file or the address cannot be
    /// used.
    pub async fn open(
        self,
        tls: Option<&crate::config::TlsFiles>,
        audit: Arc<dyn AuditSink>,
        counters: Counters,
    ) -> Result<Arc<SealedLink>, String> {
        let tls = tls.ok_or_else(|| format!("{ADDR} needs a cluster with TLS"))?;
        let read = |path: &std::path::Path| {
            std::fs::read(path).map_err(|e| format!("sealed link: {}: {e}", path.display()))
        };
        let ca = read(&tls.ca_path)?;
        let revoked = tls.crl_path.as_deref().map(read).transpose()?;
        let verifier = kiseki_transport::TlsConfig::client_cert_verifier(&ca, revoked.as_deref());
        let verifier = verifier.map_err(|e| format!("sealed link: {e}"))?;
        let listener = tokio::net::TcpListener::bind(&self.at).await;
        let listener = listener.map_err(|e| format!("sealed link at {}: {e}", self.at))?;
        tracing::info!(at = %self.at, address = %self.address, "sealed link listening (ADR-056)");
        let link = SealedLink::new(self.address, verifier, audit, self.limits, self.room);
        let link = Arc::new(link.counting(counters));
        tokio::spawn(Arc::clone(&link).run(listener));
        Ok(link)
    }
}

/// Its counters, in `registry`. The names are of ADR-042 §2.4.2.1.
///
/// # Panics
/// One is there already.
#[must_use]
pub fn counters(registry: &Registry) -> Counters {
    let by_reason = |name: &str, help: &str| {
        let made = IntCounterVec::new(Opts::new(name, help), &["reason"]).expect("metric");
        registry.register(Box::new(made.clone())).expect("register");
        made
    };
    let waiting = IntGauge::new(
        "kiseki_native_cxi_verify_queue_depth",
        "Checks of who connected to the sealed link that wait for their turn (I-NG26)",
    );
    let waiting = waiting.expect("metric");
    registry
        .register(Box::new(waiting.clone()))
        .expect("register");
    let checked_in = Histogram::with_opts(
        HistogramOpts::new(
            "kiseki_native_cxi_verify_duration_seconds",
            "How long such a check takes",
        )
        .buckets(vec![0.0001, 0.0003, 0.001, 0.003, 0.01, 0.03, 0.1, 1.0]),
    );
    let checked_in = checked_in.expect("metric");
    registry
        .register(Box::new(checked_in.clone()))
        .expect("register");
    Counters {
        throttled: by_reason(
            "kiseki_native_cxi_attestation_throttled_total",
            "Who connected to the sealed link and was not served because of a limit (I-NG26)",
        ),
        refused: by_reason(
            "kiseki_native_sealed_link_refused_total",
            "Who connected to the sealed link and had no good ticket, or did not prove the tenant (I-NG25)",
        ),
        waiting,
        checked_in,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(set: &[(&str, &str)]) -> Result<Option<Settings>, String> {
        Settings::of(|name| {
            let found = set.iter().find(|(is, _)| *is == name);
            found.map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn without_an_address_there_is_none() {
        assert!(of(&[]).unwrap().is_none());
        assert!(of(&[(ADDR, "")]).unwrap().is_none());
        assert!(of(&[(ADDR, ""), (ADVERTISE, "")]).unwrap().is_none());
        assert!(of(&[(ADVERTISE, "h:1")]).is_err());
    }

    #[test]
    fn clients_are_told_an_address_that_they_can_connect_to() {
        let address = |set: &[_]| of(set).map(|set| set.unwrap().address);
        assert_eq!(address(&[(ADDR, "10.0.0.1:9")]).unwrap(), "10.0.0.1:9");
        assert_eq!(address(&[(ADDR, "node-1:9")]).unwrap(), "node-1:9");
        let unset = [(ADDR, "node-1:9"), (ADVERTISE, "")];
        assert_eq!(address(&unset).unwrap(), "node-1:9");
        for nobodys in ["0.0.0.0:9", "[::]:9", "10.0.0.1:0"] {
            let why = address(&[(ADDR, nobodys)]).unwrap_err();
            assert!(why.contains(ADVERTISE), "{why}");
            let told = address(&[(ADDR, nobodys), (ADVERTISE, "fast-1:9")]);
            assert_eq!(told.unwrap(), "fast-1:9");
            assert!(address(&[(ADDR, nobodys), (ADVERTISE, "fast-1:0")]).is_err());
        }
        for wrong in ["9104", ":9", "h", "h:x", "h:70000"] {
            assert!(address(&[(ADDR, wrong)]).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_limit_is_as_it_is_set_or_the_node_does_not_start() {
        let usual = of(&[(ADDR, "h:9")]).unwrap().unwrap();
        assert_eq!(usual.room, 1 << 30);
        assert_eq!(
            format!("{:?}", usual.limits),
            format!("{:?}", Limits::default())
        );
        let names = [
            "KISEKI_NATIVE_CXI_ATTEST_RATE_PER_SOURCE",
            "KISEKI_NATIVE_CXI_ATTEST_FAIL_THRESHOLD",
            "KISEKI_NATIVE_CXI_ATTEST_COOLDOWN_MS",
            "KISEKI_NATIVE_CXI_VERIFY_WORKERS",
            "KISEKI_NATIVE_CXI_VERIFY_QUEUE_DEPTH",
            "KISEKI_NATIVE_SEALED_LINKS_PER_SOURCE",
        ];
        let values = ["1", "2", "3", "4", "5", "6"];
        let mut set: Vec<_> = names.into_iter().zip(values).collect();
        set.extend([(ADDR, "h:9"), (ROOM, "300000000")]);
        let is = of(&set).unwrap().unwrap();
        let Limits {
            rate,
            failures,
            cooldown,
            workers,
            queue,
            links,
        } = is.limits;
        assert_eq!((rate, failures, cooldown.as_millis()), (1, 2, 3));
        assert_eq!((workers, queue, links, is.room), (4, 5, 6, 300_000_000));
        for name in names.into_iter().chain([ROOM]) {
            for wrong in ["0", "-1", "many", ""] {
                let why = of(&[(ADDR, "h:9"), (name, wrong)]).unwrap_err();
                assert!(why.contains(name), "{why}");
            }
        }
        assert!(of(&[(ADDR, "h:9"), (names[0], "4294967296")]).is_err());
        assert!(of(&[(ADDR, "h:9"), (ROOM, "268435455")]).is_err());
    }

    /// Nobody could prove anything there.
    #[tokio::test]
    async fn without_tls_it_is_not_opened() {
        let settings = of(&[(ADDR, "127.0.0.1:0"), (ADVERTISE, "h:9")]);
        let audit = Arc::new(kiseki_gateway::native::san_interceptor::NullAuditSink);
        let counters = counters(&Registry::new());
        let opened = settings.unwrap().unwrap().open(None, audit, counters).await;
        assert!(opened.err().unwrap().contains("TLS"));
    }
}
