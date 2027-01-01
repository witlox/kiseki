//! `kiseki-admin own-key`: a tenant keeps a key of its own in a Vault, without which nobody reads
//! its data (ADR-028, "As built"). For the tenant's admin; a cluster admin may only mark a tenant.

use kiseki_crypto::{chunk_id::digest_of, object_key::ObjectSecret};
use kiseki_keymanager::own_key::Config;
use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Node;
use pb::tenant_key_store_service_client::TenantKeyStoreServiceClient as Keyserver;
use uuid::Uuid;

use super::{
    flag_value, on_control_leader, on_key_leader, on_leader, on_named_leader, Asked, ServerFlags,
    ServerTarget,
};

/// What to do.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// The tenant takes a key of its own, or does not after all.
    Mark { tenant: String, own: bool },
    /// Ask, have two nodes try it, and put it into force.
    Use {
        config: Box<Config>,
        is_one_node: bool,
    },
    /// What is in force, and how each node fares with it.
    Show,
    /// One that was in force is not needed any more.
    Drop(Uuid),
}

/// Whom to ask. `None` where the step needs none.
pub struct Servers {
    keyservers: Option<ServerTarget>,
    nodes: Option<ServerTarget>,
}

const TAKES: &str = "own-key takes `mark <tenant-id>`, `unmark <tenant-id>`, `use --address URL \
                     --vault-key NAME [--role NAME] [--mount PATH] [--login PATH] [--namespace NAME] \
                     [--authority PEM-FILE] [--one-node]`, `show` or `drop <id>`";

/// Nodes that are there, whichever of them leads.
const A_NODE: Asked = Asked {
    what: "storage node",
    role: kiseki_transport::roles::ROLE_FABRIC,
    not_leader: "",
    limit: std::time::Duration::from_secs(90),
};

/// The words after `own-key`.
pub fn parse(rest: &[String]) -> Result<(Step, Servers), String> {
    let mut keyservers = ServerFlags::keyservers();
    let mut nodes = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut config = Config {
        login: "cert".into(),
        role: "kiseki".into(),
        mount: "transit".into(),
        ..Config::default()
    };
    let (mut words, mut is_one_node, mut of_use) = (Vec::new(), false, false);
    let mut i = 0;
    while i < rest.len() {
        // The certificate is for both.
        let (before, mut same) = (i, i);
        let is_a_server = keyservers.take(rest, &mut i)? | nodes.take(rest, &mut same)?;
        i = i.max(same);
        if !is_a_server {
            let to = match rest[before].as_str() {
                "--address" => Some(&mut config.address),
                "--vault-key" => Some(&mut config.key),
                "--role" => Some(&mut config.role),
                "--mount" => Some(&mut config.mount),
                "--login" => Some(&mut config.login),
                "--namespace" => Some(&mut config.namespace),
                "--authority" => Some(&mut config.authority),
                _ => None,
            };
            match (to, rest[before].as_str()) {
                (Some(to), _) => {
                    *to = flag_value(rest, &mut i)?;
                    of_use = true;
                }
                (None, "--one-node") => (is_one_node, of_use) = (true, true),
                (None, other) if other.starts_with("--") => {
                    return Err(format!("unknown own-key option: {other}"));
                }
                (None, word) => words.push(word),
            }
        }
        i += 1;
    }
    let step = match words[..] {
        ["mark", tenant] => Step::Mark {
            tenant: tenant.into(),
            own: true,
        },
        ["unmark", tenant] => Step::Mark {
            tenant: tenant.into(),
            own: false,
        },
        ["use"] => {
            if !config.authority.is_empty() {
                let read = std::fs::read_to_string(&config.authority);
                config.authority = read.map_err(|e| format!("{}: {e}", config.authority))?;
            }
            config.check()?;
            Step::Use {
                config: Box::new(config),
                is_one_node,
            }
        }
        ["show"] => Step::Show,
        ["drop", id] => Step::Drop(id.parse().map_err(|_| format!("`{id}` is no id"))?),
        _ => return Err(TAKES.into()),
    };
    if of_use && !matches!(step, Step::Use { .. }) {
        return Err(TAKES.into());
    }
    let to_keyservers = !matches!(step, Step::Show);
    let to_nodes = matches!(step, Step::Show | Step::Use { .. });
    let servers = Servers {
        keyservers: to_keyservers
            .then(|| keyservers.target("own-key"))
            .transpose()?,
        nodes: to_nodes.then(|| nodes.target("own-key")).transpose()?,
    };
    if let (Step::Use { is_one_node, .. }, Some(nodes)) = (&step, &servers.nodes) {
        if nodes.addrs.len() < 2 && !is_one_node {
            return Err(
                "own-key use requires two storage nodes after --control: one has the key tried \
                 and the other checks it. For a cluster of one node, say --one-node"
                    .into(),
            );
        }
    }
    Ok((step, servers))
}

