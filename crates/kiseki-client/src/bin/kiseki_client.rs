#![allow(clippy::cast_precision_loss)] // format_bytes: display-only f64 cast is fine
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
//! Kiseki client CLI -- staging, cache management, FUSE mount, diagnostics.
//!
//! Usage:
//!   kiseki-client mount --endpoint kiseki://<host>:<port> --mountpoint /mnt/kiseki [--cache-dir /cache] [--cache-mode organic]
//!   kiseki-client mount --in-memory --mountpoint /mnt/kiseki
//!   kiseki-client stage --dataset /training/imagenet --cache-dir /cache --endpoint … --daemon
//!   kiseki-client stage --cache-dir /cache --status | --refresh | --release PATH | --release-all
//!   kiseki-client cache --scrub /cache
//!   kiseki-client version
//!   kiseki-client help

use std::path::PathBuf;

use kiseki_client::client_cache_kernel::{
    CACHE_MODE_BYPASS, CACHE_MODE_ORGANIC, CACHE_MODE_PINNED,
};

#[cfg(all(feature = "fuse", feature = "native"))]
use kiseki_client::disk_cache::CacheOptions;
#[cfg(feature = "native")]
use kiseki_client::native_remote::NativeRemoteGateway;
#[cfg(feature = "native")]
use kiseki_client::tls_files::TlsFiles;
#[cfg(feature = "native")]
use kiseki_client::token_file::TokenFile;
use kiseki_common::ids::OrgId;

#[cfg(feature = "native")]
#[path = "client/get.rs"]
mod get;
#[cfg(all(target_os = "linux", feature = "native"))]
#[path = "client/stage.rs"]
mod stage;

/// I-CC12: nothing that a tenant wrote or read stays in freed memory.
#[global_allocator]
static ALLOC: kiseki_client::overwriting_alloc::Overwriting<std::alloc::System> =
    kiseki_client::overwriting_alloc::Overwriting(std::alloc::System);

/// Evict any stale FUSE mount left over at `mountpoint` from a
/// prior kiseki-client daemon that died without unmounting.
///
/// 2026-05-09 GCP finding (bug #3): when a kiseki-client process is
/// SIGKILL'd, the kernel keeps its FUSE mountpoint registered as a
/// `kiseki on /mnt/X type fuse` entry, but the userspace daemon is
/// gone. Subsequent `stat` calls on that path block in the kernel
/// waiting for the dead daemon. The next mount attempt either fails
/// outright (path already mounted) or succeeds-but-unresponsive
/// (overlapping mounts produce a wedged dentry).
///
/// This runs `fusermount3 -uz <mountpoint>` before every `mount`
/// invocation. `-z` is "lazy unmount" — it detaches immediately
/// even if the mountpoint has pending operations, so a wedged
/// zombie clears in ~ms. If nothing is mounted, fusermount3 exits
/// non-zero with "not a mountpoint" or similar; we ignore that.
///
/// Only once everything else is ready: a wrong option, or a cluster that does
/// not answer, must not take away a mount that works.
///
/// Tested by `tests/fuse_mount_cleanup.rs` against a real path
/// (no FUSE state required — the spawn semantics are what matters).
#[cfg(feature = "fuse")]
fn evict_stale_fuse_mount(mountpoint: &str) {
    let out = std::process::Command::new("fusermount3")
        .args(["-uz", mountpoint])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            tracing::info!(mountpoint, "evicted stale FUSE mount before fresh mount",);
        }
        Ok(o) => {
            // Common case: nothing was mounted. fusermount3 emits
            // "entry for X not found in /etc/mtab" or similar.
            // Logged at debug; not an error.
            let stderr = String::from_utf8_lossy(&o.stderr);
            tracing::debug!(
                mountpoint,
                exit = ?o.status.code(),
                stderr = %stderr.trim(),
                "fusermount3 -uz: no stale mount to evict (expected on first run)",
            );
        }
        Err(e) => {
            // fusermount3 binary missing — print a hint but don't
            // abort. The subsequent mount call will surface the
            // real error if any.
            tracing::warn!(
                mountpoint,
                error = %e,
                "could not run fusermount3 — install fuse3 if FUSE mounts misbehave",
            );
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.len() < 2 {
        print_usage();
        return;
    }

    match args[1].as_str() {
        "mount" => handle_mount(&args[2..]),
        #[cfg(feature = "native")]
        "rights" => match rights(&args[2..]) {
            Ok(told) => print!("{told}"),
            Err(why) => {
                eprintln!("Error: {}", why.trim_end());
                std::process::exit(1);
            }
        },
        #[cfg(feature = "native")]
        "nfs-certificate" => {
            // What a renewal finds wrong with the token's file.
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_writer(std::io::stderr)
                .init();
            if let Err(why) = nfs_certificate(&args[2..]) {
                eprintln!("Error: {why}");
                std::process::exit(1);
            }
        }
        #[cfg(feature = "native")]
        "get" => {
            if let Err(why) = get::run(&args[2..]) {
                eprintln!("Error: {why}");
                std::process::exit(1);
            }
        }
        "stage" => handle_stage(&args[2..]),
        "cache" => handle_cache(&args[2..]),
        "whoami" => handle_whoami(&args[2..]),
        "namespaces" => handle_namespaces(&args[2..]),
        "quota" => handle_quota(&args[2..]),
        "topology" => handle_topology(&args[2..]),
        "bench" => handle_bench(&args[2..]),
        "version" | "--version" | "-V" => {
            println!("kiseki-client {}", env!("CARGO_PKG_VERSION"));
        }
        "--help" | "-h" | "help" => print_usage(),
        _ => {
            eprintln!("Unknown command: {}", args[1]);
            print_usage();
            std::process::exit(1);
        }
    }
}

