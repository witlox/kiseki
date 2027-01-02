//! `kiseki-admin pool`: the pools of one node (ADR-024). Each node keeps its own list, and a change
//! at one node is not made at the others, so the node has to be named.

use std::fmt::Write as _;

use kiseki_proto::v1 as pb;
use pb::storage_admin_service_client::StorageAdminServiceClient as Client;
use serde_json::{json, Value};

use super::{format_bytes, on_one_node, quota, said, ServerTarget, BOLD, RESET};

const TAKES: &str = "pool takes `list`, `show <name>`, `status <name>`, \
                     `create <name> --durability replication|erasure_coding|inline …` or \
                     `set-durability <name> --durability …`";

/// How often data is there: for both verbs that say so.
const DURABILITY: [&str; 4] = [
    "--durability",
    "--replication-copies",
    "--ec-data",
    "--ec-parity",
];
/// Only for a new one.
const OF_NEW: [&str; 5] = [
    "--role",
    "--device-class",
    "--initial-capacity",
    "--inline-threshold",
    "--replication-ceiling",
];
/// The word alone: chunks of the pool go into slabs later (ADR-048).
const SLAB_EC: &str = "--slab-ec";

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    List,
    Show(String),
    /// How full it is.
    Status(String),
    Create(pb::CreatePoolRequest),
    /// Of a pool without data.
    SetDurability(pb::SetPoolDurabilityRequest),
}

/// The words after `pool`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let slab = rest.iter().filter(|word| *word == SLAB_EC).count() > 0;
    let rest: Vec<_> = rest.iter().filter(|w| *w != SLAB_EC).cloned().collect();
    let takes: Vec<_> = DURABILITY.into_iter().chain(OF_NEW).collect();
    let (words, options, flags) = said("pool", &rest, &takes)?;
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let text = |name: &str| options.get(name).cloned().unwrap_or_default();
    let number = |name: &str| {
        let number = options.get(name).map_or(Ok(0), |n| n.parse::<u32>());
        number.map_err(|_| format!("{name} takes a number"))
    };
    let size = |name: &str| {
        let size = options.get(name).map_or(Some(0), |size| quota::bytes(size));
        size.ok_or_else(|| format!("{name} takes a size, such as 500GiB"))
    };
    let has = |of: &[&str]| of.iter().any(|name| options.contains_key(name));
    let durability = || {
        let kind = options.get("--durability").cloned();
        kind.ok_or("say --durability replication|erasure_coding|inline")
    };
    let step = match words[..] {
        ["create", name] => Step::Create(pb::CreatePoolRequest {
            pool_name: name.into(),
            device_class: text("--device-class"),
            durability_kind: durability()?,
            replication_copies: number("--replication-copies")?,
            ec_data_shards: number("--ec-data")?,
            ec_parity_shards: number("--ec-parity")?,
            initial_capacity_bytes: size("--initial-capacity")?,
            role: text("--role"),
            inline_threshold_bytes: size("--inline-threshold")?,
            replication_ceiling_bytes: size("--replication-ceiling")?,
            requires_migration: slab,
        }),
        ["set-durability", name] if !slab && !has(&OF_NEW) => {
            Step::SetDurability(pb::SetPoolDurabilityRequest {
                pool_name: name.into(),
                durability_kind: durability()?,
                replication_copies: number("--replication-copies")?,
                ec_data_shards: number("--ec-data")?,
                ec_parity_shards: number("--ec-parity")?,
            })
        }
        _ if slab || !options.is_empty() => return Err(TAKES.into()),
        ["list"] => Step::List,
        ["show", name] => Step::Show(name.into()),
        ["status", name] => Step::Status(name.into()),
        _ => return Err(TAKES.into()),
    };
    Ok((step, flags.one_node("pool")?))
}

