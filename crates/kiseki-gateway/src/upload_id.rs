//! The id of an upload in parts, as its client has it (GH #716, ADR-040 §D11). Only the node that
//! began an upload has it, so the id names that node, and every other one asks there.

use kiseki_common::ids::NodeId;

/// The id of what the store of `node` calls `upload`, a UUID.
#[must_use]
pub fn of(upload: &str, node: NodeId) -> String {
    format!("{upload}.{}", node.0)
}

/// What the node calls the upload, and which node has it. `None`: no node gives such an id. One
/// without a node is from before a node was named: whoever gave it has been started again since.
#[must_use]
pub fn read(id: &str) -> Option<(&str, NodeId)> {
    let (upload, node) = id.split_once('.')?;
    let (known, node) = (uuid::Uuid::parse_str(upload).ok()?, node.parse().ok()?);
    // There is one way to write it.
    (of(&known.to_string(), NodeId(node)) == id).then_some((upload, NodeId(node)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const UPLOAD: &str = "0f8b2c1e-3d4a-4b5c-8d6e-7f8091a2b3c4";

    #[test]
    fn an_id_says_which_node_has_the_upload() {
        for node in [0, 3, u64::MAX] {
            let id = of(UPLOAD, NodeId(node));
            assert_eq!(read(&id), Some((UPLOAD, NodeId(node))), "{id}");
            // It stands in a query as it is.
            let plain = |c: char| c.is_ascii_alphanumeric() || "-.".contains(c);
            assert!(id.chars().all(plain), "{id}");
        }
    }

    #[test]
    fn what_no_node_gives_is_no_id() {
        let (upper, simple) = (UPLOAD.to_uppercase(), UPLOAD.replace('-', ""));
        for id in [
            String::new(),
            UPLOAD.to_owned(),
            format!("{UPLOAD}."),
            format!("{UPLOAD}.+3"),
            format!("{UPLOAD}.03"),
            format!("{UPLOAD}.3 "),
            format!("{UPLOAD}.3.3"),
            format!("{UPLOAD}.18446744073709551616"),
            format!("{upper}.3"),
            format!("{simple}.3"),
            format!("{{{UPLOAD}}}.3"),
            ".3".to_owned(),
            "../../etc.3".to_owned(),
        ] {
            assert_eq!(read(&id), None, "{id}");
        }
    }
}
