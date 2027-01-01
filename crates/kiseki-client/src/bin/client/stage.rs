//! `kiseki-client stage`: fetches a dataset before a job, for the mount of the job
//! (ADR-031 §12 K10).

use std::io::{BufRead as _, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kiseki_client::disk_cache::{CacheOptions, Ended, Source, Stager};
use kiseki_client::pool::{ask, pools, Asks, Dataset, Says};
use kiseki_common::ids::NamespaceId;

use super::{bytes_of, format_bytes, Cluster};

/// The program that `--daemon` starts gets this in its place.
const IN_BACKGROUND: &str = "--in-background";

enum What {
    Fetch,
    Ask(Asks),
}

struct Stage {
    what: What,
    cluster: Cluster,
    bucket: String,
    dir: PathBuf,
    paths: Vec<String>,
    max_bytes: Option<u64>,
    timeout: Option<Duration>,
    pool: Option<String>,
    is_daemon: bool,
    in_background: bool,
}

impl Stage {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut dir = None;
        let mut asks = None;
        let mut this = Self {
            what: What::Fetch,
            cluster: Cluster::of_the_environment(),
            bucket: "default".to_owned(),
            dir: PathBuf::new(),
            paths: Vec::new(),
            max_bytes: None,
            timeout: None,
            pool: None,
            is_daemon: false,
            in_background: false,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or_else(|| format!("{arg} takes a value"));
            let ask = match arg.as_str() {
                "--status" => Asks::Status,
                "--release-all" => Asks::ReleaseAll,
                "--refresh" => Asks::Refresh,
                "--release" => Asks::Release(value()?.clone()),
                "--daemon" => {
                    this.is_daemon = true;
                    continue;
                }
                IN_BACKGROUND => {
                    this.in_background = true;
                    continue;
                }
                "--cache-dir" => {
                    dir = Some(PathBuf::from(value()?));
                    continue;
                }
                option => {
                    let value = value()?;
                    if !this.takes(option, value)? {
                        return Err(format!("stage does not know {option}"));
                    }
                    continue;
                }
            };
            if asks.replace(ask).is_some() {
                return Err("one of --status, --refresh, --release and --release-all".to_owned());
            }
        }
        // Whoever starts it may go to another directory.
        let dir = dir.ok_or("--cache-dir is missing")?;
        this.dir = std::path::absolute(dir).map_err(|e| e.to_string())?;
        this.cluster.anywhere().map_err(|e| e.to_string())?;
        match (asks, this.paths.is_empty()) {
            (Some(asks), true) => this.what = What::Ask(asks),
            (None, false) => {}
            _ => {
                return Err("--dataset, or one of --status, --refresh, --release and \
                            --release-all"
                    .to_owned())
            }
        }
        Ok(this)
    }

    /// Whether `option` is one with a value that says what to fetch, and from where.
    fn takes(&mut self, option: &str, value: &str) -> Result<bool, String> {
        let wrong = || format!("{option} does not take {value}");
        match option {
            "--dataset" => self.paths.push(value.to_owned()),
            "--cache-max" => self.max_bytes = Some(bytes_of(value).ok_or_else(wrong)?),
            "--timeout" => {
                let seconds = value.parse().map_err(|_| wrong())?;
                self.timeout = Some(Duration::from_secs(seconds));
            }
            "--pool" => self.pool = Some(value.to_owned()),
            "--namespace" => value.clone_into(&mut self.bucket),
            _ => return Ok(self.cluster.takes(option, value)),
        }
        Ok(true)
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let stage = Stage::parse(args)?;
    match stage.what {
        What::Ask(asks) => {
            let told = ask_all(&stage.dir, stage.pool.as_deref(), &asks)?;
            print!("{told}");
            Ok(())
        }
        What::Fetch if stage.is_daemon => in_background(args),
        What::Fetch => fetch(stage),
    }
}

/// Starts this program again, apart from who called it, and waits until all is staged.
fn in_background(args: &[String]) -> Result<(), String> {
    let own = std::env::current_exe().map_err(|e| e.to_string())?;
    let args = args.iter().map(|arg| match arg.as_str() {
        "--daemon" => IN_BACKGROUND,
        arg => arg,
    });
    keeps_to_itself();
    let mut child = std::process::Command::new(own)
        .arg("stage")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut id = String::new();
    if let Some(told) = child.stdout.take() {
        let _ = std::io::BufReader::new(told).read_line(&mut id);
    }
    if id.is_empty() {
        // It has said why.
        let _ = child.wait();
        std::process::exit(1);
    }
    print!("{id}");
    Ok(())
}

/// What is open here stays here: a lock that a script has is not held by what it started.
#[allow(unsafe_code)]
fn keeps_to_itself() {
    let (first, last) = (3, libc::c_uint::MAX);
    let when_it_starts = libc::c_int::try_from(libc::CLOSE_RANGE_CLOEXEC).unwrap_or(0);
    // SAFETY: this closes nothing. It marks what is open to be closed in a program that is started.
    if unsafe { libc::close_range(first, last, when_it_starts) } != 0 {
        let e = std::io::Error::last_os_error();
        tracing::warn!(error = %e, "the program in the background has all files open that this one has");
    }
}

fn fetch(stage: Stage) -> Result<(), String> {
    if stage.in_background {
        // So that nothing that is sent to the caller's terminal or group ends it, and the caller's
        // directory can go.
        rustix::process::setsid().map_err(|e| e.to_string())?;
        std::env::set_current_dir("/").map_err(|e| e.to_string())?;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .thread_name("kiseki-stage")
        .build()
        .map_err(|e| e.to_string())?;
    // Somebody's refresh may wait in it when the program ends.
    let rt = std::mem::ManuallyDrop::new(rt);
    let (server, tenant) = rt.block_on(stage.cluster.connected_by(4))?;
    let source = Source {
        server: Arc::new(server),
        tenant,
        // The rule by which the S3 gateway names a bucket.
        namespace: NamespaceId(uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_DNS,
            stage.bucket.as_bytes(),
        )),
    };
    let options = CacheOptions {
        dir: stage.dir,
        mode: None,
        max_bytes: stage.max_bytes,
        pool: None,
    };
    // Before anything is staged: a signal has it all removed.
    let mut stop = {
        let _in = rt.enter();
        Box::pin(stopped().map_err(|e| e.to_string())?)
    };
    let gives_up = async {
        tokio::select! {
            () = &mut stop => {}
            () = nobody_waits(), if stage.in_background => {}
        }
    };
    let (paths, timeout) = (&stage.paths, stage.timeout);
    let stager = Stager::stage(rt.handle(), source, options, paths, timeout, gives_up)?;
    // It may be gone, and the program goes on.
    let _ = write!(std::io::stderr(), "{}", table("", &stager.staged()));
    let told = stager.id().ok_or("the cache was dropped").and_then(|id| {
        let mut out = std::io::stdout();
        let told = writeln!(out, "{id}").and_then(|()| out.flush());
        told.map_err(|_| "nobody waits for the pool's id any more")
    });
    if let Err(why) = told {
        let _ = stager.attend(std::future::ready(()));
        return Err(why.to_owned());
    }
    if stage.in_background {
        // The caller waits until nobody has its output open.
        let nowhere = std::fs::File::options().write(true).open("/dev/null");
        let nowhere = nowhere.map_err(|e| e.to_string())?;
        let quiet = rustix::stdio::dup2_stdout(&nowhere);
        quiet
            .and_then(|()| rustix::stdio::dup2_stderr(&nowhere))
            .map_err(|e| e.to_string())?;
    }
    match stager.attend(stop) {
        Some(Ended::Dropped) => Err(
            "the cache was dropped: the tenant's key is gone or was not \
                                     confirmed, or it may not be kept any more"
                .to_owned(),
        ),
        Some(Ended::HandedOver | Ended::Released) | None => Ok(()),
    }
}

/// Done when nobody has the other end of the output any more.
async fn nobody_waits() {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let out = std::io::stdout();
        let mut out = [PollFd::new(&out, PollFlags::empty())];
        let _ = poll(&mut out, Some(&now));
        if out[0].revents().contains(PollFlags::ERR) {
            return;
        }
    }
}