fn print_usage() {
    println!(
        "\
kiseki-client -- Kiseki storage client CLI

USAGE:
    kiseki-client <COMMAND> [OPTIONS]

COMMANDS:
    mount       Mount a Kiseki filesystem via FUSE
    rights      Show or change who may do what with a file or a directory
    nfs-certificate  Make the certificate with which this machine says over NFS who it is
    get         Read one object into a file or to the output
    stage       Fetch a dataset before a job, for its mount
    cache       Remove what killed mounts left in a cache directory
    whoami      Show authenticated tenant identity (scrapes /cluster/info)
    namespaces  List namespaces this client is authorized for
    quota       Show this tenant's quota usage
    topology    Show the client's local topology cache
    bench       Drive PUT/GET workload against an external cluster
    version     Print version
    help        Print this help

MOUNT OPTIONS:
    --endpoint <url>         Gateway endpoint (required unless --in-memory or --seeds):
                               kiseki://host:9103   ADR-042 native TCP-framed (preferred)
                               http(s)://host:9000  S3 listener (one HTTP RTT per FUSE op)
    --seeds host1,host2,...  Multi-seed dial; takes precedence over --endpoint.
                             First seed that accepts wins. Native (kiseki://) only.
    --ca <file>              The cluster's CA, for a cluster that has TLS;
    --cert <file>            the tenant's certificate, whose tenant is mounted;
    --key <file>             and its key (readable by its owner only). All three,
                             or none: without them the
                             connection is not encrypted (development only).
    --token-file <file>      A token of the tenant's identity provider: the mount
                             is that identity. Without it, it has the rights that
                             the tenant gives anyone. Read again every 10 seconds,
                             so renew it there. Needs --ca, --cert and --key.
    --namespace <name>       Bucket to mount (default: default)
    --mountpoint <path>      Local mount path (required)
    --in-memory              Run against an in-process sandbox (dev only)
    --read-only              Mount RO (default: RW). Use for read-only datasets
                             where accidental writes should fail with EROFS.
    --read-write             Compatibility alias for the default (RW) — kept so
                             existing scripts that opt in explicitly still work.
    --cache-dir <path>       Keep what is read in this directory, sealed, as far as the
                             admins allow it. Without it nothing is kept on a disk.
                             It and all above it must be yours or root's, and
                             nobody else may write there
    --cache-mode <mode>      organic (what is read is kept until there is no room),
                             pinned (only what was staged) or bypass (nothing).
                             Default: organic, if the admins allow it
    --cache-max <bytes>      At most so much, such as 200GiB. The admins may allow less

RIGHTS (without a mount; --endpoint, --ca, --cert, --key, --token-file and
--namespace as for a mount, and PATH as it is in the bucket):
    rights show PATH             The list, the mode, the owner and the group
    rights set PATH FILE         Put the list in FILE (- for the standard input)
                                 in its place. Take it from `show`: it names the
                                 change it was made from, so that nobody's later
                                 one is lost
    rights apply PATH            Give everything below the directory the list that
                                 it would get if its owner made it there now. What
                                 somebody has closed since is opened by that
    rights owner PATH identity:ISSUER#SUBJECT
    rights group PATH group:ISSUER#NAME

NFS-CERTIFICATE (--endpoint, --ca, --cert, --key and --token-file as for a mount):
    --out <directory>    Where nfs.key and nfs.crt go. The key is made once and stays
    --seconds <n>        For how long the certificate counts, 900 to 43200, and never
                         longer than the token (default: 3600)
    --renew              Go on, and make a new one when a third of the time is left

GET (--endpoint, --ca, --cert, --key and --token-file as for a mount):
    get BUCKET/NAME [FILE]   FILE is there when all of it is, and an older one stays
                             until then. Without FILE it goes to the output
    --decrypt-here           Get the object sealed, with the keys of its chunks, and
                             decrypt it in this program. Only in a bucket where an admin
                             of the tenant and one of the cluster allow it, and only over
                             TLS. If it is refused the command fails
    --sealed-link            With --decrypt-here: only the keys come over TLS, and the
                             sealed content over the nodes' sealed links, without TLS.
                             Needs a certificate with an ECDSA key on P-256

STAGE (fetches a dataset before a job, for the mount of the job; --endpoint, --ca,
--cert, --key, --token-file and --namespace as for a mount, and as the same user):
    --dataset <path>     Fetch all files below it. Can be given more than once
    --cache-dir <path>   The --cache-dir of the mount
    --cache-max <bytes>  At most so much. The admins may allow less
    --timeout <seconds>  Give up after that (default: none), and leave nothing
    --daemon             Go on in the background once all is there
  It writes the pool's id to its output, and waits. A mount that has the id in
  KISEKI_CACHE_POOL_ID takes the pool, and then this ends.
  With --cache-dir, and --pool <id> if it is about one pool only:
    --status             What is staged
    --refresh            Fetch what has changed since
    --release <path>     Give up what was staged with this path
    --release-all        Give up everything

CACHE OPTIONS:
    --scrub <directory>  Remove the pools in it that no mount holds any more. A
                         mount does so for its own user when it starts

ENVIRONMENT:
    KISEKI_CA_PATH, KISEKI_CERT_PATH, KISEKI_KEY_PATH
                         Defaults of --ca, --cert and --key
    KISEKI_TOKEN_FILE    Default of --token-file
    KISEKI_CACHE_POOL_ID The pool that `stage` has for this mount"
    );
}

/// Why nothing can be mounted from this endpoint. There is no silent way out
/// into the sandbox: what is written there is lost.
#[cfg(feature = "fuse")]
fn unmountable(endpoint: Option<&str>) -> Option<String> {
    let endpoint = endpoint.unwrap_or_default();
    // I-V3 (adversary F3), ADR-047 F-3: FUSE is never fast-acked, and an
    // http(s):// endpoint is the S3 listener.
    if let Some(why) = kiseki_client::fuse_fs::fuse_endpoint_refusal(endpoint) {
        return Some(why.to_owned());
    }
    let Some(addr) = endpoint.strip_prefix("kiseki://") else {
        return Some(format!("cannot mount {endpoint}: not a kiseki:// address"));
    };
    if addr.trim_end_matches('/').is_empty() {
        return Some(format!("kiseki:// requires host:port (got '{endpoint}')"));
    }
    if cfg!(not(feature = "native")) {
        return Some("this binary was built without `native`: rebuild with it".to_owned());
    }
    None
}

/// What to connect with, and the tenant to mount: the certificate's, or
/// `without` one the bootstrap tenant.
#[cfg(feature = "native")]
fn tls_and_tenant(
    ca: Option<PathBuf>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    without: OrgId,
) -> Result<(Option<TlsFiles>, OrgId), String> {
    let files = TlsFiles::of(ca, cert, key)?;
    let tenant = files.as_ref().map_or(Ok(without), TlsFiles::tenant);
    Ok((files, tenant.map_err(|e| e.to_string())?))
}

/// A pool of connections to `addr`, if that server answers on them.
#[cfg(feature = "native")]
async fn connected(
    addr: String,
    tls: Option<TlsFiles>,
    tenant: OrgId,
    pool: usize,
    tokens: Option<std::sync::Arc<TokenFile>>,
) -> std::io::Result<NativeRemoteGateway> {
    let gw = match tls {
        Some(files) => NativeRemoteGateway::connect_tls(addr, files, tenant, pool, tokens).await?,
        None => NativeRemoteGateway::connect_plaintext(addr, pool).await?,
    };
    gw.accepted(tenant).await?;
    Ok(gw)
}

/// The cluster, and with what a command connects to it.
#[cfg(feature = "native")]
struct Cluster {
    endpoint: Option<String>,
    ca: Option<PathBuf>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    token: Option<PathBuf>,
}

#[cfg(feature = "native")]
impl Cluster {
    fn of_the_environment() -> Self {
        let file = |name| std::env::var_os(name).map(PathBuf::from);
        Self {
            endpoint: None,
            ca: file("KISEKI_CA_PATH"),
            cert: file("KISEKI_CERT_PATH"),
            key: file("KISEKI_KEY_PATH"),
            token: file("KISEKI_TOKEN_FILE"),
        }
    }

    /// Its files are found from any directory.
    #[cfg(target_os = "linux")]
    fn anywhere(&mut self) -> std::io::Result<()> {
        let files = [&mut self.ca, &mut self.cert, &mut self.key, &mut self.token];
        for file in files.into_iter().flatten() {
            *file = std::path::absolute(&*file)?;
        }
        Ok(())
    }

    /// Whether `option` is one of these.
    fn takes(&mut self, option: &str, value: &str) -> bool {
        match option {
            "--endpoint" => self.endpoint = Some(value.into()),
            "--ca" => self.ca = Some(value.into()),
            "--cert" => self.cert = Some(value.into()),
            "--key" => self.key = Some(value.into()),
            "--token-file" => self.token = Some(value.into()),
            _ => return false,
        }
        true
    }

    /// One connection, and the tenant that it is of.
    async fn connected(self) -> Result<(NativeRemoteGateway, OrgId), String> {
        self.connected_by(1).await
    }

    /// So many connections.
    async fn connected_by(self, pool: usize) -> Result<(NativeRemoteGateway, OrgId), String> {
        let endpoint = self
            .endpoint
            .ok_or("--endpoint kiseki://HOST:PORT is missing")?;
        let addr = endpoint.strip_prefix("kiseki://");
        let addr = addr.ok_or("--endpoint takes kiseki://HOST:PORT")?;
        let without = OrgId(uuid::Uuid::from_u128(1));
        let (tls, tenant) = tls_and_tenant(self.ca, self.cert, self.key, without)?;
        if self.token.is_some() && tls.is_none() {
            return Err("--token-file needs TLS: whoever sees a token can use it".into());
        }
        let tokens = match self.token {
            Some(file) => {
                let opened = TokenFile::open(file).await;
                Some(opened.map_err(|e| format!("--token-file: {e}"))?)
            }
            None => None,
        };
        let addr = addr.trim_end_matches('/').to_owned();
        let server = connected(addr, tls, tenant, pool, tokens).await;
        let server = server.map_err(|e| format!("{endpoint}: {e}"))?;
        Ok((server, tenant))
    }
}

/// Done with the first signal that asks a program to end.
#[cfg(feature = "native")]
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

/// `kiseki-client nfs-certificate`. With `--renew` it comes back only with an error.
#[cfg(feature = "native")]
fn nfs_certificate(args: &[String]) -> Result<(), String> {
    use kiseki_client::nfs_certificate::{NfsCertificate, OfTenant, Written, CERTIFICATE, KEY};
    let mut cluster = Cluster::of_the_environment();
    let (mut dir, mut seconds, mut renew) = (None, None, false);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--renew" {
            renew = true;
            continue;
        }
        let value = args.next().ok_or_else(|| format!("{arg} takes a value"))?;
        match arg.as_str() {
            "--out" => dir = Some(PathBuf::from(value)),
            "--seconds" => {
                let number = value.parse::<u64>();
                seconds = Some(number.map_err(|_| "--seconds takes a number")?);
            }
            _ if cluster.takes(arg, value) => {}
            _ => return Err(format!("unknown option {arg}")),
        }
    }
    let dir = dir.ok_or("--out DIRECTORY is missing")?;
    if cluster.token.is_none() {
        return Err("--token-file is missing: the certificate is for whom a token names".into());
    }
    let told = |new: &Written| {
        let minutes = new.life().as_secs() / 60;
        println!("a certificate for {}, for {minutes} minutes", new.who);
    };
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let (server, tenant) = cluster.connected().await?;
        let (key, certificate) = (dir.join(KEY), dir.join(CERTIFICATE));
        let made = NfsCertificate::in_directory(OfTenant(server, tenant), dir, seconds);
        let made = made.map_err(|e| e.to_string())?;
        let first = made.renew().await?;
        told(&first);
        println!("{}\n{}", certificate.display(), key.display());
        if renew {
            let again = |new: Result<&Written, &str>| match new {
                Ok(new) => told(new),
                Err(why) => eprintln!("no new certificate, trying again: {why}"),
            };
            made.keep(first, again).await;
        }
        Ok(())
    })
}

