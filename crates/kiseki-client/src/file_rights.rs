//! `kiseki-client rights`: the rights list, owner and group of a file or a directory
//! (ADR-059 D5), by its path in the bucket and without a mount.

use std::collections::{BTreeMap, HashMap, HashSet};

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

/// A path as directories lead to it: one slash between two names, and none around them.
fn in_plain_form(path: &str) -> String {
    let names: Vec<_> = path.split('/').filter(|name| !name.is_empty()).collect();
    names.join("/")
}

/// What became of an `apply`.
#[derive(Default)]
struct Applied {
    changed: usize,
    same: usize,
    failed: Vec<String>,
    /// Those that were gone through. `None`: it could not be changed, or not be read.
    directories: HashMap<String, Option<np::Node>>,
    /// The files that directories showed.
    files: HashSet<String>,
}

impl Applied {
    /// Count one, and say whether it has its list.
    fn note(&mut self, one: Result<bool, String>) -> bool {
        match one {
            Ok(true) => self.changed += 1,
            Ok(false) => self.same += 1,
            Err(e) => {
                self.failed.push(e);
                return false;
            }
        }
        true
    }

    fn told(self) -> Result<String, String> {
        let (changed, same) = (self.changed, self.same);
        let done = format!("{changed} changed, {same} had it already\n");
        if self.failed.is_empty() {
            return Ok(done);
        }
        let n = self.failed.len();
        Err(format!(
            "{}\n{n} not changed, nor what is below them; {done}",
            self.failed.join("\n")
        ))
    }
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

    /// What is at `path`: an object with exactly this name, or what the directories in it
    /// lead to.
    async fn at(&self, path: &str) -> Result<np::Node, String> {
        let way = in_plain_form(path);
        if way != path {
            match self.look(None, path).await {
                Err(libc::ENOENT) => {}
                found => return found.map_err(|e| why(path, e)),
            }
        }
        let mut node = np::Node {
            kind: np::NodeKind::Root.into(),
            id: Vec::new(),
        };
        for name in way.split('/').filter(|name| !name.is_empty()) {
            node = match self.look(Some(node), name).await {
                Ok(found) => found,
                // Over S3 nobody makes the directories in an object's name, and what is
                // between two slashes need not be a file's name.
                Err(libc::ENOENT | libc::ENOTDIR | libc::ENAMETOOLONG | libc::EINVAL) => {
                    return self.look(None, &way).await.map_err(|e| why(path, e));
                }
                Err(e) => return Err(why(path, e)),
            };
        }
        Ok(node)
    }

    /// What has the name `name` in `parent`, or without one the whole name `name`.
    async fn look(&self, parent: Option<np::Node>, name: &str) -> Result<np::Node, i32> {
        let (control, namespace_id) = self.remote.header();
        let request = np::PathLookupRequest {
            control,
            namespace_id,
            parent,
            name: name.to_owned(),
        };
        let (found, _): (np::PathLookupResponse, _) =
            self.remote.ask("path_lookup", &request, &[]).await?;
        found.attr.and_then(|attr| attr.node).ok_or(libc::EIO)
    }

    /// Every file whose name begins with `prefix`, in directories or not.
    async fn files(&self, prefix: &str) -> Result<Vec<(String, np::Node)>, i32> {
        let (mut files, mut continuation) = (Vec::new(), Vec::new());
        loop {
            let (control, namespace_id) = self.remote.header();
            let request = np::ListObjectsRequest {
                control,
                namespace_id,
                prefix: prefix.to_owned(),
                continuation,
                ..Default::default()
            };
            let (part, _): (np::ListObjectsResponse, _) =
                self.remote.ask("list_objects", &request, &[]).await?;
            files.extend(part.objects.into_iter().map(|object| {
                let node = np::Node {
                    kind: np::NodeKind::File.into(),
                    id: object.file,
                };
                (object.name, node)
            }));
            continuation = part.continuation;
            if continuation.is_empty() {
                return Ok(files);
            }
        }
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
        let top_path = in_plain_form(path);
        let below = if top_path.is_empty() {
            String::new()
        } else {
            format!("{top_path}/")
        };
        let mut done = Applied::default();
        let mut open = vec![(top_path, top.clone())];
        while let Some((path, node)) = open.pop() {
            let found = async {
                // As it is by now: this can take long, and somebody may have shut it.
                let above = self.list(&path, &node).await?.list;
                let inside = self.names(&node).await;
                Ok::<_, String>((above, inside.map_err(|e| why(&path, e))?))
            };
            let (above, inside) = match found.await {
                Ok(found) => found,
                Err(e) => {
                    done.failed.push(e);
                    done.directories.insert(path, None);
                    continue;
                }
            };
            done.directories.insert(path.clone(), Some(node));
            for (name, node) in inside {
                let path = if path.is_empty() {
                    name
                } else {
                    format!("{path}/{name}")
                };
                let changed = done.note(self.inherit(&path, &node, &above).await);
                if !directory(&node) {
                    done.files.insert(path);
                } else if changed {
                    open.push((path, node));
                } else {
                    done.directories.insert(path, None);
                }
            }
        }
        self.apply_to_objects(&below, &mut done).await;
        done.told()
    }

    /// An object that came over S3 can have directories in its name that nobody made: no
    /// directory shows it. It inherits from the nearest one that there is.
    async fn apply_to_objects(&self, below: &str, done: &mut Applied) {
        let named = match self.files(below).await {
            Ok(named) => named,
            Err(e) => {
                let what = format!("{below}: what is below directories that nobody made");
                done.failed.push(why(&what, e));
                return;
            }
        };
        let mut by_directory = BTreeMap::<_, Vec<_>>::new();
        for (path, node) in named {
            if done.files.contains(&path) {
                continue;
            }
            let nearest = {
                let above = path.rmatch_indices('/').map(|(at, _)| &path[..at]);
                let mut above = above.chain([""]);
                let nearest = above.find(|dir| done.directories.contains_key(*dir));
                nearest.map_or_else(String::new, str::to_owned)
            };
            by_directory.entry(nearest).or_default().push((path, node));
        }
        for (directory, objects) in by_directory {
            // Of what is below one that could not be changed, that is said already.
            let Some(Some(node)) = done.directories.get(&directory) else {
                continue;
            };
            let above = match self.list(&directory, node).await {
                Ok(found) => found.list,
                Err(e) => {
                    done.failed.push(e);
                    continue;
                }
            };
            for (path, node) in objects {
                done.note(self.inherit(&path, &node, &above).await);
            }
        }
    }

    /// Give `node` what its owner would get in a directory with the list `above`, and say
    /// whether it had another one.
    async fn inherit(&self, path: &str, node: &np::Node, above: &[Entry]) -> Result<bool, String> {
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
                return Ok(false);
            }
            let to = np::FileRightsList {
                list: Some(told_list(list)),
                replaces: found.change,
            };
            match self.sent(node, To::List(to)).await {
                Ok(Some(_)) => return Ok(true),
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