/// Done with the first signal that asks a program to end.
fn stopped() -> std::io::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
            _ = hup.recv() => {}
        }
    })
}

/// Asks who has the pool, or without one all pools of this user.
fn ask_all(dir: &Path, pool: Option<&str>, asks: &Asks) -> Result<String, String> {
    let of = |e: std::io::Error| format!("{}: {e}", dir.display());
    let ids = match pool {
        Some(id) => vec![id.to_owned()],
        None => pools(dir).map_err(of)?,
    };
    if ids.is_empty() {
        return Err(format!("nothing is staged in {}", dir.display()));
    }
    let (mut told, mut wrong, mut others) = (String::new(), Vec::new(), Vec::new());
    let mut is_any = false;
    for id in ids {
        match ask(dir, &id, asks) {
            Ok((Says::Staged(sets), _)) => {
                is_any = true;
                told += &table(&format!("{id}  "), &sets);
            }
            Ok((Says::NoSuch, _)) => {
                others.push(format!("{id}: nothing was staged with this path"));
            }
            Ok((Says::Refused(why), _)) => wrong.push(format!("{id}: {why}")),
            Ok((Says::HandedOver(..), _)) => wrong.push(format!("{id}: an unknown answer")),
            // Its program was killed, or has just ended.
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
                others.push(format!("{id}: no program has it any more"));
            }
            Err(e) => wrong.push(format!("{id}: {e}")),
        }
    }
    // They say nothing against the one that was meant.
    if !is_any {
        wrong.append(&mut others);
    }
    if wrong.is_empty() {
        return Ok(told);
    }
    print!("{told}");
    Err(wrong.join("\n"))
}