/// `kiseki-client rights`: what it has to say.
#[cfg(feature = "native")]
fn rights(args: &[String]) -> Result<String, String> {
    use kiseki_client::file_rights::{FileRights, Step};
    let mut cluster = Cluster::of_the_environment();
    let mut bucket = "default".to_owned();
    let mut words = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if !arg.starts_with("--") {
            words.push(arg.as_str());
            continue;
        }
        let value = args.next().ok_or_else(|| format!("{arg} takes a value"))?;
        match arg.as_str() {
            "--namespace" => bucket.clone_from(value),
            _ if cluster.takes(arg, value) => {}
            _ => return Err(format!("unknown option {arg}")),
        }
    }
    let (step, path) = match words[..] {
        ["show", path] => (Step::Show, path),
        ["set", path, file] => {
            let text = if file == "-" {
                std::io::read_to_string(std::io::stdin())
            } else {
                std::fs::read_to_string(file)
            };
            (Step::Set(text.map_err(|e| format!("{file}: {e}"))?), path)
        }
        ["apply", path] => (Step::Apply, path),
        ["owner", path, who] => (Step::Owner(who.into()), path),
        ["group", path, who] => (Step::Group(who.into()), path),
        _ => return Err("takes show, set, apply, owner or group; see kiseki-client help".into()),
    };
    let namespace = kiseki_common::ids::NamespaceId(uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_DNS,
        bucket.as_bytes(),
    ));
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let (server, tenant) = cluster.connected().await?;
        FileRights::new(server, tenant, namespace)
            .run(&step, path)
            .await
    })
}

