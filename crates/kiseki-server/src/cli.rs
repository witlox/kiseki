//! What `kiseki-server` says to words on its command line. It takes none.

/// Why the server does not start with `args`, the words after its name.
#[must_use]
pub fn refusal(args: &[String]) -> Option<String> {
    let first = args.first()?;
    Some(format!(
        "kiseki-server takes no arguments, and got `{first}`. It starts a server, which is set up \
         by KISEKI_* variables. To ask a running one: kiseki-admin status"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_word_is_refused() {
        for words in [
            &["status"][..],
            &["pool", "list"],
            &["device", "list"],
            &["shard", "list"],
            &["frobnicate"],
            &["--version"],
            &["--help"],
            &[""],
        ] {
            let args: Vec<String> = words.iter().map(|w| (*w).to_owned()).collect();
            let why = refusal(&args).expect("refused");
            assert!(why.contains(&format!("`{}`", words[0])), "{why}");
            assert!(why.contains("kiseki-admin status"), "{why}");
        }
    }

    #[test]
    fn a_server_without_words_starts() {
        assert_eq!(refusal(&[]), None);
    }
}
