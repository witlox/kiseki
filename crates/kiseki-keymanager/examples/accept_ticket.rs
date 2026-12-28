//! The server's end of `tests/mit_kerberos/run.sh`: takes the ticket of a client of MIT Kerberos.
//! Each line in is a word and a token in hexadecimal digits; each line out is an answer.

use std::io::{BufRead as _, Write as _};
use std::time::{SystemTime, UNIX_EPOCH};

use kiseki_keymanager::kerberos::{accept, Keytab};

type Failed = Box<dyn std::error::Error>;

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn bytes(hex: &str) -> Result<Vec<u8>, Failed> {
    let pairs = (0..hex.len() / 2).map(|n| hex.get(2 * n..2 * n + 2).ok_or("no digits"));
    pairs.map(|two| Ok(u8::from_str_radix(two?, 16)?)).collect()
}

fn main() -> Result<(), Failed> {
    let file = std::env::args().nth(1).ok_or("which keytab?")?;
    let keytab = Keytab::read(&std::fs::read(file)?)?;
    eprintln!("{} keys, left out {:?}", keytab.keys.len(), keytab.left_out);
    let mut out = std::io::stdout();
    let mut context = None;
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let (what, token) = line.split_once(' ').ok_or("a word and a token")?;
        let token = bytes(token)?;
        let there = context.as_ref();
        let answer = match (what, there) {
            ("ticket", _) => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
                let there = accept(&keytab.keys, &token, now)?;
                let etype = keytab.keys[there.by].key.etype();
                let who = there.client.unqualified();
                eprintln!("{who}, {etype:?}, for {} s", there.until - now);
                context = Some(there.context);
                there.answer
            }
            ("signed", Some(there)) if there.verify(b"a call", &token) => there.sign(b"done"),
            ("sealed", Some(there)) => {
                let call = there.open(&token).ok_or("it does not open")?;
                there.seal(&[&call[..], b" is done"].concat())?
            }
            _ => return Err(format!("{what} is not taken").into()),
        };
        writeln!(out, "{}", hex(&answer))?;
        out.flush()?;
    }
    Ok(())
}