fn as_json(p: &pb::PoolInfo) -> Value {
    json!({
        "pool_name": p.pool_name,
        "role": p.role,
        "durability_kind": p.durability_kind,
        "replication_copies": p.replication_copies,
        "ec_data_shards": p.ec_data_shards,
        "ec_parity_shards": p.ec_parity_shards,
        "capacity_bytes": p.capacity_bytes,
        "used_bytes": p.used_bytes,
        "device_count": p.device_count,
        "warning_threshold_pct": p.warning_threshold_pct,
        "critical_threshold_pct": p.critical_threshold_pct,
        "readonly_threshold_pct": p.readonly_threshold_pct,
        "inline_threshold_bytes": p.inline_threshold_bytes,
        "replication_ceiling_bytes": p.replication_ceiling_bytes,
        "requires_migration": p.requires_migration,
    })
}

fn durability(p: &pb::PoolInfo) -> String {
    match p.durability_kind.as_str() {
        "replication" => format!("{} copies", p.replication_copies),
        "erasure_coding" => format!("EC {}+{}", p.ec_data_shards, p.ec_parity_shards),
        other => other.to_owned(),
    }
}

fn table(all: &[pb::PoolInfo]) -> String {
    if all.is_empty() {
        return "the node has no pools\n".into();
    }
    let mut out = format!(
        "{BOLD}{:<24} {:<9} {:<10} {:>10} {:>10}{RESET}\n",
        "POOL", "ROLE", "DURABILITY", "USED", "SIZE"
    );
    for p in all {
        let (used, size) = (format_bytes(p.used_bytes), format_bytes(p.capacity_bytes));
        let _ = writeln!(
            out,
            "{:<24} {:<9} {:<10} {used:>10} {size:>10}",
            p.pool_name,
            p.role,
            durability(p)
        );
    }
    out
}

fn one(p: &pb::PoolInfo) -> String {
    let mut out = table(std::slice::from_ref(p));
    let _ = writeln!(
        out,
        "  full at: {} % warning, {} % critical, {} % read only\n  \
         inline up to {}, replicated up to {}",
        p.warning_threshold_pct,
        p.critical_threshold_pct,
        p.readonly_threshold_pct,
        format_bytes(p.inline_threshold_bytes),
        format_bytes(p.replication_ceiling_bytes),
    );
    if p.requires_migration {
        out += "  its chunks go into slabs later\n";
    }
    out
}

