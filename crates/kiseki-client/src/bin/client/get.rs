//! `kiseki-client get`: one object into a file or to the output, without a mount.

use std::io::Write;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use kiseki_client::object_reader::{By, ObjectReader};
use kiseki_client::sealed_link::Fetcher;
use kiseki_client::tls_files::TlsFiles;
use kiseki_common::ids::NamespaceId;

use super::Cluster;

struct Get {
    cluster: Cluster,
    bucket: String,
    name: String,
    file: Option<PathBuf>,
    opens_here: bool,
    /// The content comes over the nodes' sealed links.
    by_link: bool,
}

impl Get {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut cluster = Cluster::of_the_environment();
        let (mut words, mut opens_here, mut by_link) = (Vec::new(), false, false);
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg == "--decrypt-here" {
                opens_here = true;
            } else if arg == "--sealed-link" {
                by_link = true;
            } else if arg.starts_with("--") {
                let value = args.next().ok_or_else(|| format!("{arg} takes a value"))?;
                if !cluster.takes(arg, value) {
                    return Err(format!("unknown option {arg}"));
                }
            } else {
                words.push(arg);
            }
        }
        if by_link && !opens_here {
            return Err(
                "--sealed-link needs --decrypt-here: only sealed content goes over it".into(),
            );
        }
        let (object, file) = match words[..] {
            [object] => (object, None),
            [object, file] => (object, Some(PathBuf::from(file))),
            _ => return Err("takes BUCKET/NAME, and a file to write it to".into()),
        };
        let named = object.split_once('/');
        let named = named.filter(|(bucket, name)| !bucket.is_empty() && !name.is_empty());
        let (bucket, name) = named.ok_or_else(|| format!("{object} is not BUCKET/NAME"))?;
        Ok(Self {
            cluster,
            bucket: bucket.to_owned(),
            name: name.to_owned(),
            file,
            opens_here,
            by_link,
        })
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let get = Get::parse(args)?;
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let Cluster { ca, cert, key, .. } = &get.cluster;
        let files = TlsFiles::of(ca.clone(), cert.clone(), key.clone())?;
        let (server, tenant) = get.cluster.connected().await?;
        let by = match (get.opens_here, get.by_link) {
            (false, _) => By::Nodes,
            (true, false) => By::Keys,
            (true, true) => {
                let files = files.ok_or("--sealed-link needs --ca, --cert and --key")?;
                By::Link(Fetcher::new(files, tenant).await?)
            }
        };
        // The rule by which the S3 gateway names a bucket.
        let bucket = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, get.bucket.as_bytes());
        let of = (tenant, NamespaceId(bucket));
        let mut object = ObjectReader::new(server, of, &get.name, by);
        let Some(file) = get.file else {
            return all_of(&mut object, &mut std::io::stdout().lock()).await;
        };
        let wrong = |e: std::io::Error| format!("{}: {e}", file.display());
        // A pipe or a device is written to, and not replaced.
        if std::fs::metadata(&file).is_ok_and(|is| !is.is_file()) {
            let mut there = std::fs::File::options().write(true).open(&file);
            return all_of(
                &mut object,
                there.as_mut().map_err(|e| wrong(e.kind().into()))?,
            )
            .await;
        }
        let stopped = super::stopped().map_err(|e| e.to_string())?;
        let mut new = NewFile::beside(&file).map_err(wrong)?;
        tokio::select! {
            read = all_of(&mut object, &mut new.file) => read?,
            () = stopped => return Err("stopped".into()),
        }
        new.takes_its_name().map_err(wrong)
    })
}

async fn all_of<S: kiseki_client::object_reader::Answers>(
    object: &mut ObjectReader<S>,
    to: &mut impl Write,
) -> Result<(), String> {
    while let Some(part) = object.next().await? {
        for piece in part {
            to.write_all(&piece).map_err(|e| e.to_string())?;
        }
    }
    to.flush().map_err(|e| e.to_string())
}

/// Written under another name until all of it is there. Dropped before that, it is gone.
struct NewFile {
    file: std::fs::File,
    at: PathBuf,
    name: Option<PathBuf>,
}

