//! `kiseki-admin` presents the admin token, so an operator does not have to
//! switch the admin tier's authentication off to use it.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Output};

/// Run `kiseki-admin` with `token` in its environment, against a server that
/// answers one request with `[]`. Returns what it said, and the head of the
/// request if there was one.
fn ask(token: Option<&str>, args: &[&str]) -> (Output, Vec<String>) {
    let server = TcpListener::bind("127.0.0.1:0").expect("a port");
    let addr = server.local_addr().expect("an address");
    let answers = std::thread::spawn(move || {
        let (mut client, _) = server.accept().expect("a connection");
        let lines = BufReader::new(client.try_clone().expect("dup")).lines();
        let head: Vec<String> = lines
            .map_while(Result::ok)
            .take_while(|line| !line.is_empty())
            .collect();
        let _ = client.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]");
        head
    });
    let mut admin = Command::new(env!("CARGO_BIN_EXE_kiseki-admin"));
    admin
        .env_clear()
        .env("KISEKI_ENDPOINT", format!("http://{addr}"));
    if let Some(token) = token {
        admin.env("KISEKI_ADMIN_TOKEN", token);
    }
    let output = admin.args(args).output().expect("run kiseki-admin");
    // Wakes the server if nothing was asked.
    drop(std::net::TcpStream::connect(addr));
    (output, answers.join().expect("the server"))
}

fn tokens(head: &[String]) -> Vec<&str> {
    let of = |line: &String| line.to_ascii_lowercase().starts_with("authorization:");
    head.iter().filter(|l| of(l)).map(String::as_str).collect()
}

#[test]
fn a_read_and_a_change_present_the_token() {
    for args in [
        &["--json", "nodes"][..],
        &[
            "--json",
            "topology",
            "namespace-set-read-staleness",
            "trials",
            "5000",
        ],
    ] {
        let (_, head) = ask(Some("a-token"), args);
        assert_eq!(tokens(&head), ["Authorization: Bearer a-token"], "{head:?}");
    }
}

#[test]
fn without_a_token_none_is_presented() {
    for token in [None, Some("")] {
        let (output, head) = ask(token, &["--json", "nodes"]);
        assert!(output.status.success(), "{output:?}");
        assert!(!head.is_empty() && tokens(&head).is_empty(), "{head:?}");
    }
}

/// A line end in the token would put another header, or another request, on
/// the wire. The error does not say the token.
#[test]
fn a_token_that_no_header_can_have_is_not_sent() {
    let (output, head) = ask(Some("secret\r\nX-Other: 1"), &["--json", "nodes"]);
    assert!(!output.status.success() && head.is_empty(), "{head:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("KISEKI_ADMIN_TOKEN"), "{said}");
    assert!(!said.contains("secret"), "{said}");
}