/// Do it at the node, as the admin whose certificate this is.
pub fn run(step: &Step, node: &ServerTarget, json: bool) -> Result<String, String> {
    const HERE_ONLY: &str = "the other nodes keep their own: ask each of them too";
    let (at, text, value) = match step {
        Step::List => {
            let (at, got) = on_one_node(node, |channel| async move {
                let ask = pb::ListPoolsRequest {};
                Ok(Client::new(channel).list_pools(ask).await?.into_inner())
            })?;
            let all: Vec<_> = got.pools.iter().map(as_json).collect();
            (at, table(&got.pools), json!({ "pools": all }))
        }
        Step::Show(name) => {
            let (at, got) = on_one_node(node, |channel| async move {
                let pool_name = name.clone();
                let ask = pb::GetPoolRequest { pool_name };
                Ok(Client::new(channel).get_pool(ask).await?.into_inner())
            })?;
            (at, one(&got), as_json(&got))
        }
        Step::Status(name) => {
            let (at, got) = on_one_node(node, |channel| async move {
                let pool_name = name.clone();
                let ask = pb::PoolStatusRequest { pool_name };
                Ok(Client::new(channel).pool_status(ask).await?.into_inner())
            })?;
            let pool = got.pool.unwrap_or_default();
            let (used, size) = (pool.used_bytes, pool.capacity_bytes);
            let text = format!(
                "{name}: {}, {} of {} used\n",
                got.capacity_state,
                format_bytes(used),
                format_bytes(size)
            );
            let value = json!({
                "pool_name": name,
                "capacity_state": got.capacity_state,
                "used_bytes": used,
                "capacity_bytes": size,
            });
            (at, text, value)
        }
        Step::Create(ask) => {
            let (at, ()) = on_one_node(node, |channel| async move {
                Client::new(channel).create_pool(ask.clone()).await?;
                Ok(())
            })?;
            let name = &ask.pool_name;
            let text = format!("pool {name} is made at this node; {HERE_ONLY}\n");
            (at, text, json!({ "pool_name": name, "created": true }))
        }
        Step::SetDurability(ask) => {
            let (at, ()) = on_one_node(node, |channel| async move {
                let mut there = Client::new(channel);
                there.set_pool_durability(ask.clone()).await?;
                Ok(())
            })?;
            let name = &ask.pool_name;
            let text = format!("the durability of {name} is set at this node; {HERE_ONLY}\n");
            (at, text, json!({ "pool_name": name, "set": true }))
        }
    };
    Ok(at.said(&text, value, json))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked_at(at: &str, words: &[&str]) -> Result<Step, String> {
        let tls = ["--control", at, "--ca", "a", "--cert", "c", "--key", "k"];
        let all: Vec<_> = words.iter().chain(&tls).map(|w| (*w).to_owned()).collect();
        parse(&all).map(|(step, _)| step)
    }

    #[test]
    fn the_words_say_what_to_do() {
        let asked = |words: &str| {
            let words: Vec<_> = words.split_whitespace().collect();
            asked_at("h:1", &words)
        };
        assert_eq!(asked("list"), Ok(Step::List));
        assert_eq!(asked("show p"), Ok(Step::Show("p".into())));
        assert_eq!(asked("status p"), Ok(Step::Status("p".into())));
        let words = "create p --durability replication --replication-copies 3 --role inline \
                     --device-class hdd --initial-capacity 2GiB --inline-threshold 4K \
                     --replication-ceiling 1M --slab-ec";
        let made = pb::CreatePoolRequest {
            pool_name: "p".into(),
            device_class: "hdd".into(),
            durability_kind: "replication".into(),
            replication_copies: 3,
            initial_capacity_bytes: 2 << 30,
            role: "inline".into(),
            inline_threshold_bytes: 4096,
            replication_ceiling_bytes: 1 << 20,
            requires_migration: true,
            ..Default::default()
        };
        assert_eq!(asked(words), Ok(Step::Create(made)));
        let set = pb::SetPoolDurabilityRequest {
            pool_name: "p".into(),
            durability_kind: "erasure_coding".into(),
            replication_copies: 0,
            ec_data_shards: 4,
            ec_parity_shards: 2,
        };
        let words = "set-durability p --durability erasure_coding --ec-data 4 --ec-parity 2";
        assert_eq!(asked(words), Ok(Step::SetDurability(set)));
        for wrong in [
            "",
            "list p",
            "list --slab-ec",
            "list --role inline",
            "show",
            "describe p",
            "create",
            "create p",
            "create p --durability inline --initial-capacity much",
            "create p --durability replication --replication-copies three",
            "create p --durability inline --copies 3",
            "set-durability p",
            "set-durability p --durability inline --role chunk",
            "set-durability p --durability inline --slab-ec",
            "rebalance p",
            "set-thresholds p",
        ] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn one_node_has_to_be_named() {
        for words in [
            &["list"][..],
            &["show", "p"],
            &["status", "p"],
            &["create", "p", "--durability", "inline"],
            &["set-durability", "p", "--durability", "inline"],
        ] {
            assert!(asked_at("h:1", words).is_ok());
            let why = asked_at("h:1,h:2", words).unwrap_err();
            assert!(why.contains("about one node"), "{why}");
        }
    }

    #[test]
    fn a_pool_is_shown() {
        let pool = pb::PoolInfo {
            pool_name: "cold".into(),
            durability_kind: "erasure_coding".into(),
            ec_data_shards: 4,
            ec_parity_shards: 2,
            requires_migration: true,
            ..Default::default()
        };
        let text = one(&pool);
        assert!(text.contains("cold"), "{text}");
        assert!(text.contains("EC 4+2"), "{text}");
        assert!(text.contains("slabs"), "{text}");
        assert_eq!(as_json(&pool)["ec_data_shards"], 4);
    }
}
