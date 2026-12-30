//! `kiseki-admin compression`: whether what a tenant writes is compressed before it is encrypted
//! (`I-K14`, ADR-044), for the tenant's admin.

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;

use super::{on_control_leader, ServerFlags, ServerTarget};

/// What to do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Show,
    Turn(bool),
}

/// The words after `compression`.
pub fn parse(rest: &[String]) -> Result<(Step, ServerTarget), String> {
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut words = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if !rest[i].starts_with("--") {
            words.push(rest[i].as_str());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown compression option: {}", rest[i]));
        }
        i += 1;
    }
    let step = match words[..] {
        ["show"] => Step::Show,
        ["on"] => Step::Turn(true),
        ["off"] => Step::Turn(false),
        _ => return Err("compression takes `show`, `on` or `off`".into()),
    };
    Ok((step, flags.target("compression")?))
}

fn shown(got: pb::GetCompressionResponse, json: bool) -> String {
    let (on, hipaa) = (got.on, got.hipaa);
    if json {
        return format!(r#"{{"on":{on},"hipaa":{hipaa}}}"#);
    }
    let set = if on { "on" } else { "off" };
    let but = if hipaa {
        "; HIPAA applies to the tenant, so nothing is compressed"
    } else if on {
        ", except in buckets to which HIPAA applies"
    } else {
        ""
    };
    format!("compression {set}{but}\n")
}

/// Show or set it, as the tenant's admin whose certificate this is.
pub fn run(step: Step, control: &ServerTarget, json: bool) -> Result<String, String> {
    match step {
        Step::Show => {
            let got = on_control_leader(control, |channel| async move {
                let ask = pb::GetCompressionRequest {};
                let got = Client::new(channel).get_compression(ask).await?;
                Ok(got.into_inner())
            })?;
            Ok(shown(got, json))
        }
        Step::Turn(on) => {
            on_control_leader(control, |channel| async move {
                let ask = pb::SetCompressionRequest { on };
                Client::new(channel).set_compression(ask).await?;
                Ok(())
            })?;
            Ok(if json {
                r#"{"set":true}"#.into()
            } else {
                "set; it counts for what is written from now on, on a node that is cut off after a minute at most\n".into()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(words: &[&str]) -> Result<Step, String> {
        let tls = ["--control", "h:1", "--ca", "a", "--cert", "c", "--key", "k"];
        let all: Vec<_> = words.iter().chain(&tls).map(|w| (*w).to_owned()).collect();
        parse(&all).map(|(step, _)| step)
    }

    #[test]
    fn the_words_say_what_to_do() {
        assert_eq!(asked(&["show"]), Ok(Step::Show));
        assert_eq!(asked(&["on"]), Ok(Step::Turn(true)));
        assert_eq!(asked(&["off"]), Ok(Step::Turn(false)));
        for wrong in [&[][..], &["true"], &["on", "bucket"], &["on", "--cluster"]] {
            assert!(asked(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn what_is_set_can_be_read() {
        let of = |on, hipaa| pb::GetCompressionResponse { on, hipaa };
        assert_eq!(shown(of(true, false), true), r#"{"on":true,"hipaa":false}"#);
        assert_eq!(shown(of(false, false), false), "compression off\n");
        assert!(shown(of(true, false), false).starts_with("compression on, except"));
        assert!(shown(of(true, true), false).contains("nothing is compressed"));
    }
}