/// Each address by itself.
fn each(nodes: &ServerTarget) -> impl Iterator<Item = ServerTarget> + '_ {
    nodes.addrs.iter().map(|addr| ServerTarget {
        addrs: vec![addr.clone()],
        ca: nodes.ca.clone(),
        cert: nodes.cert.clone(),
        key: nodes.key.clone(),
    })
}

/// A node, by the name in its certificate, and what it says tells the share.
struct Opened {
    node: String,
    check: Vec<u8>,
}

impl Opened {
    fn by(node: String, answer: pb::ProposedKeyResponse) -> Result<Self, tonic::Status> {
        // The cluster gives each node a name of its own.
        if node.is_empty() {
            return Err(tonic::Status::internal("its certificate names no node"));
        }
        let check = answer.check;
        Ok(Self { node, check })
    }
}

/// Have another node than the one that `filled` it open the share. Its name.
fn checked(
    nodes: &ServerTarget,
    filled: &Opened,
    id: Uuid,
    digest: [u8; 32],
) -> Result<String, String> {
    let mut passed = Vec::new();
    for node in each(nodes) {
        let answer = on_named_leader(&node, &A_NODE, |channel, name| async move {
            let ask = pb::CheckProposedKeyRequest {
                id: id.as_bytes().to_vec(),
                digest: digest.to_vec(),
            };
            let answer = Node::new(channel).check_proposed_key(ask).await?;
            Opened::by(name, answer.into_inner())
        });
        match answer {
            // Two addresses of one node.
            Ok(opened) if opened.node == filled.node => {}
            Ok(opened) if opened.check == filled.check => return Ok(opened.node),
            Ok(opened) => {
                return Err(format!(
                    "{} opened another share than {} has wrapped",
                    opened.node, filled.node
                ))
            }
            Err(why) => passed.push(why),
        }
    }
    passed.push("no other node than the first has opened the share".into());
    Err(passed.join("; "))
}