impl NewFile {
    fn beside(name: &Path) -> std::io::Result<Self> {
        // What a link leads to is replaced, and the link stays.
        let name = name.canonicalize().unwrap_or_else(|_| name.to_owned());
        let last = name.file_name();
        let mut last = last.ok_or(std::io::ErrorKind::InvalidInput)?.to_owned();
        last.push(format!(".{}.part", uuid::Uuid::new_v4().simple()));
        let at = name.with_file_name(last);
        let mut options = std::fs::File::options();
        options.write(true).create_new(true);
        if name.exists() {
            options.mode(0o600);
        }
        Ok(Self {
            file: options.open(&at)?,
            at,
            name: Some(name),
        })
    }

    /// Who may not read the old file may not read the new one, at no time.
    fn is_as(&self, old: &std::fs::Metadata) -> std::io::Result<()> {
        let mut mode = old.permissions().mode() & 0o777;
        if std::os::unix::fs::fchown(&self.file, None, Some(old.gid())).is_err() {
            mode &= 0o707;
        }
        self.file
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
        // Only root gives a file to somebody else.
        let _ = std::os::unix::fs::fchown(&self.file, Some(old.uid()), None);
        Ok(())
    }

    fn takes_its_name(mut self) -> std::io::Result<()> {
        if let Some(Ok(old)) = self.name.as_ref().map(std::fs::metadata) {
            self.is_as(&old)?;
        }
        self.file.sync_all()?;
        let Some(name) = self.name.take() else {
            return Ok(());
        };
        let moved = std::fs::rename(&self.at, &name);
        if moved.is_err() {
            self.name = Some(name);
        }
        moved
    }
}

impl Drop for NewFile {
    fn drop(&mut self) {
        if self.name.is_some() {
            let _ = std::fs::remove_file(&self.at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Result<Get, String> {
        let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
        Get::parse(&args)
    }

    #[test]
    fn a_line_names_an_object_and_may_name_a_file() {
        let get = parsed("b/a/c f --decrypt-here --endpoint kiseki://h:1").unwrap();
        assert_eq!((get.bucket.as_str(), get.name.as_str()), ("b", "a/c"));
        assert_eq!(get.file.as_deref(), Some(Path::new("f")));
        assert!(get.opens_here && !get.by_link);
        let get = parsed("b/a --sealed-link --decrypt-here").unwrap();
        assert!(get.opens_here && get.by_link);
        let get = parsed("b/a").unwrap();
        assert!(get.file.is_none() && !get.opens_here);
        for wrong in [
            "",
            "b",
            "b/",
            "/a",
            "b/a f g",
            "b/a --sideways x",
            "b/a --sealed-link",
            "b/a --ca",
        ] {
            assert!(parsed(wrong).is_err(), "{wrong}");
        }
    }

    /// ADR-042 §10.1, B7.
    #[test]
    fn a_file_is_there_whole_or_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let (file, link) = (dir.path().join("f"), dir.path().join("l"));
        std::fs::write(&file, "old").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let is = |file: &std::fs::File| {
            let is = file.metadata().unwrap();
            (is.mode() & 0o777, is.gid())
        };
        // One of the groups of this process that new files do not get, if it has any.
        let me = std::fs::read_to_string("/proc/self/status").unwrap();
        let groups = me.lines().find_map(|line| line.strip_prefix("Groups:"));
        let usual = std::fs::metadata(&file).unwrap().gid();
        let mut groups = groups
            .unwrap()
            .split_whitespace()
            .map(|g| g.parse().unwrap());
        let group = groups.find(|group| *group != usual).unwrap_or(usual);
        std::os::unix::fs::chown(&file, None, Some(group)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let there = || std::fs::read_dir(dir.path()).unwrap().count();

        let mut new = NewFile::beside(&link).unwrap();
        new.file.write_all(b"ne").unwrap();
        assert_eq!(
            (there(), std::fs::read(&file).unwrap()),
            (3, b"old".to_vec())
        );
        drop(new);
        assert_eq!(
            (there(), std::fs::read(&file).unwrap()),
            (2, b"old".to_vec())
        );

        let mut new = NewFile::beside(&link).unwrap();
        new.file.write_all(b"new").unwrap();
        assert_eq!(is(&new.file).0, 0o600);
        new.takes_its_name().unwrap();
        assert_eq!(
            (there(), std::fs::read(&file).unwrap()),
            (2, b"new".to_vec())
        );
        assert!(link.is_symlink());
        assert_eq!(is(&std::fs::File::open(&file).unwrap()), (0o640, group));
    }
}