#[allow(clippy::too_many_lines)] // mount has lots of CLI flag wiring
fn handle_mount(args: &[String]) {
    // What goes wrong while it is mounted has no answer to go into.
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(std::io::stderr)
        .init();
    let mut endpoint: Option<String> = None;
    let mut seeds: Vec<String> = Vec::new();
    let mut mountpoint: Option<String> = None;
    let mut cache_dir: Option<PathBuf> = None;
    let mut cache_mode: Option<u8> = None;
    let mut cache_max: Option<u64> = None;
    // F-2 (2026-05-15): default is RW. A filesystem mount that defaults
    // RO surprises every operator + script that interacts with it (write
    // returns EROFS with no log); the "HPC compute-node convention"
    // framing of the prior default was post-hoc rationalisation. RO is
    // still available via `--read-only`; `--read-write` stays as an
    // explicit opt-in alias for backwards compatibility.
    let mut read_write = true;
    let mut in_memory = false;
    let mut bucket = String::from("default");
    let file = |name| std::env::var_os(name).map(PathBuf::from);
    let mut ca = file("KISEKI_CA_PATH");
    let mut cert = file("KISEKI_CERT_PATH");
    let mut key = file("KISEKI_KEY_PATH");
    let mut token = file("KISEKI_TOKEN_FILE");

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--endpoint" => {
                if i + 1 >= args.len() {
                    eprintln!("Error: --endpoint requires a value");
                    std::process::exit(2);
                }
                endpoint = Some(args[i + 1].clone());
                i += 2;
            }
            "--seeds" => {
                if i + 1 >= args.len() {
                    eprintln!("Error: --seeds requires host1,host2,... value");
                    std::process::exit(2);
                }
                seeds = args[i + 1]
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                i += 2;
            }
            option @ ("--ca" | "--cert" | "--key" | "--token-file" | "--namespace") => {
                let Some(value) = args.get(i + 1) else {
                    eprintln!("Error: {option} requires a value");
                    std::process::exit(2);
                };
                match option {
                    "--ca" => ca = Some(value.into()),
                    "--cert" => cert = Some(value.into()),
                    "--key" => key = Some(value.into()),
                    "--token-file" => token = Some(value.into()),
                    _ => bucket.clone_from(value),
                }
                i += 2;
            }
            "--mountpoint" => {
                if i + 1 >= args.len() {
                    eprintln!("Error: --mountpoint requires a value");
                    std::process::exit(2);
                }
                mountpoint = Some(args[i + 1].clone());
                i += 2;
            }
            option @ ("--cache-dir" | "--cache-mode" | "--cache-max") => {
                let Some(value) = args.get(i + 1) else {
                    eprintln!("Error: {option} requires a value");
                    std::process::exit(2);
                };
                let is_known = match option {
                    "--cache-dir" => {
                        cache_dir = Some(value.into());
                        true
                    }
                    "--cache-mode" => {
                        cache_mode = mode_of(value);
                        cache_mode.is_some()
                    }
                    _ => {
                        cache_max = bytes_of(value);
                        cache_max.is_some()
                    }
                };
                if !is_known {
                    eprintln!("Error: {option} does not take {value}");
                    std::process::exit(2);
                }
                i += 2;
            }
            "--read-write" => {
                // Explicit opt-in: matches the new default but kept so
                // pre-F-2 scripts continue to work unmodified.
                read_write = true;
                i += 1;
            }
            "--read-only" => {
                read_write = false;
                i += 1;
            }
            "--in-memory" => {
                in_memory = true;
                i += 1;
            }
            other => {
                eprintln!("Unknown mount option: {other}");
                std::process::exit(2);
            }
        }
    }

    let mountpoint = mountpoint.unwrap_or_else(|| {
        eprintln!("Error: --mountpoint is required");
        std::process::exit(2);
    });

    if cache_dir.is_none() && needs_a_directory(cache_mode, cache_max) {
        eprintln!("Error: --cache-max, and a --cache-mode other than bypass, need --cache-dir");
        std::process::exit(2);
    }
    if cache_dir.is_some() && in_memory {
        eprintln!("Error: --cache-dir is for a cluster, not for --in-memory");
        std::process::exit(2);
    }

    // Validate endpoint vs sandbox mode. The previous behavior silently
    // fell through to an in-process sandbox whenever `--endpoint` was
    // not an http(s):// URL — that masked a 2026-05-07 GCP run where
    // every read/write was hitting an in-daemon HashMap, not the
    // cluster. Sandbox is now opt-in via `--in-memory`.
    //
    // `--seeds` takes precedence over `--endpoint` when both are given
    // — multi-seed dial is the recommended HPC posture (any one node
    // can serve the discovery, and the client routes to leaders on
    // its own via topology cache).
    if in_memory {
        if endpoint.is_some() || !seeds.is_empty() {
            eprintln!("Error: --in-memory and --endpoint / --seeds are mutually exclusive");
            std::process::exit(2);
        }
    } else if !seeds.is_empty() {
        // Promote the first seed to `endpoint` (kiseki:// scheme is
        // implied for seeds). The native code path below loops over
        // the rest if the first one is unreachable.
        let first = seeds[0].clone();
        let promoted = if first.contains("://") {
            first
        } else {
            format!("kiseki://{first}")
        };
        endpoint = Some(promoted);
        eprintln!(
            "info: --seeds={} → first reachable seed dialled (native kiseki:// only)",
            seeds.join(",")
        );
    } else {
        let ep = endpoint.as_deref().unwrap_or_else(|| {
            eprintln!(
                "Error: --endpoint or --seeds is required (or use --in-memory for a dev sandbox)"
            );
            std::process::exit(2);
        });
        let is_kiseki = ep.starts_with("kiseki://");
        let is_http = ep.starts_with("http://") || ep.starts_with("https://");
        if !(is_kiseki || is_http) {
            eprintln!(
                "Error: --endpoint must start with kiseki:// (native, preferred) \
                 or http(s):// (S3 fallback) (got '{ep}'). \
                 Use --in-memory to run an in-process sandbox.",
            );
            std::process::exit(2);
        }
    }

    let bootstrap = OrgId(uuid::Uuid::from_u128(1));
    // Before anything is unmounted for this mount.
    #[cfg(all(feature = "fuse", feature = "native"))]
    let (tls, tenant) = if in_memory {
        (None, bootstrap)
    } else {
        tls_and_tenant(ca, cert, key, bootstrap).unwrap_or_else(|why| {
            eprintln!("Error: {why}");
            std::process::exit(2);
        })
    };
    #[cfg(all(feature = "fuse", feature = "native"))]
    if token.is_some() && tls.is_none() {
        eprintln!(
            "Error: --token-file needs TLS (--ca, --cert, --key): whoever sees a token can use it"
        );
        std::process::exit(2);
    }
    #[cfg(not(all(feature = "fuse", feature = "native")))]
    let _ = (ca, cert, key, token);
    // The rule by which the S3 gateway names a bucket.
    let namespace = kiseki_common::ids::NamespaceId(uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_DNS,
        bucket.as_bytes(),
    ));

    // Before anything is unmounted for this mount.
    #[cfg(feature = "fuse")]
    if !in_memory {
        if let Some(why) = unmountable(endpoint.as_deref()) {
            eprintln!("Error: {why}");
            std::process::exit(2);
        }
    }

    // Native ADR-042 path: --endpoint is kiseki://… and `native` feature
    // is compiled in. Connects a pool of TCP-framed-postcard connections
    // to the server's TCP-framed listener (default port 9103 since the
    // 2026-05-07 fix that moved it off advisory's 9101). Returns from
    // the function on success.
    #[cfg(all(feature = "fuse", feature = "native"))]
    {
        use std::path::Path;
        if !in_memory {
            let ep_full = endpoint.as_deref().unwrap_or("");
            if let Some(rest) = ep_full.strip_prefix("kiseki://") {
                // No path component supported yet — strip any trailing
                // slashes so `kiseki://host:port/` is accepted.
                let addr = rest.trim_end_matches('/');
                let pool = std::env::var("KISEKI_NATIVE_GATEWAY_POOL")
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(kiseki_client::native_remote::DEFAULT_POOL_SIZE);
                println!("Mounting at {mountpoint} via native kiseki://{addr} (pool={pool})");
                // Build the connection pool on a dedicated long-lived
                // runtime — `TcpFramedClient::connect_plaintext` spawns
                // a per-connection reader task that demuxes RPC
                // responses. If we built the pool on a one-shot
                // runtime that we then drop, those reader tasks would
                // get aborted and every subsequent FUSE op would block
                // forever on a oneshot receiver. KisekiFuse builds its
                // own multi-thread runtime via `std::thread::spawn` +
                // `mem::forget`; we mirror that pattern here so the
                // pool's reader tasks survive the connect call.
                let rt_handle = std::thread::spawn(|| {
                    let runtime = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .thread_name("kiseki-native-rt")
                        .build()
                        .expect("failed to build kiseki native runtime");
                    let handle = runtime.handle().clone();
                    std::mem::forget(runtime);
                    handle
                })
                .join()
                .expect("native runtime thread panicked");
                // Build the seed list: --seeds takes precedence and was
                // already promoted to `endpoint` above; the remaining
                // seeds are tried in turn if the first one is down.
                // The kiseki:// prefix on each entry is stripped here.
                let candidates: Vec<String> = if seeds.is_empty() {
                    vec![addr.to_owned()]
                } else {
                    seeds
                        .iter()
                        .map(|s| s.trim_start_matches("kiseki://").to_owned())
                        .collect()
                };
                println!(
                    "Connecting native gateway pool ({pool} conns) to {} \
                     (10s/conn timeout)…",
                    candidates.join(", "),
                );
                if tls.is_none() {
                    println!("warn: the connection is not encrypted; a cluster that has TLS refuses it (--ca, --cert, --key)");
                }
                let tokens = token.map(|file| {
                    let opened = rt_handle.block_on(TokenFile::open(file));
                    opened.unwrap_or_else(|e| {
                        eprintln!("Error: --token-file: {e}");
                        std::process::exit(2);
                    })
                });
                let mut last_err: Option<std::io::Error> = None;
                let mut gw_opt = None;
                for candidate in &candidates {
                    let addr = candidate.trim_end_matches('/').to_owned();
                    let tokens = tokens.clone();
                    match rt_handle.block_on(connected(addr, tls.clone(), tenant, pool, tokens)) {
                        Ok(g) => {
                            if candidates.len() > 1 {
                                println!("info: dialled seed {candidate}");
                            }
                            gw_opt = Some(g);
                            break;
                        }
                        Err(e) => {
                            eprintln!("warn: seed {candidate} unreachable: {e}");
                            last_err = Some(e);
                        }
                    }
                }
                let gw = gw_opt.unwrap_or_else(|| {
                    let msg = last_err.map_or_else(|| "no seeds".into(), |e| e.to_string());
                    eprintln!("Error: native connect failed (all seeds): {msg}");
                    std::process::exit(1);
                });
                let mut fuse = kiseki_client::fuse_fs::KisekiFuse::connected(gw, tenant, namespace);
                if let Some(dir) = cache_dir {
                    let options = CacheOptions {
                        dir,
                        mode: cache_mode,
                        max_bytes: cache_max,
                        pool: std::env::var("KISEKI_CACHE_POOL_ID").ok(),
                    };
                    fuse = fuse.with_cache(options).unwrap_or_else(|e| {
                        eprintln!("Error: --cache-dir: {e}");
                        std::process::exit(2);
                    });
                }
                evict_stale_fuse_mount(&mountpoint);
                println!("Connected; attaching FUSE session at {mountpoint}…");
                kiseki_client::fuse_daemon::mount(fuse, Path::new(&mountpoint), read_write)
                    .expect("FUSE mount failed");
                return;
            }
        }
    }

    #[cfg(feature = "fuse")]
    {
        use std::path::Path;
        // Sandbox path. Reaching here means `in_memory == true` (the
        // remote-http branch above already returned for the network
        // case, and the not(remote-http) branch exited if the
        // operator didn't ask for sandbox).
        assert!(in_memory, "unmountable() let {endpoint:?} through");
        evict_stale_fuse_mount(&mountpoint);
        println!("Mounting at {mountpoint} via in-memory sandbox");
        let shard = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1));
        let compositions = kiseki_composition::composition::CompositionStore::new();
        compositions.add_namespace(kiseki_composition::namespace::Namespace {
            id: namespace,
            tenant_id: bootstrap,
            shard_id: shard,
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),

            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        let master_key = kiseki_crypto::keys::SystemMasterKey::new(
            [0x42; 32],
            kiseki_common::tenancy::KeyEpoch(1),
        );
        let gw = kiseki_gateway::InMemoryGateway::new(
            compositions,
            kiseki_chunk::arc_async(kiseki_chunk::store::ChunkStore::new()),
            master_key,
        );
        let fuse = kiseki_client::fuse_fs::KisekiFuse::new(gw, bootstrap, namespace);
        kiseki_client::fuse_daemon::mount(fuse, Path::new(&mountpoint), read_write)
            .expect("FUSE mount failed");
    }
    #[cfg(not(feature = "fuse"))]
    {
        let _ = (
            read_write, endpoint, in_memory, bootstrap, namespace, mountpoint, cache_dir,
        );
        eprintln!("FUSE support not compiled — rebuild with --features fuse");
        std::process::exit(1);
    }
}

