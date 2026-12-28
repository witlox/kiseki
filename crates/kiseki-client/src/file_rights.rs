//! `kiseki-client rights`: the rights list, owner and group of a file or a directory
//! (ADR-059 D5), by its path in the bucket and without a mount.

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::rights::view::{group, mode, owner};
use kiseki_common::rights::{entry_fault, made_by, Entry, Identity, Right, Who};
use kiseki_control::grpc::rights::{asked_list, told_list};
use kiseki_control::rights_text::{
    block, bucket_list, escaped, is_hidden, lines, named, note_of_groups, read,
};
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;
use np::set_file_rights_request::To;

use crate::posix::{PosixServer, Remote};

/// How often a thing is looked at again whose list somebody else changes at the same time.
const TRIES: usize = 5;

/// What to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Print the list, the mode, the owner and the group.
    Show,
    /// Put the list that this text has in its place.
    Set(String),
    /// Give everything below a directory the list that it would have if its owner made it
    /// there now.
    Apply,
    /// Another owner, `identity:ISSUER#SUBJECT`.
    Owner(String),
    /// Another group, `group:ISSUER#NAME`.
    Group(String),
}

/// A bucket, as one identity has it.
pub struct FileRights {
    remote: Remote,
}

struct Found {
    list: Vec<Entry>,
    change: String,
}

fn directory(node: &np::Node) -> bool {
    matches!(node.kind(), np::NodeKind::Directory | np::NodeKind::Root)
}

/// A path without anything that a terminal would obey.
fn plain(path: &str) -> String {
    let one = |c: char| {
        if is_hidden(c) {
            escaped(c.encode_utf8(&mut [0; 4]))
        } else {
            c.into()
        }
    };
    path.chars().map(one).collect()
}

/// What an errno says, for somebody at a terminal.
fn why(path: &str, errno: i32) -> String {
    let path = plain(path);
    match errno {
        libc::EACCES => format!("{path}: permission denied"),
        libc::ENOENT => format!("{path}: no such file or directory"),
        libc::EOPNOTSUPP => format!(
            "{path}: not supported here. The rights of a whole bucket are changed with \
             `kiseki-admin rights set`, and a server of one node keeps none"
        ),
        other => format!("{path}: {}", std::io::Error::from_raw_os_error(other)),
    }
}

fn who(kind: &str, text: &str) -> Result<pb::NamedByIssuer, String> {
    let name = text.strip_prefix(kind).and_then(|t| t.strip_prefix(':'));
    name.and_then(named).ok_or_else(|| {
        format!("{text}: takes {kind}:ISSUER#NAME, with %20 for a space and %25 for %")
    })
}

impl FileRights {
    /// The bucket `namespace` of `tenant` on `server`.
    pub fn new(server: impl PosixServer, tenant: OrgId, namespace: NamespaceId) -> Self {
        let server = std::sync::Arc::new(server);
        Self {
            remote: Remote {
                server,
                tenant,
                namespace,
            },
        }
    }

    /// Do `step` with what is at `path`, and say what became of it.
    ///
    /// # Errors
    /// Why not, for a person to read.
    pub async fn run(&self, step: &Step, path: &str) -> Result<String, String> {
        let node = self.at(path).await?;
        match step {
            Step::Show => self.show(path, &node).await,
            Step::Set(text) => {
                let (list, replaces) = bucket_list(read(text)?)?;
                // Here it can be told which entry is wrong, and why.
                let checked = asked_list(Some(list.clone()), entry_fault);
                let checked = checked.map_err(|e| e.message().to_owned())?;
                let changes =
                    |e: &Entry| e.allow && e.applies_to.itself && e.rights.has(Right::ChangeRights);
                let changeable = checked.iter().any(changes);
                let list = np::FileRightsList {
                    list: Some(list),
                    replaces,
                };
                let mut notes = note_of_groups(list.list.as_ref());
                if !notes.is_empty() {
                    notes.insert_str(0, "// ");
                }
                self.change(path, &node, To::List(list)).await?;
                if !changeable {
                    notes += "// nobody but the tenant's admin can change this list now\n";
                }
                Ok(notes)
            }
            Step::Owner(new) => {
                let new = To::Owner(who("identity", new)?);
                self.change(path, &node, new).await.map(|()| String::new())
            }
            Step::Group(new) => {
                let new = To::Group(who("group", new)?);
                self.change(path, &node, new).await.map(|()| String::new())
            }
            Step::Apply => self.apply(path, &node).await,
        }
    }

    async fn at(&self, path: &str) -> Result<np::Node, String> {
        let mut node = np::Node {
            kind: np::NodeKind::Root.into(),
            id: Vec::new(),
        };
        for name in path.split('/').filter(|name| !name.is_empty()) {
            let (control, namespace_id) = self.remote.header();
            let request = np::PathLookupRequest {
                control,
                namespace_id,
                parent: Some(node),
                name: name.to_owned(),
            };
            let found = self.remote.ask("path_lookup", &request, &[]).await;
            let (found, _): (np::PathLookupResponse, _) = found.map_err(|e| why(path, e))?;
            let there = found.attr.and_then(|attr| attr.node);
            node = there.ok_or_else(|| why(path, libc::EIO))?;
        }
        Ok(node)
    }

    async fn list(&self, path: &str, node: &np::Node) -> Result<Found, String> {
        let (control, namespace_id) = self.remote.header();
        let request = np::GetFileRightsRequest {
            control,
            namespace_id,
            node: Some(node.clone()),
        };
        let told = self.remote.ask("get_file_rights", &request, &[]).await;
        let (told, _): (np::GetFileRightsResponse, _) = told.map_err(|e| why(path, e))?;
        // A list in which this version does not know something is not shown, nor used.
        let list = asked_list(told.list, |_| None);
        Ok(Found {
            list: list.map_err(|e| format!("{}: {}", plain(path), e.message()))?,
            change: told.change,
        })
    }

