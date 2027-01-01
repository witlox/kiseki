//! `kiseki-admin operation-records pipeline` and `… receive`: the tenant's records leave the audit
//! log only after its receiver has them (ADR-009 §7), and a receiver that puts them into files.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::future::Future;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use kiseki_proto::v1 as pb;
use pb::control_service_client::ControlServiceClient as Client;
use pb::operation_records_part::{Part, Unreadable};
use pb::RecordsFetched;
use tonic::{Code, Status};

use super::records_read::{lines, shown, MESSAGE};
use super::{on_control_leader, ServerTarget};

/// What to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Pipeline {
    /// Print whether there is one, and up to when it has everything.
    Show,
    /// Turn it on or off. A cluster admin turns off that of a tenant whose key is destroyed.
    Turn(bool, Option<String>),
    /// Go on without this segment of this node.
    GiveUp(u64, String),
    /// Print for whom something waits.
    Waiting,
    /// Be the receiver: put the records into this directory. Once, or for as long as this runs.
    Receive(PathBuf, bool),
}

/// The words from `pipeline` or `receive` on.
pub fn parse(words: &[&str]) -> Option<Pipeline> {
    let into = |directory: &str, once| Some(Pipeline::Receive(directory.into(), once));
    match words {
        ["pipeline", "show"] => Some(Pipeline::Show),
        ["pipeline", "on"] => Some(Pipeline::Turn(true, None)),
        ["pipeline", "off"] => Some(Pipeline::Turn(false, None)),
        ["pipeline", "off", tenant] => {
            let tenant = uuid::Uuid::parse_str(tenant).ok()?.to_string();
            Some(Pipeline::Turn(false, Some(tenant)))
        }
        ["pipeline", "give-up", node, segment] => {
            let segment = uuid::Uuid::parse_str(segment).ok()?.to_string();
            Some(Pipeline::GiveUp(node.parse().ok()?, segment))
        }
        ["pipeline", "waiting"] => Some(Pipeline::Waiting),
        ["receive", directory] => into(directory, false),
        ["receive", directory, "once"] => into(directory, true),
        _ => None,
    }
}

fn pipeline_shown(now: &pb::RecordPipeline, json: bool) -> String {
    let at = |ms: u64| Some(ms).filter(|ms| *ms > 0).map(shown);
    if json {
        let of = |n: &pb::record_pipeline::OfNode| serde_json::json!({"node": n.node_id, "confirmed_to": at(n.confirmed_ms)});
        let nodes: Vec<_> = now.nodes.iter().map(of).collect();
        let by = Some(&now.last_by).filter(|by| !by.is_empty());
        let line = serde_json::json!({
            "on": now.on, "number": now.number, "last_confirmed": at(now.last_ms), "by": by,
            "nodes": nodes, "removed_before": at(now.from_ms),
            "events_confirmed": now.events_confirmed, "events_last": now.events_last,
        });
        return format!("{line}\n");
    }
    if !now.on {
        return "off: audit records leave when the audit log's limits say so\n".into();
    }
    let mut text = "on\n".to_owned();
    let _ = match at(now.last_ms) {
        Some(last) => writeln!(text, "confirmed last at {last} by {:?}", now.last_by),
        None => writeln!(text, "nothing is confirmed yet"),
    };
    let _ = writeln!(
        text,
        "events of the tenant itself: confirmed to #{} of #{}",
        now.events_confirmed, now.events_last
    );
    for of in &now.nodes {
        let to = at(of.confirmed_ms);
        let to = to.map_or_else(|| "nothing yet".into(), |to| format!("confirmed to {to}"));
        let _ = writeln!(text, "node {}: {to}", of.node_id);
    }
    if let Some(from) = at(now.from_ms) {
        let _ = writeln!(text, "// what ended before {from} had been removed already");
    }
    text
}