fn table(before: &str, sets: &[Dataset]) -> String {
    let line = |set: &Dataset| {
        let (files, bytes) = (set.files.len(), format_bytes(set.bytes));
        format!("{before}{}  {files} files  {bytes}\n", plain(&set.path))
    };
    sets.iter().map(line).collect()
}

/// A name can hold what a terminal would obey.
fn plain(path: &str) -> String {
    path.chars().flat_map(char::escape_debug).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_client::pool::{answer, question};

    fn parsed(line: &str) -> Result<Stage, String> {
        let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
        Stage::parse(&args)
    }

    #[test]
    fn a_line_says_what_to_fetch_or_what_to_ask() {
        let stage = parsed(
            "--dataset /a --dataset /b --cache-dir c --cache-max 2GiB --timeout 5 --daemon \
             --namespace n --endpoint kiseki://h:1",
        );
        let stage = stage.unwrap();
        assert!(matches!(stage.what, What::Fetch));
        assert_eq!(stage.paths, ["/a", "/b"]);
        assert!(stage.dir.is_absolute() && stage.dir.ends_with("c"));
        assert_eq!(stage.max_bytes, Some(2 << 30));
        assert_eq!(stage.timeout, Some(Duration::from_secs(5)));
        assert!(stage.is_daemon && !stage.in_background);
        assert_eq!(stage.bucket, "n");

        let asks = |line: &str| match parsed(line).unwrap().what {
            What::Ask(asks) => format!("{asks:?}"),
            What::Fetch => panic!("{line}"),
        };
        assert_eq!(asks("--cache-dir /c --status"), "Status");
        assert_eq!(asks("--cache-dir /c --release /a"), "Release(\"/a\")");
        assert_eq!(asks("--cache-dir /c --release-all --pool x"), "ReleaseAll");
        assert_eq!(asks("--cache-dir /c --refresh"), "Refresh");
        for wrong in [
            "--dataset /a",
            "--cache-dir /c",
            "--cache-dir /c --status --refresh",
            "--cache-dir /c --status --dataset /a",
            "--cache-dir /c --dataset",
            "--cache-dir /c --dataset /a --timeout soon",
            "--cache-dir /c --dataset /a --cache-max much",
            "--cache-dir /c --dataset /a --sideways x",
        ] {
            assert!(parsed(wrong).is_err(), "{wrong}");
        }
    }

    /// Without an id all pools are asked, and one that is not meant is no error.
    #[test]
    fn a_pool_that_was_left_does_not_make_the_others_fail() {
        use std::os::unix::{io::AsRawFd as _, net::UnixListener};
        let dir = tempfile::tempdir().unwrap();
        let door = |id: &str| {
            let pool = dir.path().join(id.repeat(32));
            std::fs::create_dir(&pool).unwrap();
            // The path of a socket has 107 bytes at most.
            let pool = std::fs::File::open(pool).unwrap();
            UnixListener::bind(format!("/proc/self/fd/{}/socket", pool.as_raw_fd())).unwrap()
        };
        drop(door("a"));
        let asks = Asks::Release("/a".to_owned());
        let why = ask_all(dir.path(), None, &asks).unwrap_err();
        assert!(why.contains("no program has it"), "{why}");
        let answers = |door: UnixListener, says: Says| {
            std::thread::spawn(move || {
                let (stream, _) = door.accept().unwrap();
                question(&stream).unwrap();
                answer(&stream, &says, &[]).unwrap();
            });
        };
        let left = || Dataset {
            path: "/b".to_owned(),
            bytes: 1,
            files: Vec::new(),
        };
        answers(door("b"), Says::NoSuch);
        answers(door("c"), Says::Staged(vec![left()]));
        let told = ask_all(dir.path(), None, &asks).unwrap();
        assert!(
            told.starts_with(&"c".repeat(32)) && told.contains("/b"),
            "{told}"
        );
        answers(
            door("d"),
            Says::Refused("a refresh is under way".to_owned()),
        );
        let only = "d".repeat(32);
        let why = ask_all(dir.path(), Some(&only), &asks).unwrap_err();
        assert!(why.contains("under way"), "{why}");
    }

    #[test]
    fn a_name_cannot_speak_to_the_terminal() {
        let set = Dataset {
            path: "/a\u{1b}[2J".to_owned(),
            bytes: 2048,
            files: Vec::new(),
        };
        assert_eq!(table("x  ", &[set]), "x  /a\\u{1b}[2J  0 files  2.0 KiB\n");
    }
}