fn handle_stage(args: &[String]) {
    #[cfg(all(target_os = "linux", feature = "native"))]
    {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(std::io::stderr)
            .init();
        if let Err(why) = stage::run(args) {
            eprintln!("Error: {why}");
            std::process::exit(1);
        }
    }
    #[cfg(not(all(target_os = "linux", feature = "native")))]
    {
        let _ = args;
        eprintln!("Error: this program was built without `native`, which staging needs");
        std::process::exit(1);
    }
}

/// `cache --scrub DIR`
fn handle_cache(args: &[String]) {
    let [option, dir] = args else {
        eprintln!("Error: cache takes --scrub <directory>");
        std::process::exit(2);
    };
    if option != "--scrub" {
        eprintln!("Unknown cache option: {option}");
        std::process::exit(2);
    }
    match kiseki_client::pool::remove_abandoned(dir.as_ref()) {
        Ok(removed) => println!("Pools removed: {removed}"),
        Err(e) => {
            eprintln!("Error: {dir}: {e}");
            std::process::exit(1);
        }
    }
}

fn mode_of(name: &str) -> Option<u8> {
    match name {
        "pinned" => Some(CACHE_MODE_PINNED),
        "organic" => Some(CACHE_MODE_ORGANIC),
        "bypass" => Some(CACHE_MODE_BYPASS),
        _ => None,
    }
}

/// Whether these options of a cache mean nothing without `--cache-dir`. `bypass` asks for what
/// a mount without that does anyway.
fn needs_a_directory(mode: Option<u8>, max: Option<u64>) -> bool {
    max.is_some() || mode.is_some_and(|mode| mode != CACHE_MODE_BYPASS)
}