    async fn show(&self, path: &str, node: &np::Node) -> Result<String, String> {
        let Found { list, change } = self.list(path, node).await?;
        let whose = |what: &str, who: Option<&Who>| {
            let is = match who {
                // As in an entry: a name can have a line end or worse in it.
                Some(Who::Identity { issuer, subject }) => {
                    format!("{} of {}", escaped(subject), escaped(issuer))
                }
                Some(Who::Group { issuer, name }) => {
                    format!("{} of {}", escaped(name), escaped(issuer))
                }
                _ => "nobody".to_owned(),
            };
            format!("// {what} {is}\n")
        };
        let mode = mode(&list, directory(node));
        let (owner, group) = (whose("owner", owner(&list)), whose("group", group(&list)));
        let entries = block(&lines(Some(&told_list(list)))?);
        let change = if change.is_empty() {
            String::new()
        } else {
            format!("change {change}\n")
        };
        Ok(format!(
            "// mode {mode:04o}\n{owner}{group}{change}{entries}"
        ))
    }

    /// Send a change. If nobody answers in the end, it may have been made.
    async fn change(&self, path: &str, node: &np::Node, to: To) -> Result<(), String> {
        match self.sent(node, to).await {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(format!(
                "{}: no answer. It may have been changed: look with `rights show`",
                plain(path)
            )),
            Err(libc::ESTALE) => Err(format!(
                "{}: somebody else has changed it since. Look at it again with `rights show`",
                plain(path)
            )),
            Err(e) => Err(why(path, e)),
        }
    }

    async fn sent(
        &self,
        node: &np::Node,
        to: To,
    ) -> Result<Option<np::SetFileRightsResponse>, i32> {
        let (control, namespace_id) = self.remote.header();
        let request = np::SetFileRightsRequest {
            control,
            namespace_id,
            node: Some(node.clone()),
            to: Some(to),
        };
        self.remote
            .ask_until_known("set_file_rights", &request)
            .await
    }

    /// Directories before what is in them, which inherits from what they have by then.
    async fn apply(&self, path: &str, top: &np::Node) -> Result<String, String> {
        if !directory(top) {
            return Err(format!("{}: not a directory", plain(path)));
        }
        let above = self.list(path, top).await?.list;
        let top_path = path.trim_matches('/').to_owned();
        let mut open = vec![(top_path, top.clone(), above)];
        let (mut changed, mut same, mut failed) = (0_usize, 0_usize, Vec::new());
        while let Some((path, node, above)) = open.pop() {
            let inside = match self.names(&node).await {
                Ok(inside) => inside,
                Err(e) => {
                    failed.push(why(&path, e));
                    continue;
                }
            };
            for (name, node) in inside {
                let path = if path.is_empty() {
                    name
                } else {
                    format!("{path}/{name}")
                };
                match self.inherit(&path, &node, &above).await {
                    Ok((list, new)) => {
                        *(if new { &mut changed } else { &mut same }) += 1;
                        if directory(&node) {
                            open.push((path, node, list));
                        }
                    }
                    Err(e) => failed.push(e),
                }
            }
        }
        let done = format!("{changed} changed, {same} had it already\n");
        if failed.is_empty() {
            return Ok(done);
        }
        let n = failed.len();
        Err(format!(
            "{}\n{n} not changed, nor what is below them; {done}",
            failed.join("\n")
        ))
    }

    /// Give `node` what its owner would get in a directory with the list `above`: the list,
    /// and whether it had another one.
    async fn inherit(
        &self,
        path: &str,
        node: &np::Node,
        above: &[Entry],
    ) -> Result<(Vec<Entry>, bool), String> {
        for _ in 0..TRIES {
            let found = self.list(path, node).await?;
            let maker = match owner(&found.list) {
                Some(Who::Identity { issuer, subject }) => Some(Identity {
                    issuer: issuer.clone(),
                    subject: subject.clone(),
                    groups: Vec::new().into(),
                }),
                _ => None,
            };
            let list = made_by(maker.as_ref(), above, directory(node));
            if list == found.list {
                return Ok((list, false));
            }
            let to = np::FileRightsList {
                list: Some(told_list(list.clone())),
                replaces: found.change,
            };
            match self.sent(node, To::List(to)).await {
                Ok(Some(_)) => return Ok((list, true)),
                // The next look says what became of it.
                Ok(None) | Err(libc::ESTALE) => {}
                Err(e) => return Err(why(path, e)),
            }
        }
        Err(format!("{}: somebody else keeps changing it", plain(path)))
    }

    /// What is in a directory.
    async fn names(&self, node: &np::Node) -> Result<Vec<(String, np::Node)>, i32> {
        let mut names = Vec::new();
        let mut after = String::new();
        loop {
            let (control, namespace_id) = self.remote.header();
            let request = np::ReadDirRequest {
                control,
                namespace_id,
                node: Some(node.clone()),
                after: after.clone(),
            };
            let (part, _): (np::ReadDirResponse, _) =
                self.remote.ask("read_dir", &request, &[]).await?;
            let more = part.more && !part.entries.is_empty();
            if let Some(last) = part.entries.last() {
                after.clone_from(&last.name);
            }
            let entries = part.entries.into_iter();
            names.extend(entries.filter_map(|entry| Some((entry.name, entry.node?))));
            if !more {
                return Ok(names);
            }
        }
    }
}