fn waiting_shown(all: &pb::ListWaitingRecordsResponse, json: bool) -> String {
    let mut text = String::new();
    for of in &all.waiting {
        let tenant = of.tenant_id.as_ref().map_or("-", |t| t.value.as_str());
        let (bytes, since) = (of.bytes, shown(of.since_ms));
        let _ = if json {
            let line = serde_json::json!({"tenant": tenant, "bytes": bytes, "since": since});
            writeln!(text, "{line}")
        } else {
            writeln!(text, "{tenant}: {bytes} bytes since {since}")
        };
    }
    text
}

/// How the names of this command's files begin.
const NAME: &str = "kiseki-records-";
/// An answer is over in minutes, so a part that is older belongs to nobody any more.
const LEFT_BEHIND: Duration = Duration::from_secs(24 * 3600);

/// A part goes with whoever writes it, or a disk that is full stays full. Once it is a file it has
/// another name.
struct Unfinished(PathBuf);

impl Drop for Unfinished {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// One answer, as a file. It has its name only once all of it is on the disk. Nothing in the names
/// depends on who else writes into the directory.
struct Shelf {
    directory: PathBuf,
    part: Unfinished,
    file: BufWriter<File>,
    node: u64,
    /// The last of each node: what comes before it is in the file.
    fetched: BTreeMap<u64, RecordsFetched>,
    /// The same of the events of the tenant's own stream.
    events: Option<pb::EventsFetched>,
    is_more: bool,
    unreadable: Vec<(u64, Unreadable)>,
}

/// Make it, and those above it, so that they are there after a loss of power.
fn make_directory(directory: &Path) -> std::io::Result<()> {
    let above = directory.parent().filter(|p| !p.as_os_str().is_empty());
    let above = above.unwrap_or(Path::new("."));
    let sync = || File::open(above)?.sync_all();
    if directory.is_dir() {
        // Whoever made it may not have come so far. It may be in one that nobody here can read.
        let _ = sync();
        return Ok(());
    }
    make_directory(above)?;
    match std::fs::create_dir(directory) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    sync()
}

/// Parts that a run left when it was killed. None of them was confirmed.
fn clear(directory: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let written = entry.metadata().and_then(|m| m.modified());
        let age = written.map(|at| at.elapsed().unwrap_or_default());
        let is_old = age.is_ok_and(|age| age > LEFT_BEHIND);
        if is_old && name.starts_with(NAME) && name.ends_with(".part") {
            // Another one may do the same.
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

impl Shelf {
    fn new(directory: &Path) -> std::io::Result<Self> {
        make_directory(directory)?;
        clear(directory)?;
        let part = directory.join(format!("{NAME}{}.part", uuid::Uuid::new_v4()));
        let mut options = File::options();
        // They say who did what.
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.write(true).create_new(true).open(&part)?;
        Ok(Self {
            directory: directory.to_owned(),
            part: Unfinished(part),
            file: BufWriter::new(file),
            node: 0,
            fetched: BTreeMap::new(),
            events: None,
            is_more: false,
            unreadable: Vec::new(),
        })
    }

    fn put(&mut self, part: Part) -> std::io::Result<()> {
        match &part {
            Part::Fetched(up_to) => {
                self.fetched.insert(up_to.node_id, *up_to);
            }
            Part::EventsFetched(up_to) => self.events = Some(*up_to),
            Part::More(_) => self.is_more = true,
            Part::Unreadable(what) if !what.given_up => {
                self.unreadable.push((self.node, what.clone()));
            }
            Part::Unreadable(_)
            | Part::Node(_)
            | Part::Records(_)
            | Part::Events(_)
            | Part::Told(_) => {}
        }
        let text = lines(part, &mut self.node, true);
        self.file.write_all(text.as_bytes())
    }

    /// Only after this may anything be confirmed. `None` if there was nothing new.
    fn close(self) -> std::io::Result<Option<PathBuf>> {
        let file = self.file.into_inner();
        let file = file.map_err(std::io::IntoInnerError::into_error)?;
        if self.fetched.is_empty() && self.events.is_none() {
            return Ok(None);
        }
        file.sync_all()?;
        let now = std::time::SystemTime::now();
        let now = now.duration_since(std::time::UNIX_EPOCH);
        let now = now.map_or(0, |d| d.as_micros());
        // In the order in which they were written.
        let name = format!("{NAME}{now:016}-{}.jsonl", uuid::Uuid::new_v4());
        let path = self.directory.join(name);
        std::fs::rename(&self.part.0, &path)?;
        File::open(&self.directory)?.sync_all()?;
        Ok(Some(path))
    }
}

/// What became of one round.
#[derive(Default)]
struct Round {
    /// Something was confirmed.
    is_news: bool,
    /// There is more than was in the answer.
    is_more: bool,
    /// What whoever runs this has to hear.
    why: Vec<String>,
}

impl Round {
    /// Of `count` nodes something was confirmed, and maybe of the events.
    fn hears(&mut self, holds: &pb::ConfirmOperationRecordsResponse, count: usize, events: bool) {
        self.is_news = !holds.node_ids.is_empty() || holds.events;
        // Something came late from a node of which it does not hold, or the pipeline is another one.
        self.is_more |= holds.node_ids.len() < count || events && !holds.events;
    }
}

/// The server says something, or reads, at least so often.
const SILENCE: Duration = Duration::from_secs(300);

/// The disk's errors end the program, and say what is wrong. It is not the server that says `ABORTED`.
fn of_the_disk(into: &Path) -> impl Fn(std::io::Error) -> Status + '_ {
    move |e| Status::aborted(format!("{}: {e}", into.display()))
}

/// The file is there. If nobody hears of it now, the next answer has all of it once more.
async fn until_heard<T, F>(ask: impl Fn() -> F) -> Result<T, Status>
where
    F: Future<Output = Result<T, Status>>,
{
    for seconds in [1, 2, 4, 8, 16] {
        match ask().await {
            Err(status) if !is_final(&status) => {
                tokio::time::sleep(Duration::from_secs(seconds)).await;
            }
            answer => return answer,
        }
    }
    ask().await
}

async fn round(channel: tonic::transport::Channel, into: &Path) -> Result<Round, Status> {
    let mut client = Client::new(channel).max_decoding_message_size(MESSAGE);
    let ask = pb::FetchOperationRecordsRequest { events: true };
    let mut parts = client.fetch_operation_records(ask).await?.into_inner();
    let mut shelf = Shelf::new(into).map_err(of_the_disk(into))?;
    let mut round = Round::default();
    loop {
        // A connection can end without a word.
        let part = tokio::time::timeout(SILENCE, parts.message()).await;
        match part.unwrap_or_else(|_| Err(Status::deadline_exceeded("the server is silent"))) {
            Ok(Some(part)) => {
                let put = part.part.map_or(Ok(()), |part| shelf.put(part));
                put.map_err(of_the_disk(into))?;
            }
            Ok(None) => break,
            Err(why) => {
                // What came before that can be confirmed.
                round.why.push(format!("the answer broke off: {why}"));
                break;
            }
        }
    }
    for (node, of) in std::mem::take(&mut shelf.unreadable) {
        round.why.push(format!(
            "node {node}: {} records from {} to {} cannot be read now, and none after them is \
             fetched: {} (if it stays so: `pipeline give-up {node} {}`)",
            of.records,
            shown(of.first_ms),
            shown(of.last_ms),
            of.why,
            of.segment
        ));
    }
    round.is_more = shelf.is_more;
    let fetched: Vec<_> = shelf.fetched.values().copied().collect();
    let events = shelf.events;
    if shelf.close().map_err(of_the_disk(into))?.is_some() {
        let count = fetched.len();
        let ask = pb::ConfirmOperationRecordsRequest { fetched, events };
        let confirm = || {
            let (mut client, ask) = (client.clone(), ask.clone());
            async move { client.confirm_operation_records(ask).await }
        };
        let holds = until_heard(confirm).await?.into_inner();
        round.hears(&holds, count, events.is_some());
    }
    Ok(round)
}

/// How often a receiver asks if there was nothing more.
const EVERY: Duration = Duration::from_secs(60);
/// So often it asks at once, although nothing could be confirmed: segments are merged while they
/// are read.
const AGAIN: u32 = 5;

/// It cannot be otherwise the next time, unless somebody does something.
fn is_final(status: &Status) -> bool {
    matches!(
        status.code(),
        Code::PermissionDenied
            | Code::Unauthenticated
            | Code::FailedPrecondition
            | Code::InvalidArgument
            | Code::Unimplemented
            | Code::Aborted
    )
}

/// From the first server that answers, beginning with the one at `first`. The second is `true` if to go on
/// makes no sense.
fn from_any(into: &Path, first: usize, at: &ServerTarget) -> Result<Round, (String, bool)> {
    let mut why = Vec::new();
    for n in 0..at.addrs.len() {
        let mut one = at.clone();
        one.addrs = vec![at.addrs[(first + n) % at.addrs.len()].clone()];
        match on_control_leader(
            &one,
            |channel| async move { Ok(round(channel, into).await) },
        ) {
            Ok(Ok(round)) => return Ok(round),
            Ok(Err(status)) if is_final(&status) => return Err((status.to_string(), true)),
            Ok(Err(status)) => why.push(format!("{}: {status}", one.addrs[0])),
            Err(error) => why.push(error),
        }
    }
    Err((why.join("\n"), false))
}

fn receive(into: &Path, once: bool, at: &ServerTarget) -> Result<String, String> {
    // Not all of them at the same server.
    let mut first = usize::from(uuid::Uuid::new_v4().as_bytes()[0]);
    let mut idle = 0;
    loop {
        let round = from_any(into, first, at);
        first = first.wrapping_add(1);
        let round = match round {
            Ok(round) => round,
            Err((why, is_over)) if once || is_over => return Err(why),
            Err((why, _)) => Round {
                why: vec![why],
                ..Round::default()
            },
        };
        for why in &round.why {
            eprintln!("{why}");
        }
        idle = if round.is_news { 0 } else { idle + 1 };
        if round.is_more && idle < AGAIN {
            std::thread::sleep(if round.is_news {
                Duration::ZERO
            } else {
                Duration::from_secs(1)
            });
            continue;
        }
        if once {
            return match (round.why.is_empty(), round.is_more) {
                (true, false) => Ok(String::new()),
                (false, _) => Err("this is not all".into()),
                (true, true) => Err("this is not all: the audit log changes all the time".into()),
            };
        }
        idle = 0;
        std::thread::sleep(EVERY);
    }
}

/// Do it.
pub fn run(what: &Pipeline, control: &ServerTarget, json: bool) -> Result<String, String> {
    match what {
        Pipeline::Show => {
            let now = on_control_leader(control, |channel| async move {
                let ask = pb::GetRecordPipelineRequest {};
                let now = Client::new(channel).get_record_pipeline(ask).await?;
                Ok(now.into_inner())
            })?;
            Ok(pipeline_shown(&now, json))
        }
        Pipeline::Turn(on, tenant) => {
            let now = on_control_leader(control, |channel| async move {
                let tenant_id = tenant.clone().map(|value| pb::OrgId { value });
                let ask = pb::SetRecordPipelineRequest { on: *on, tenant_id };
                let now = Client::new(channel).set_record_pipeline(ask).await?;
                Ok(now.into_inner())
            })?;
            Ok(pipeline_shown(&now, json))
        }
        Pipeline::GiveUp(node_id, segment) => {
            on_control_leader(control, |channel| async move {
                let ask = pb::GiveUpRecordsRequest {
                    node_id: *node_id,
                    segment: segment.clone(),
                };
                Client::new(channel).give_up_records(ask).await?;
                Ok(())
            })?;
            Ok(if json {
                "{\"given_up\":true}\n".into()
            } else {
                "the receiver goes on without it; it stays in the audit log as long as others\n"
                    .into()
            })
        }
        Pipeline::Waiting => {
            let all = on_control_leader(control, |channel| async move {
                let ask = pb::ListWaitingRecordsRequest {};
                let all = Client::new(channel).list_waiting_records(ask).await?;
                Ok(all.into_inner())
            })?;
            Ok(waiting_shown(&all, json))
        }
        Pipeline::Receive(into, once) => receive(into, *once, control),
    }
}

#[cfg(test)]
mod tests {
    use pb::operation_records_part::{More, Node, Records};

    use super::*;

    const ID: &str = "00000000-0000-0000-0000-000000000007";

    #[test]
    fn the_words_say_what_is_meant() {
        for (words, meant) in [
            (&["pipeline", "show"][..], Some(Pipeline::Show)),
            (&["pipeline", "on"], Some(Pipeline::Turn(true, None))),
            (&["pipeline", "off"], Some(Pipeline::Turn(false, None))),
            (
                &["pipeline", "off", "00000000-0000-0000-0000-0000000000A1"],
                Some(Pipeline::Turn(
                    false,
                    Some("00000000-0000-0000-0000-0000000000a1".into()),
                )),
            ),
            (&["pipeline", "off", "acme"], None),
            (
                &["pipeline", "on", "00000000-0000-0000-0000-0000000000a1"],
                None,
            ),
            (&["pipeline", "waiting"], Some(Pipeline::Waiting)),
            (
                &["pipeline", "give-up", "3", ID],
                Some(Pipeline::GiveUp(3, ID.into())),
            ),
            (
                &["receive", "d"],
                Some(Pipeline::Receive("d".into(), false)),
            ),
            (
                &["receive", "d", "once"],
                Some(Pipeline::Receive("d".into(), true)),
            ),
            (&["pipeline"], None),
            (&["pipeline", "give-up", "3"], None),
            (&["pipeline", "give-up", "3", "x"], None),
            (&["receive"], None),
            (&["receive", "d", "twice"], None),
        ] {
            assert_eq!(parse(words), meant, "{words:?}");
        }
    }

    const fn up_to(node_id: u64, to_ms: u64) -> RecordsFetched {
        RecordsFetched {
            pipeline: 1,
            node_id,
            to_ms,
            late: 0,
        }
    }

    fn some(sequence: u64) -> Part {
        let record = pb::OperationRecord {
            sequence,
            ..pb::OperationRecord::default()
        };
        Part::Records(Records {
            records: vec![record],
        })
    }

    fn node(node_id: u64) -> Part {
        Part::Node(Node {
            node_id,
            ..Node::default()
        })
    }

    fn names(directory: &Path) -> Vec<String> {
        let names = std::fs::read_dir(directory).unwrap();
        let mut names: Vec<_> = names
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The last of each node is what may be confirmed, and until then no file looks finished.
    #[test]
    fn an_answer_is_a_file_once_it_is_whole() {
        let dir = tempfile::tempdir().unwrap();
        // Half a line that a run left two days ago, that of one that is at work, and another program's.
        let old = std::time::SystemTime::now() - 2 * LEFT_BEHIND;
        for (name, at) in [
            ("kiseki-records-1.part", old),
            ("kiseki-records-2.part", std::time::SystemTime::now()),
            ("film.part", old),
        ] {
            let file = File::create(dir.path().join(name)).unwrap();
            file.set_modified(at).unwrap();
        }
        let mut shelf = Shelf::new(dir.path()).unwrap();
        for part in [
            node(1),
            some(5),
            Part::Fetched(up_to(1, 10)),
            some(6),
            Part::Fetched(up_to(1, 20)),
            node(2),
            some(9),
            Part::Fetched(up_to(2, 15)),
            Part::More(More {}),
        ] {
            shelf.put(part).unwrap();
        }
        let part = |of: &Shelf| of.part.0.file_name().unwrap().to_str().unwrap().to_owned();
        let own = part(&shelf);
        assert_eq!(names(dir.path()).len(), 3);
        assert!(names(dir.path()).contains(&"kiseki-records-2.part".to_owned()));
        assert!(names(dir.path()).contains(&"film.part".to_owned()));
        // A second one in the same directory takes nothing from it.
        let mut other = Shelf::new(dir.path()).unwrap();
        assert_ne!(part(&other), own);
        other.put(some(1)).unwrap();
        let others = part(&other);
        drop(other);
        assert!(!names(dir.path()).contains(&others));
        let last: Vec<_> = shelf.fetched.values().copied().collect();
        assert_eq!(
            (last, shelf.is_more),
            (vec![up_to(1, 20), up_to(2, 15)], true)
        );
        let path = shelf.close().unwrap().unwrap();
        assert!(!names(dir.path()).contains(&own));
        let mode = std::os::unix::fs::PermissionsExt::mode(&path.metadata().unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);
        let text = std::fs::read_to_string(path).unwrap();
        let of = |line: &str| -> (u64, Option<u64>) {
            let line: serde_json::Value = serde_json::from_str(line).unwrap();
            (line["node"].as_u64().unwrap(), line["sequence"].as_u64())
        };
        let found: Vec<_> = text.lines().map(of).collect();
        let wanted = [
            (1, None),
            (1, Some(5)),
            (1, Some(6)),
            (2, None),
            (2, Some(9)),
        ];
        assert_eq!(found, wanted);
    }

    /// They are in the file as they came, and may be confirmed when it is there.
    #[test]
    fn events_are_in_the_file_too() {
        use pb::operation_records_part::{Event, Events, Told};
        let dir = tempfile::tempdir().unwrap();
        let mut shelf = Shelf::new(dir.path()).unwrap();
        let head = Events {
            confirmed: 3,
            first: 2,
            removed_before_ms: 1000,
        };
        let event = Event {
            sequence: 4,
            at_ms: 2000,
            r#type: "KeyRotation".into(),
            actor: "CN=a\nb".into(),
            text: "rotated".into(),
        };
        let up_to = pb::EventsFetched {
            pipeline: 1,
            last: 4,
        };
        let told = Told {
            events: vec![event],
        };
        for part in [
            Part::Events(head),
            Part::Told(told),
            Part::EventsFetched(up_to),
        ] {
            shelf.put(part).unwrap();
        }
        assert_eq!(shelf.events, Some(up_to));
        let text = std::fs::read_to_string(shelf.close().unwrap().unwrap()).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let wanted = [
            serde_json::json!({
                "events_after": 3, "first": 2, "removed_before": "1970-01-01T00:00:01.000Z",
            }),
            serde_json::json!({
                "event": 4, "at": "1970-01-01T00:00:02.000Z", "type": "KeyRotation",
                "actor": "CN=a\nb", "text": "rotated",
            }),
        ];
        assert_eq!(lines, wanted);
    }

    /// It says in place of the records that they are not there, and gives the file up to nobody.
    #[test]
    fn what_was_given_up_is_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let into = dir.path().join("a/b");
        let mut shelf = Shelf::new(&into).unwrap();
        let what = Unreadable {
            segment: ID.into(),
            given_up: true,
            ..Unreadable::default()
        };
        for part in [node(1), Part::Unreadable(what), Part::Fetched(up_to(1, 10))] {
            shelf.put(part).unwrap();
        }
        assert_eq!(shelf.unreadable, []);
        let text = std::fs::read_to_string(shelf.close().unwrap().unwrap()).unwrap();
        let last: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(
            (&last["segment"], &last["given_up"]),
            (&ID.into(), &true.into())
        );
    }

    /// It asks once more when nobody answered, and not for ever.
    #[tokio::test(start_paused = true)]
    async fn a_confirmation_is_sent_until_somebody_hears_it() {
        let asked = std::cell::Cell::new(0);
        let answers = |good_at: u32, else_code: Code| {
            let asked = &asked;
            asked.set(0);
            until_heard(move || async move {
                asked.set(asked.get() + 1);
                if asked.get() == good_at {
                    Ok(good_at)
                } else {
                    Err(Status::new(else_code, "x"))
                }
            })
        };
        assert_eq!(answers(3, Code::Unavailable).await.unwrap(), 3);
        let lost = answers(9, Code::Unavailable).await;
        assert_eq!(
            (lost.unwrap_err().code(), asked.get()),
            (Code::Unavailable, 6)
        );
        let refused = answers(9, Code::PermissionDenied).await;
        assert_eq!(
            (refused.unwrap_err().code(), asked.get()),
            (Code::PermissionDenied, 1)
        );
    }

    /// If it does not hold, the next answer has it once more.
    #[test]
    fn what_does_not_hold_is_asked_for_again() {
        for (nodes, of_events, count, events, wanted) in [
            (vec![1], false, 1, false, (true, false)),
            (vec![], true, 0, true, (true, false)),
            (vec![1], false, 1, true, (true, true)),
            (vec![], true, 1, true, (true, true)),
            (vec![], false, 0, true, (false, true)),
        ] {
            let holds = pb::ConfirmOperationRecordsResponse {
                node_ids: nodes,
                events: of_events,
            };
            let mut round = Round::default();
            round.hears(&holds, count, events);
            assert_eq!((round.is_news, round.is_more), wanted, "{holds:?} {count}");
        }
    }

    /// What passes does not end the program.
    #[test]
    fn it_ends_when_somebody_has_to_do_something() {
        for (code, ends) in [
            (Code::PermissionDenied, true),
            (Code::FailedPrecondition, true),
            (Code::Aborted, true),
            (Code::Unavailable, false),
            (Code::ResourceExhausted, false),
            (Code::Cancelled, false),
            (Code::Unknown, false),
            (Code::Internal, false),
        ] {
            assert_eq!(is_final(&Status::new(code, "x")), ends, "{code:?}");
        }
    }

    /// Nothing can be confirmed of it, so it comes again.
    #[test]
    fn an_answer_without_news_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut shelf = Shelf::new(dir.path()).unwrap();
        shelf.put(node(1)).unwrap();
        let what = Unreadable {
            segment: ID.into(),
            ..Unreadable::default()
        };
        shelf.put(Part::Unreadable(what)).unwrap();
        assert_eq!(shelf.unreadable[0].0, 1);
        assert_eq!(shelf.close().unwrap(), None);
        assert_eq!(names(dir.path()), [""; 0]);
    }

    #[test]
    fn whoever_looks_sees_what_is_behind() {
        let of = |node_id, confirmed_ms| pb::record_pipeline::OfNode {
            node_id,
            confirmed_ms,
        };
        let mut now = pb::RecordPipeline {
            on: true,
            number: 2,
            last_ms: 5000,
            last_by: "CN=r".into(),
            nodes: vec![of(1, 4000), of(2, 0)],
            from_ms: 1000,
            events_confirmed: 3,
            events_last: 9,
        };
        let text = pipeline_shown(&now, false);
        for wanted in [
            "on\n",
            "events of the tenant itself: confirmed to #3 of #9",
            "confirmed last at 1970-01-01T00:00:05.000Z by \"CN=r\"",
            "node 1: confirmed to 1970-01-01T00:00:04.000Z",
            "node 2: nothing yet",
            "before 1970-01-01T00:00:01.000Z had been removed already",
        ] {
            assert!(text.contains(wanted), "{wanted}: {text}");
        }
        let json: serde_json::Value = serde_json::from_str(&pipeline_shown(&now, true)).unwrap();
        assert!(json["nodes"][1]["confirmed_to"].is_null());
        now.on = false;
        assert!(pipeline_shown(&now, false).starts_with("off"));
        let waiting = pb::list_waiting_records_response::Waiting {
            tenant_id: Some(pb::OrgId { value: ID.into() }),
            bytes: 7,
            since_ms: 1000,
        };
        let all = pb::ListWaitingRecordsResponse {
            waiting: vec![waiting],
        };
        let text = waiting_shown(&all, false);
        assert_eq!(
            text,
            format!("{ID}: 7 bytes since 1970-01-01T00:00:01.000Z\n")
        );
    }
}
