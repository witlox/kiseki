//! What another program can do with a process that holds keys (I-O7, ADR-018), tried on a real one:
//! this test starts itself again as that process.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, unsafe_code)]

use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use kiseki_crypto::onlookers::{shut_out, signs, watch_at, Sign};

const ROLE: &str = "ONLOOKERS_CHILD";

/// Not a test of its own: what the started process does. It says what it sees at each line.
#[test]
fn child() {
    if std::env::var_os(ROLE).is_none() {
        return;
    }
    kiseki_crypto::keys::disable_core_dumps().unwrap();
    let mut out = std::io::stderr();
    for line in std::io::stdin().lines() {
        match line.unwrap().as_str() {
            "shut out" => shut_out().unwrap(),
            "signs" => {}
            "no more files" => {
                let none = libc::rlimit {
                    rlim_cur: 3,
                    rlim_max: 3,
                };
                // SAFETY: a limit of this process, from a value that lives until the call returns.
                assert_eq!(
                    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const none) },
                    0
                );
            }
            "watch" => {
                let (every, stood_still) = (Duration::from_millis(20), Duration::from_millis(1500));
                let each = |_, there: std::collections::BTreeSet<Sign>| {
                    if there.contains(&Sign::StoodStill) {
                        eprintln!("seen:stood still");
                    }
                    true
                };
                watch_at(every, stood_still, each).unwrap();
            }
            other => panic!("{other}"),
        }
        let seen: Vec<_> = signs().into_iter().map(Sign::label).collect();
        writeln!(out, "seen:{}", seen.join(",")).unwrap();
    }
}

fn command() -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(ROLE, "1")
        .env_remove("LD_PRELOAD")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

/// Sends `what`, and gives what the process then sees.
fn ask(child: &mut Child, answers: &mut impl BufRead, what: &str) -> String {
    writeln!(child.stdin.as_mut().unwrap(), "{what}").unwrap();
    heard(answers)
}

fn heard(answers: &mut impl BufRead) -> String {
    let mut line = String::new();
    while !line.starts_with("seen:") {
        line.clear();
        assert_ne!(answers.read_line(&mut line).unwrap(), 0, "it has ended");
    }
    line.trim_end().trim_start_matches("seen:").to_owned()
}

#[test]
fn another_program_cannot_read_the_memory() {
    // SAFETY: takes no argument and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("not shown: root may read every process");
        return;
    }
    let mut child = command().spawn().unwrap();
    let mut answers = BufReader::new(child.stderr.take().unwrap());
    let memory = format!("/proc/{}/mem", child.id());
    assert_eq!(ask(&mut child, &mut answers, "signs"), "readable");
    std::fs::File::open(&memory).expect("before, its parent may");
    assert_eq!(ask(&mut child, &mut answers, "shut out"), "");
    let refused = std::fs::File::open(&memory).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_debugger_is_seen() {
    let mut cmd = command();
    // SAFETY: the call is async-signal-safe and uses no memory of the parent.
    unsafe {
        cmd.pre_exec(|| match libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    let mut child = cmd.spawn().unwrap();
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    let mut answers = BufReader::new(child.stderr.take().unwrap());
    let mut status = 0;
    // SAFETY: a traced child of this thread, which stops once at its `execve`.
    unsafe {
        assert_eq!(libc::waitpid(pid, &raw mut status, 0), pid);
        assert!(libc::WIFSTOPPED(status));
        assert_eq!(libc::ptrace(libc::PTRACE_CONT, pid, 0, 0), 0);
    }
    assert_eq!(ask(&mut child, &mut answers, "signs"), "debugger,readable");
    // Who was there before stays.
    assert_eq!(ask(&mut child, &mut answers, "shut out"), "debugger");
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

/// A debugger that holds the process holds the watch as well. What it sees is that time is missing.
#[test]
fn a_process_that_was_held_says_so() {
    let mut child = command().spawn().unwrap();
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    let mut answers = BufReader::new(child.stderr.take().unwrap());
    assert_eq!(ask(&mut child, &mut answers, "shut out"), "");
    assert_eq!(ask(&mut child, &mut answers, "watch"), "");
    std::thread::sleep(Duration::from_millis(200));
    // SAFETY: signals to a child that has not been waited for.
    unsafe { assert_eq!(libc::kill(pid, libc::SIGSTOP), 0) };
    std::thread::sleep(Duration::from_secs(2));
    unsafe { assert_eq!(libc::kill(pid, libc::SIGCONT), 0) };
    assert_eq!(heard(&mut answers), "stood still");
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

/// "Nobody is there" is said only by one who could look.
#[test]
fn who_cannot_look_says_so() {
    let mut child = command().spawn().unwrap();
    let mut answers = BufReader::new(child.stderr.take().unwrap());
    assert_eq!(ask(&mut child, &mut answers, "shut out"), "");
    assert_eq!(ask(&mut child, &mut answers, "no more files"), "blind");
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}
