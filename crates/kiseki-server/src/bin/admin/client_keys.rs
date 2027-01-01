//! `kiseki-admin client-keys`: whether the clients of a bucket get the keys of what they may read,
//! and decrypt it themselves (`I-NG6c`, ADR-042 §10.1). It takes the tenant's admin and one of the
//! cluster.

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;

use super::{namespace_of, on_control_leader, ServerFlags, ServerTarget};

/// What to do with the bucket.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Show,
    /// The tenant's admin: a key that a client has may outlive a shred.
    Accept(bool),
    /// A cluster admin.
    Turn(bool),
}

/// The words after `client-keys`.
pub fn parse(rest: &[String]) -> Result<(Step, String, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut words = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if !rest[i].starts_with("--") {
            words.push(rest[i].as_str());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown client-keys option: {}", rest[i]));
        }
        i += 1;
    }
    let (step, bucket) = match words[..] {
        ["show", bucket] => (Step::Show, bucket),
        ["accept", bucket] => (Step::Accept(true), bucket),
        ["withdraw", bucket] => (Step::Accept(false), bucket),
        ["on", bucket] => (Step::Turn(true), bucket),
        ["off", bucket] => (Step::Turn(false), bucket),
        _ => {
            let why = "client-keys takes `show`, `accept`, `withdraw`, `on` or `off`, and a bucket";
            return Err(why.into());
        }
    };
    Ok((step, bucket.to_owned(), flags.target("client-keys")?))
}

fn shown(got: &pb::GetCryptoBoundaryResponse, json: bool) -> String {
    let (accepted, on, in_force) = (got.best_effort_shred, got.trusted_compute, got.in_force);
    if json {
        let against = serde_json::Value::from(got.against.as_str());
        return format!(
            r#"{{"accepted":{accepted},"on":{on},"in_force":{in_force},"against":{against}}}"#
        );
    }
    let now = match (in_force, got.against.as_str()) {
        (true, _) => "clients get the keys of what they may read".to_owned(),
        (false, "") => "clients get no keys".to_owned(),
        (false, why) => format!("clients get no keys: {why}"),
    };
    let accepted = if accepted { "accepted" } else { "not accepted" };
    let on = if on { "on" } else { "off" };
    format!("{now}\nthe tenant's admin: {accepted}\na cluster admin: {on}\n")
}

/// Show or set it, as the admin whose certificate this is.
pub fn run(step: Step, bucket: &str, control: &ServerTarget, json: bool) -> Result<String, String> {
    let namespace_id = Some(namespace_of(bucket));
    let (best_effort_shred, trusted_compute) = match step {
        Step::Show => {
            let got = on_control_leader(control, |channel| {
                let namespace_id = namespace_id.clone();
                async move {
                    let ask = pb::GetCryptoBoundaryRequest { namespace_id };
                    let got = Client::new(channel).get_crypto_boundary(ask).await?;
                    Ok(got.into_inner())
                }
            })?;
            return Ok(shown(&got, json));
        }
        Step::Accept(yes) => (Some(yes), None),
        Step::Turn(on) => (None, Some(on)),
    };
    on_control_leader(control, |channel| {
        let namespace_id = namespace_id.clone();
        async move {
            let ask = pb::SetCryptoBoundaryRequest {
                namespace_id,
                best_effort_shred,
                trusted_compute,
            };
            Client::new(channel).set_crypto_boundary(ask).await?;
            Ok(())
        }
    })?;
    let said = match step {
        _ if json => r#"{"set":true}"#,
        Step::Accept(true) => {
            "accepted: once a cluster admin turns it on, clients get keys that may outlive a shred, \
             and open what was recorded of a link without TLS\n"
        }
        Step::Turn(true) => "on: clients get the keys of what they may read\n",
        _ => {
            "set: within seconds no client gets a key any more, from a node that is cut off after a \
             minute at most. Who has one keeps it\n"
        }
    };
    Ok(said.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(words: &[&str]) -> Result<(Step, String), String> {
        let tls = ["--control", "h:1", "--ca", "a", "--cert", "c", "--key", "k"];
        let all: Vec<_> = words.iter().chain(&tls).map(|w| (*w).to_owned()).collect();
        parse(&all).map(|(step, bucket, _)| (step, bucket))
    }

    #[test]
    fn the_words_say_what_to_do() {
        for (word, step) in [
            ("show", Step::Show),
            ("accept", Step::Accept(true)),
            ("withdraw", Step::Accept(false)),
            ("on", Step::Turn(true)),
            ("off", Step::Turn(false)),
        ] {
            assert_eq!(asked(&[word, "b"]), Ok((step, "b".to_owned())));
            assert!(asked(&[word]).is_err() && asked(&[word, "b", "c"]).is_err());
        }
        for wrong in [&[][..], &["true", "b"], &["on", "b", "--cluster"]] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn what_is_set_can_be_read() {
        let of = |accepted, on, against: &str| pb::GetCryptoBoundaryResponse {
            best_effort_shred: accepted,
            trusted_compute: on,
            in_force: on && against.is_empty(),
            against: against.into(),
        };
        assert_eq!(
            shown(&of(true, true, "a \"b\""), true),
            r#"{"accepted":true,"on":true,"in_force":false,"against":"a \"b\""}"#
        );
        let text = shown(&of(true, true, ""), false);
        assert!(text.starts_with("clients get the keys of what they may read\n"));
        let text = shown(&of(true, false, ""), false);
        assert!(text.starts_with("clients get no keys\n") && text.contains(": accepted"));
        let text = shown(&of(true, true, "HIPAA"), false);
        assert!(text.starts_with("clients get no keys: HIPAA\n"));
    }
}