/// `10`, `5GiB`, `2T`: as `kiseki-admin cache set` takes it, a unit is 1024 of the one before.
fn bytes_of(text: &str) -> Option<u64> {
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let unit = &text[digits.len()..];
    let shift = match unit.strip_suffix("iB").unwrap_or(unit) {
        "" if unit.is_empty() => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        "P" => 50,
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    const TIB: u64 = 1024 * GIB;

    if bytes >= TIB {
        format!("{:.1} TiB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

// ---------------------------------------------------------------------------
// whoami / namespaces / quota / topology — minimal scrapers over HTTP.
//
// These commands hit the server's admin HTTP surface on port 9090. They
// take an optional --endpoint flag pointing at the metrics HTTP URL
// (defaults to KISEKI_ENDPOINT or http://localhost:9090). The client
// CLI is stdlib-only just like kiseki-admin — no extra deps for
// these read-only operations.
// ---------------------------------------------------------------------------

fn default_admin_endpoint() -> String {
    std::env::var("KISEKI_ENDPOINT").unwrap_or_else(|_| "http://localhost:9090".to_string())
}

fn parse_admin_endpoint(args: &[String]) -> String {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--endpoint" && i + 1 < args.len() {
            return args[i + 1].clone();
        }
        if let Some(v) = args[i].strip_prefix("--endpoint=") {
            return v.to_string();
        }
        i += 1;
    }
    default_admin_endpoint()
}

fn handle_whoami(args: &[String]) {
    let endpoint = parse_admin_endpoint(args);
    // Preferred: ask the server for the authenticated principal via
    // `/admin/whoami`. The server reports the SAN extracted from the
    // request's mTLS handshake when available, plus any
    // server-resolved tenant/workload mapping (ADR-038 §D4).
    //
    // Fallback chain when the dedicated endpoint is unavailable
    // (older server, plain HTTP listener): scrape `/cluster/info`
    // for node id only and merge the env tenant.
    let env_tenant = std::env::var("KISEKI_TENANT_ID").ok();
    let body_result = http_get_admin(&endpoint, "/admin/whoami")
        .or_else(|_| http_get_admin(&endpoint, "/cluster/info"));
    match body_result {
        Ok(body) => {
            let rendered = format_whoami(&body, &endpoint, env_tenant.as_deref());
            print!("{rendered}");
        }
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

/// Render the `whoami` block from a JSON body (either `/admin/whoami`
/// or `/cluster/info`). The SAN-aware output takes precedence over the
/// env tenant fallback when the server surfaces a `san` field.
fn format_whoami(body: &str, endpoint: &str, env_tenant: Option<&str>) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "Endpoint:   {endpoint}");
    let node_id = json_u64(body, "node_id").unwrap_or(0);
    let _ = writeln!(out, "Connected:  node {node_id}");

    let san = json_str(body, "san");
    let tenant_from_body = json_str(body, "tenant_id");
    let workload_from_body = json_str(body, "workload_id");

    match san {
        Some(s) if !s.is_empty() => {
            // The server saw an mTLS SAN — use it as the principal.
            let _ = writeln!(out, "Principal:  {s}");
        }
        _ => {
            // No SAN — the connection isn't mTLS-authenticated.
            let _ = writeln!(
                out,
                "Principal:  (no SAN) — connection is not mTLS-authenticated"
            );
        }
    }

    let tenant_display = tenant_from_body
        .map(str::to_string)
        .or_else(|| env_tenant.map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    let _ = writeln!(out, "Tenant:     {tenant_display}");

    if let Some(wl) = workload_from_body {
        if !wl.is_empty() {
            let _ = writeln!(out, "Workload:   {wl}");
        }
    }
    out
}

/// Extract a string value for `key` from a flat JSON object. Mirrors
/// `kiseki-admin`'s parser — stdlib only.
fn json_str<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("\"{key}\"");
    let idx = json.find(&pattern)?;
    let after_key = &json[idx + pattern.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let after_ws = after_colon.trim_start();
    let stripped = after_ws.strip_prefix('"')?;
    let end = stripped.find('"')?;
    Some(&stripped[..end])
}

fn handle_namespaces(args: &[String]) {
    let endpoint = parse_admin_endpoint(args);
    let sub = args.first().map_or("list", String::as_str);
    if sub != "list" {
        eprintln!("Usage: kiseki-client namespaces list [--access-request ID] [--endpoint URL]");
        std::process::exit(2);
    }
    // The server shows a tenant's namespaces only under that tenant's
    // approval (I-A7).
    let request = args
        .iter()
        .position(|a| a == "--access-request")
        .and_then(|i| args.get(i + 1));
    let path = match request {
        Some(id) if id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => {
            format!("/admin/tenants/namespaces?access_request={id}")
        }
        Some(_) => {
            eprintln!("--access-request takes the id RequestAccess returned");
            std::process::exit(2);
        }
        None => "/admin/tenants/namespaces".to_owned(),
    };
    match http_get_admin(&endpoint, &path) {
        Ok(body) => {
            print!("{body}");
            println!();
        }
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

fn handle_quota(args: &[String]) {
    let endpoint = parse_admin_endpoint(args);
    // Quotas live on the gRPC ControlService.SetQuota path; there's
    // no read-only quota endpoint over HTTP today. Scrape the gateway
    // bytes counters as a usage proxy.
    match http_get_admin(&endpoint, "/metrics") {
        Ok(body) => {
            let mut bytes_written = 0u64;
            let mut bytes_read = 0u64;
            for line in body.lines() {
                if line.starts_with("kiseki_gateway_bytes_written_total ") {
                    if let Some(v) = line.split_whitespace().nth(1).and_then(|v| v.parse().ok()) {
                        bytes_written = v;
                    }
                } else if line.starts_with("kiseki_gateway_bytes_read_total ") {
                    if let Some(v) = line.split_whitespace().nth(1).and_then(|v| v.parse().ok()) {
                        bytes_read = v;
                    }
                }
            }
            println!("Tenant usage (from gateway counters, no per-tenant breakdown today):");
            println!("  Bytes written: {}", format_bytes(bytes_written));
            println!("  Bytes read:    {}", format_bytes(bytes_read));
            println!("Note: per-tenant quota query is not yet exposed over HTTP — see followups.");
        }
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

fn handle_topology(args: &[String]) {
    let endpoint = parse_admin_endpoint(args);
    match http_get_admin(&endpoint, "/admin/topology/shards") {
        Ok(body) => {
            print!("{body}");
            println!();
        }
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

/// `kiseki-client bench` — drive PUT/GET against an externally-running
/// cluster. Closes #58 (no `kiseki-client bench` command for native).
///
/// Output format mirrors `kiseki-profile run`'s human / `--json`
/// shapes so numbers compare directly across the two tools.
#[cfg(any(feature = "native", feature = "remote-http"))]
#[allow(clippy::too_many_lines)] // hand-rolled flag parser + 7 flags + help
fn handle_bench(args: &[String]) {
    use kiseki_client::bench::{BenchConfig, NativeBinding, Shape};

    let mut endpoint: Option<String> = None;
    let mut shape = Shape::PutHeavy;
    let mut binding = NativeBinding::Tcp;
    let mut concurrency: usize = 16;
    let mut connections: usize = 1;
    let mut object_size: usize = 65_536;
    let mut duration_secs: u64 = 30;
    let mut warmup_objects: usize = 256;
    let mut warmup_secs: u64 = 5;
    let mut max_error_rate: f64 = 0.0;
    let mut client_id: Option<String> = None;
    let mut json = false;
    let mut tenant_id_override: Option<kiseki_common::ids::OrgId> = None;
    let mut namespace_id_override: Option<kiseki_common::ids::NamespaceId> = None;
    let mut admin_endpoint: Option<String> = None;
    let mut bench_shards: u64 = 3;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--endpoint" => {
                endpoint = args.get(i + 1).cloned();
                i += 2;
            }
            "--shape" => {
                shape = match args.get(i + 1).map(String::as_str) {
                    Some("put-heavy") => Shape::PutHeavy,
                    Some("get-heavy") => Shape::GetHeavy,
                    Some("mixed") => Shape::Mixed,
                    other => {
                        eprintln!("--shape expects put-heavy|get-heavy|mixed, got {other:?}");
                        std::process::exit(1);
                    }
                };
                i += 2;
            }
            "--binding" => {
                binding = match args.get(i + 1).map(String::as_str) {
                    Some("tcp") => NativeBinding::Tcp,
                    Some("grpc") => NativeBinding::Grpc,
                    other => {
                        eprintln!("--binding expects tcp|grpc, got {other:?}");
                        std::process::exit(1);
                    }
                };
                i += 2;
            }
            "--concurrency" => {
                concurrency = args
                    .get(i + 1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(concurrency);
                i += 2;
            }
            "--connections" => {
                connections = args
                    .get(i + 1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(connections);
                i += 2;
            }
            "--object-size" => {
                object_size = args
                    .get(i + 1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(object_size);
                i += 2;
            }
            "--duration-secs" => {
                duration_secs = args
                    .get(i + 1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(duration_secs);
                i += 2;
            }
            "--warmup-objects" => {
                warmup_objects = args
                    .get(i + 1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(warmup_objects);
                i += 2;
            }
            "--warmup-secs" => {
                warmup_secs = args
                    .get(i + 1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(warmup_secs);
                i += 2;
            }
            "--max-error-rate" => {
                max_error_rate = args
                    .get(i + 1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(max_error_rate);
                i += 2;
            }
            "--client-id" => {
                client_id = args.get(i + 1).cloned();
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--tenant" => {
                let val = args.get(i + 1).cloned().unwrap_or_default();
                match uuid::Uuid::parse_str(&val) {
                    Ok(u) => tenant_id_override = Some(kiseki_common::ids::OrgId(u)),
                    Err(e) => {
                        eprintln!("--tenant expects a UUID (got {val:?}): {e}");
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--namespace" => {
                let val = args.get(i + 1).cloned().unwrap_or_default();
                match uuid::Uuid::parse_str(&val) {
                    Ok(u) => namespace_id_override = Some(kiseki_common::ids::NamespaceId(u)),
                    Err(e) => {
                        eprintln!("--namespace expects a UUID (got {val:?}): {e}");
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--admin-endpoint" => {
                admin_endpoint = args.get(i + 1).cloned();
                i += 2;
            }
            "--bench-shards" => {
                bench_shards = args
                    .get(i + 1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(bench_shards);
                i += 2;
            }
            "--help" | "-h" => {
                println!(
                    "\
kiseki-client bench -- drive PUT/GET against an externally-running cluster

OPTIONS:
    --endpoint <url[,url..]>  REQUIRED. kiseki://host:9103 (native TCP-framed)
                              or kiseki://host:9100 (with --binding grpc) or
                              http(s)://host:9000 (S3 listener).
                              Native accepts a comma-separated LIST
                              (kiseki://h1:9103,kiseki://h2:9103,...): with
                              N --connections and E endpoints, connection i
                              dials endpoint i mod E (GH #229 ingress
                              spread). --connections must be >= E to dial
                              every endpoint; with --connections 1 only the
                              FIRST endpoint is used (warned). The report's
                              \"endpoints\" field records the list. S3 takes
                              exactly one endpoint.
    --shape <s>               put-heavy | get-heavy | mixed     (default: put-heavy)
    --binding <b>             tcp | grpc       (default: tcp; only for kiseki://)
    --concurrency <N>         in-flight ops    (default: 16)
    --connections <N>         TCP connections in client pool (default: 1)
                              The realistic single-process FUSE/NFS
                              shape. Set to `<N>` = `<concurrency>` to
                              model a load-generator that fans across
                              sockets (older bench default).
    --object-size <bytes>     payload size     (default: 65536)
    --duration-secs <N>       wall-clock cap   (default: 30)
    --warmup-objects <N>      pre-populate for GET shapes (default: 256)
    --warmup-secs <N>         discarded warm-up pass before the measured
                              clock starts — same closed-loop workload,
                              all counters/samples thrown away
                              (default: 5; 0 disables)
    --max-error-rate <f>      exit 2 when failed/total exceeds this,
                              after the report prints (default: 0.0 —
                              any error fails the run)
    --client-id <id>          client identity recorded in the report
                              (default: kernel hostname)
    --json                    machine-readable single-line JSON
    --tenant <uuid>           override the bench tenant_id
                              (default: the first tenant, 00000000-0000-0000-0000-000000000001)
    --namespace <uuid>        override the bench namespace_id
                              (default: UUIDv5(NAMESPACE_DNS, \"kiseki-bench\"))
    --admin-endpoint <url>    when set, POST /admin/topology/namespaces
                              before driving load so the bench namespace
                              + per-shard Raft groups are provisioned.
                              Idempotent (409 = already-exists treated
                              as success). Unset → operator must
                              provision externally (the GCP runbook).
    --bench-shards <N>        shard count for --admin-endpoint provision
                              (default: 3)

NAMESPACE PROVISIONING:
    Per ADR-033 §1, multi-shard fanout is a property of the namespace's
    NamespaceShardMap, set when the namespace is created. The bench
    targets a dedicated perf-tenant + perf-namespace (NOT the system
    \"default\" bucket) so it doesn't compete with casual S3 traffic.

    Two ways to provision:

    A) GCP runbook (external setup-shards.sh, fine-grained control):

        kiseki-admin --endpoint http://leader:9090 \\
            topology namespace-create <namespace-uuid> \\
            --tenant <tenant-uuid> --shards <N>

    B) Local docker-compose convenience (bench tool handles it):

        kiseki-client bench \\
            --endpoint kiseki://127.0.0.1:9103 \\
            --admin-endpoint http://127.0.0.1:9090 \\
            --bench-shards 3 \\
            --shape put-heavy --object-size 4096

    Without --admin-endpoint AND without external provisioning, the
    first PUT lands on `compositions.create → NamespaceNotFound`
    (registry not hydrated) and the bench reports 0 ops.
"
                );
                return;
            }
            other => {
                eprintln!("unknown bench arg: {other}");
                std::process::exit(1);
            }
        }
    }

    let Some(endpoint) = endpoint else {
        eprintln!("--endpoint is required (try `kiseki-client bench --help`)");
        std::process::exit(1);
    };

    let cfg = BenchConfig {
        endpoint,
        binding,
        shape,
        concurrency,
        connections,
        object_size,
        duration: std::time::Duration::from_secs(duration_secs),
        warmup_objects,
        warmup_secs,
        max_error_rate,
        client_id,
        json,
        tenant_id: tenant_id_override,
        namespace_id: namespace_id_override,
        admin_endpoint,
        bench_shards,
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("kiseki-bench")
        .build()
        .expect("tokio runtime");
    match rt.block_on(kiseki_client::bench::run(cfg)) {
        Ok(report) => {
            // C-2: never exit 0 on a functionally-broken run. The
            // report (human or JSON) has already printed by now.
            if kiseki_client::bench::error_rate_exceeded(
                report.ops,
                report.errors,
                report.max_error_rate,
            ) {
                eprintln!(
                    "bench error-rate gate: {} errors / {} total ops exceeds --max-error-rate {}",
                    report.errors,
                    report.ops + report.errors,
                    report.max_error_rate
                );
                std::process::exit(2);
            }
        }
        Err(e) => {
            eprintln!("bench failed: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(any(feature = "native", feature = "remote-http")))]
fn handle_bench(_args: &[String]) {
    eprintln!(
        "bench requires the `native` and/or `remote-http` feature; \
         rebuild kiseki-client with --features native,remote-http"
    );
    std::process::exit(1);
}

// --- HTTP helpers (stdlib only, mirrors kiseki-admin's helpers) ---

fn http_get_admin(endpoint: &str, path: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;
    let host_port = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .and_then(|rest| rest.split('/').next())
        .ok_or("invalid endpoint URL")?;
    let mut stream = TcpStream::connect(host_port)
        .map_err(|e| format!("connection failed ({host_port}): {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write failed: {e}"))?;
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .map_err(|e| format!("read failed: {e}"))?;
    let text = String::from_utf8_lossy(&buf);
    let body_start = text
        .find("\r\n\r\n")
        .map(|i| i + 4)
        .ok_or("malformed HTTP response")?;
    let body = &text[body_start..];
    if text[..body_start]
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        Ok(decode_chunked(body))
    } else {
        Ok(body.to_string())
    }
}

fn decode_chunked(input: &str) -> String {
    let mut result = String::new();
    let mut remaining = input;
    loop {
        let trimmed = remaining.trim_start();
        if trimmed.is_empty() {
            break;
        }
        let line_end = trimmed.find("\r\n").unwrap_or(trimmed.len());
        let size = usize::from_str_radix(trimmed[..line_end].trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let data_start = line_end + 2;
        if data_start + size <= trimmed.len() {
            result.push_str(&trimmed[data_start..data_start + size]);
            remaining = &trimmed[data_start + size..];
            if remaining.starts_with("\r\n") {
                remaining = &remaining[2..];
            }
        } else {
            result.push_str(&trimmed[data_start..]);
            break;
        }
    }
    result
}

fn json_u64(json: &str, key: &str) -> Option<u64> {
    let pattern = format!("\"{key}\"");
    let idx = json.find(&pattern)?;
    let after_key = &json[idx + pattern.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let after_ws = after_colon.trim_start();
    let end = after_ws
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(after_ws.len());
    after_ws[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bypass_needs_no_directory() {
        for (mode, max, needs) in [
            (None, None, false),
            (mode_of("bypass"), None, false),
            (mode_of("organic"), None, true),
            (mode_of("pinned"), None, true),
            (None, Some(1), true),
            (mode_of("bypass"), Some(1), true),
        ] {
            assert_eq!(needs_a_directory(mode, max), needs, "{mode:?} {max:?}");
        }
    }

    #[test]
    fn a_number_of_bytes_has_a_unit_or_none() {
        for (text, bytes) in [("10", 10), ("5GiB", 5 << 30), ("2T", 2 << 40), ("0", 0)] {
            assert_eq!(bytes_of(text), Some(bytes), "{text}");
        }
        for text in ["", "G", "5GB", "5 GiB", "-1", "10iB", "99999999999P"] {
            assert_eq!(bytes_of(text), None, "{text}");
        }
    }

    #[cfg(all(feature = "fuse", feature = "native"))]
    #[test]
    fn only_a_kiseki_address_can_be_mounted() {
        let refused = |e: &str| unmountable(Some(e)).is_some();
        assert!(!refused("kiseki://node:9103/"));
        for e in [
            "kiseki:///",
            "http://node:9000",
            "https://node",
            "nfs://node",
        ] {
            assert!(refused(e), "{e}");
        }
        assert!(unmountable(None).is_some());
    }

    #[test]
    fn parse_admin_endpoint_picks_flag_value() {
        let args = vec!["--endpoint".to_string(), "http://x:9090".to_string()];
        assert_eq!(parse_admin_endpoint(&args), "http://x:9090");
    }

    #[test]
    fn parse_admin_endpoint_falls_back_to_default() {
        let args: Vec<String> = vec![];
        // Default may be overridden by KISEKI_ENDPOINT in the env;
        // verify it's an http(s) URL.
        let ep = parse_admin_endpoint(&args);
        assert!(ep.starts_with("http://") || ep.starts_with("https://"));
    }

    #[test]
    fn json_u64_extracts_simple_value() {
        let body = r#"{"node_id": 42, "other": "x"}"#;
        assert_eq!(json_u64(body, "node_id"), Some(42));
    }

    // --- D6: SAN identity is surfaced in whoami when the server reports it ---

    #[test]
    fn whoami_san_from_body_preferred_over_env() {
        // `/admin/whoami` response. When `san` is present, the CLI MUST
        // print it as the authenticated principal. The env fallback
        // only fires when the server didn't report one.
        let body = r#"{"node_id": 1, "san": "spiffe://kiseki/tenant/acme/wl/trainer", "tenant_id": "acme", "workload_id": "trainer"}"#;
        let rendered = format_whoami(body, "http://localhost:9090", Some("env-fallback"));
        assert!(
            rendered.contains("spiffe://kiseki/tenant/acme/wl/trainer"),
            "SAN principal missing from output: {rendered}"
        );
        assert!(rendered.contains("acme"), "tenant missing: {rendered}");
        assert!(rendered.contains("trainer"), "workload missing: {rendered}");
    }

    #[test]
    fn whoami_falls_back_to_env_when_san_absent() {
        let body = r#"{"node_id": 7}"#;
        let rendered = format_whoami(body, "http://localhost:9090", Some("env-fallback"));
        assert!(
            rendered.contains("env-fallback"),
            "env tenant fallback missing: {rendered}"
        );
        // We should signal that no mTLS SAN was negotiated.
        assert!(
            rendered.contains("none")
                || rendered.contains("not authenticated")
                || rendered.contains("(no SAN)"),
            "absent-SAN marker missing: {rendered}"
        );
    }

    #[test]
    fn whoami_handles_no_env_fallback() {
        let body = r#"{"node_id": 7}"#;
        let rendered = format_whoami(body, "http://localhost:9090", None);
        // Tolerant of either explicit `unknown` or empty: just check
        // the helper doesn't panic and emits node info.
        assert!(rendered.contains("node 7"), "node line missing: {rendered}");
    }
}