fn use_it(
    config: &Config,
    is_one_node: bool,
    keyservers: &ServerTarget,
    nodes: &ServerTarget,
) -> Result<(Uuid, String), String> {
    let digest = config.digest();
    let secret = ObjectSecret::random().map_err(|e| e.to_string())?;
    let hash = digest_of(secret.as_bytes());
    let id = on_key_leader(keyservers, |channel| async move {
        let ask = pb::ProposeOwnKeyRequest {
            config: Some(config.into()),
            secret_hash: hash.to_vec(),
        };
        let answer = Keyserver::new(channel).propose_own_key(ask).await?;
        let id = Uuid::from_slice(&answer.into_inner().id);
        id.map_err(|_| tonic::Status::internal("the keyserver named no id"))
    })?;
    let nothing = |why: String| format!("{why}\nNo other key is in force than before.");
    let secret = &secret;
    let filled = on_named_leader(nodes, &A_NODE, |channel, name| async move {
        let ask = pb::FillProposedKeyRequest {
            id: id.as_bytes().to_vec(),
            digest: digest.to_vec(),
            secret: secret.as_bytes().to_vec(),
        };
        let answer = Node::new(channel).fill_proposed_key(ask).await?;
        Opened::by(name, answer.into_inner())
    });
    let filled = filled.map_err(nothing)?;
    let other = if is_one_node {
        None
    } else {
        Some(checked(nodes, &filled, id, digest).map_err(nothing)?)
    };
    let check = &filled.check;
    let recorded = on_control_leader(nodes, |channel| async move {
        let ask = pb::RecordKeyShareRequest {
            id: id.as_bytes().to_vec(),
            digest: digest.to_vec(),
            check: check.clone(),
        };
        Node::new(channel).record_key_share(ask).await
    })
    .map_err(|why| {
        nothing(format!(
            "{why}\nThe node that leads the control plane has to be asked: name all storage nodes \
             after --control."
        ))
    })?;
    let settles = std::time::Duration::from_millis(recorded.into_inner().settles_in_ms);
    if !settles.is_zero() {
        eprintln!(
            "Waiting {} s, until no node works with keys that it got before. If you stop this, \
             begin again.",
            settles.as_secs() + 1
        );
        std::thread::sleep(settles);
    }
    on_key_leader(keyservers, |channel| async move {
        let ask = pb::AdoptOwnKeyRequest {
            id: id.as_bytes().to_vec(),
            digest: digest.to_vec(),
        };
        Keyserver::new(channel).adopt_own_key(ask).await.map(drop)
    })
    .map_err(|why| format!("{why}\n`own-key show` says what is in force now."))?;
    let by = match other {
        Some(other) => format!("{} and {other}", filled.node),
        None => filled.node,
    };
    Ok((id, by))
}

fn id_text(id: &[u8]) -> String {
    Uuid::from_slice(id).map_or_else(|_| "?".into(), |id| id.to_string())
}

/// What one node sees, for people.
fn shown(addr: &str, seen: &pb::GetOwnKeyAtNodeResponse) -> String {
    let mut text = format!("{} ({addr})\n", seen.node);
    let Some(now) = seen.adopted.last() else {
        text += match (seen.marked, seen.has_keys) {
            (true, _) => "  waits for a key of the tenant's own: nothing can be stored yet\n",
            (false, true) => "  no key of the tenant's own: its keys are the cluster's\n",
            (false, false) => "  no key of the tenant's own, and none of the cluster's yet\n",
        };
        return text;
    };
    let config = |of: &pb::get_own_key_at_node_response::Config| {
        let since = super::records_read::shown(of.since_ms);
        format!(
            "{}  {} {} since {since}\n",
            id_text(&of.id),
            of.address,
            of.key
        )
    };
    text += "  in force  ";
    text += &config(now);
    for of in seen.adopted.iter().rev().skip(1) {
        text += "  before    ";
        text += &config(of);
    }
    let last = match &seen.last {
        None => "  this node has not needed it yet\n".to_owned(),
        Some(last) => {
            let old = if last.id == now.id {
                ""
            } else {
                ", with the one before"
            };
            let at = super::records_read::shown(last.at_ms);
            match last.failure.as_str() {
                "" => format!("  opened at {at}{old}\n"),
                why => format!("  FAILED at {at}{old}: {why}\n"),
            }
        }
    };
    text + &last
}

fn as_json(addr: &str, seen: &pb::GetOwnKeyAtNodeResponse) -> serde_json::Value {
    let adopted = seen.adopted.iter().map(|of| {
        serde_json::json!({
            "id": id_text(&of.id), "since_ms": of.since_ms, "address": of.address, "key": of.key,
        })
    });
    let last = seen.last.as_ref().map(|last| {
        serde_json::json!({
            "id": id_text(&last.id), "at_ms": last.at_ms,
            "failure": (!last.failure.is_empty()).then_some(&last.failure),
        })
    });
    serde_json::json!({
        "address": addr, "node": seen.node, "marked": seen.marked, "has_keys": seen.has_keys,
        "adopted": adopted.collect::<Vec<_>>(), "last": last,
    })
}

