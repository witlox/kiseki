//! ADR-059 D3, point 10: a client of pNFS over TLS checks a data server by its address.
//!
//! Linux reads through the metadata server if the check fails, so nothing says what is wrong
//! but that it is slow. This node says it when it starts.

use kiseki_gateway::pnfs::resolved;
use kiseki_transport::roles::names_address;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::CertificateDer;

/// Why clients cannot read directly from the data server at `at` (`host:port`), whose
/// certificate is the first in `pem`. `None` if they can.
pub(crate) fn fault(pem: &[u8], at: &str) -> Option<String> {
    let Some(address) = resolved(at).map(|to| to.ip()) else {
        return Some(format!("{at} is no address"));
    };
    if address.is_unspecified() {
        return Some(format!(
            "clients are sent to {address}, which is no node's address: set KISEKI_DS_PEERS"
        ));
    }
    let certificate = CertificateDer::from_pem_slice(pem).ok()?;
    let named = names_address(&certificate, address)?;
    (!named).then(|| format!("this node's certificate does not name its address {address}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_node_whose_certificate_lacks_its_address_says_so() {
        let made = rcgen::generate_simple_self_signed(["node-1".into(), "127.0.0.1".into()]);
        let pem = made.unwrap().cert.pem();
        let fault = |at| fault(pem.as_bytes(), at);
        assert_eq!(fault("127.0.0.1:2052"), None);
        let why = fault("127.0.0.2:2052").unwrap();
        assert!(
            why.ends_with("does not name its address 127.0.0.2"),
            "{why}"
        );
        assert!(fault("0.0.0.0:2052").unwrap().contains("no node's address"));
        assert!(fault("nothing").unwrap().contains("is no address"));
    }
}