fn show(nodes: &ServerTarget, json: bool) -> Result<String, String> {
    let (mut text, mut rows, mut is_any) = (String::new(), Vec::new(), false);
    for node in each(nodes) {
        let addr = &node.addrs[0];
        let seen = on_leader(&node, &A_NODE, |channel| async move {
            let ask = pb::GetOwnKeyAtNodeRequest {};
            let seen = Node::new(channel).get_own_key_at_node(ask).await?;
            Ok(seen.into_inner())
        });
        match seen {
            Ok(seen) => {
                is_any = true;
                text += &shown(addr, &seen);
                rows.push(as_json(addr, &seen));
            }
            Err(why) => {
                text += &[addr, "\n  ", &why, "\n"].concat();
                rows.push(serde_json::json!({ "address": addr, "error": why }));
            }
        }
    }
    if !is_any {
        return Err(text);
    }
    Ok(if json {
        serde_json::Value::from(rows).to_string()
    } else {
        text
    })
}

/// Do it, as the admin whose certificate this is.
pub fn run(step: &Step, servers: &Servers, json: bool) -> Result<String, String> {
    let none = || TAKES.to_owned();
    let (keyservers, nodes) = (servers.keyservers.as_ref(), servers.nodes.as_ref());
    match step {
        Step::Show => show(nodes.ok_or_else(none)?, json),
        Step::Mark { tenant, own } => {
            on_key_leader(keyservers.ok_or_else(none)?, |channel| async move {
                let ask = pb::MarkOwnKeyRequest {
                    tenant_id: Some(pb::OrgId {
                        value: tenant.clone(),
                    }),
                    own: *own,
                };
                Keyserver::new(channel).mark_own_key(ask).await.map(drop)
            })?;
            Ok(if json {
                serde_json::json!({ "tenant_id": tenant, "marked": own }).to_string()
            } else if *own {
                format!(
                    "tenant {tenant} takes a key of its own. Nothing can be stored for it until \
                     its admin has named one with `own-key use`.\n"
                )
            } else {
                format!("tenant {tenant} gets its keys from the cluster, as others do.\n")
            })
        }
        Step::Use {
            config,
            is_one_node,
        } => {
            let (keyservers, nodes) = (keyservers.ok_or_else(none)?, nodes.ok_or_else(none)?);
            let (id, by) = use_it(config, *is_one_node, keyservers, nodes)?;
            Ok(if json {
                serde_json::json!({ "id": id, "in_force": true }).to_string()
            } else {
                format!(
                    "{id} is in force. It was opened by {by}.\n\
                     Without this key nobody can read the tenant's data, and there is no other \
                     copy.\n\
                     If there was another key before, keep it until `own-key show` says that every \
                     node has opened this one. To destroy the old key ends the way back to it; \
                     until then it opens what the keyservers' disks still have of it.\n"
                )
            })
        }
        Step::Drop(id) => {
            on_key_leader(keyservers.ok_or_else(none)?, |channel| async move {
                let ask = pb::DropOwnKeyRequest {
                    id: id.as_bytes().to_vec(),
                };
                Keyserver::new(channel).drop_own_key(ask).await.map(drop)
            })?;
            Ok(if json {
                serde_json::json!({ "dropped": id }).to_string()
            } else {
                format!("{id} is dropped\n")
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KS: [&str; 2] = ["--keyserver", "k:1"];
    const TLS: [&str; 6] = ["--ca", "a", "--cert", "c", "--key", "k"];
    const NODES: [&str; 2] = ["--control", "n:1,n:2"];

    fn asked(words: &[&str], servers: &[&[&str]]) -> Result<(Step, Servers), String> {
        let servers = servers.iter().copied().flatten();
        let all: Vec<_> = words.iter().chain(servers).map(|w| (*w).into()).collect();
        parse(&all)
    }

    #[test]
    fn the_words_say_what_to_do() {
        let (step, servers) = asked(&["mark", "t"], &[&KS, &TLS]).unwrap();
        let mark = |own| Step::Mark {
            tenant: "t".into(),
            own,
        };
        assert_eq!(step, mark(true));
        assert!(servers.nodes.is_none());
        let keyservers = servers.keyservers.unwrap();
        assert_eq!(keyservers.addrs, ["k:1"]);
        assert_eq!([keyservers.ca, keyservers.key], ["a", "k"]);
        let (step, _) = asked(&["unmark", "t"], &[&KS, &TLS]).unwrap();
        assert_eq!(step, mark(false));
        let (step, servers) = asked(&["show"], &[&NODES, &TLS]).unwrap();
        assert_eq!(step, Step::Show);
        assert_eq!(servers.nodes.unwrap().cert, "c");
        let id = "00000000-0000-0000-0000-000000000007";
        let (step, _) = asked(&["drop", id], &[&TLS, &KS]).unwrap();
        assert_eq!(step, Step::Drop(Uuid::from_u128(7)));
        let some = ["use", "--address", "https://v", "--vault-key", "x"];
        for wrong in [
            &["mark"][..],
            &["mark", "t", "u"],
            &["mark", "t", "--role", "r"],
            &["drop", "7"],
            &["use"],
            &["use", "--address", "http://v", "--vault-key", "x"],
            &["use", "--address", "https://v", "--vault-key", "../x"],
            &[&some[..], &["--authority", "no/such/file"]].concat(),
            &[&some[..], &["--token", "x"]].concat(),
            &[],
        ] {
            assert!(asked(wrong, &[&KS, &NODES, &TLS]).is_err(), "{wrong:?}");
        }
    }

    /// Two nodes try a key before it is in force, unless there is only one.
    #[test]
    fn a_key_is_tried_by_two_nodes() {
        let some = ["use", "--address", "https://v:8200", "--vault-key", "x"];
        let (step, _) = asked(&some, &[&KS, &NODES, &TLS]).unwrap();
        let config = Box::new(Config {
            address: "https://v:8200".into(),
            namespace: String::new(),
            login: "cert".into(),
            role: "kiseki".into(),
            mount: "transit".into(),
            key: "x".into(),
            authority: String::new(),
        });
        let wanted = Step::Use {
            config,
            is_one_node: false,
        };
        assert_eq!(step, wanted);
        let one = ["--control", "n:1"];
        let why = asked(&some, &[&KS, &one, &TLS]).err().unwrap();
        assert!(why.contains("two storage nodes"), "{why}");
        let one_node = [&some[..], &["--one-node"]].concat();
        assert!(asked(&one_node, &[&KS, &one, &TLS]).is_ok());
    }

    #[test]
    fn a_node_that_cannot_open_it_says_so() {
        use pb::get_own_key_at_node_response::{Config, Last};
        let config = |id, key: &str| Config {
            id: Uuid::from_u128(id).as_bytes().to_vec(),
            since_ms: 1_000,
            address: "https://v".into(),
            key: key.into(),
        };
        let last = |id, failure: &str| {
            Some(Last {
                id: Uuid::from_u128(id).as_bytes().to_vec(),
                at_ms: 2_000,
                failure: failure.into(),
            })
        };
        let mut seen = pb::GetOwnKeyAtNodeResponse {
            node: "n1".into(),
            marked: true,
            has_keys: true,
            adopted: vec![config(1, "old"), config(2, "new")],
            last: last(2, "the provider refused"),
        };
        let text = shown("n:1", &seen);
        let lines: Vec<_> = text.lines().collect();
        assert!(lines[0].contains("n1"), "{text}");
        assert!(lines[1].starts_with("  in force") && lines[1].contains("new"));
        assert!(lines[2].starts_with("  before") && lines[2].contains("old"));
        assert!(lines[3].contains("FAILED") && lines[3].ends_with("the provider refused"));
        seen.last = last(1, "");
        let text = shown("n:1", &seen);
        assert!(text.contains("opened at") && text.contains("with the one before"));
        seen.last = last(2, "");
        assert!(!shown("n:1", &seen).contains("with the one before"));
        assert_eq!(
            as_json("n:1", &seen)["last"]["failure"],
            serde_json::Value::Null
        );
        seen.adopted.clear();
        assert!(shown("n:1", &seen).contains("waits for a key"));
    }
}
