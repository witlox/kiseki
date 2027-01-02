//! What a build with the feature `fips` promises, checked when a program starts.
//!
//! Such a build links the AWS-LC FIPS module in the place of AWS-LC. TLS and Kerberos leave out what
//! FIPS does not approve (`rustls/fips`, `kiseki-keymanager/fips`), and chunks are named with SHA-256
//! in the place of BLAKE3. What it does not promise is in `docs/secure/model.md`.

use crate::chunk_id::{chunk_hash_algorithm, ChunkHash};

/// Whether this is a build with the feature `fips`.
pub const FIPS: bool = cfg!(feature = "fips");

/// For a build with `fips`: the module that is linked, once its tests of itself passed and nothing
/// that is set contradicts it. `None` for any other build. A program that gets an error must not
/// start. `tls`: whether what the program takes for TLS is of the module and approved only, which a
/// build has to ask for by itself (`kiseki_transport::config::tls_is_fips`).
///
/// # Errors
/// What is wrong, for a person.
pub fn module(tls: bool) -> Result<Option<String>, String> {
    if !FIPS {
        return Ok(None);
    }
    aws_lc_rs::try_fips_mode().map_err(|why| {
        format!("this is a FIPS build, and its cryptographic module is not in FIPS mode: {why}")
    })?;
    tls_fits(tls)?;
    hash_fits(
        &std::env::var("KISEKI_CHUNK_HASH").unwrap_or_default(),
        chunk_hash_algorithm(),
    )?;
    Ok(Some(linked()))
}

/// A build with the feature in one crate and not in all offers `ChaCha20`.
fn tls_fits(tls: bool) -> Result<(), String> {
    if tls {
        return Ok(());
    }
    Err(
        "this is a FIPS build of a part of the program only: its TLS is not. Build it with the \
         feature `fips` of the program itself, as docs/develop/build-and-test.md has it"
            .to_owned(),
    )
}

/// Only SHA-256 names chunks in a FIPS build.
fn hash_fits(said: &str, hash: ChunkHash) -> Result<(), String> {
    if hash == ChunkHash::Sha256 {
        return Ok(());
    }
    Err(format!(
        "this is a FIPS build, and KISEKI_CHUNK_HASH is {said:?}. FIPS knows only sha256: leave it \
         out, or set it to sha256. A cluster that has stored data with blake3 stays with the normal \
         build"
    ))
}

#[cfg(feature = "fips")]
fn linked() -> String {
    let major = aws_lc_rs::fips_version().map_or_else(|| "?".to_owned(), |v| v.to_string());
    format!("AWS-LC FIPS {major}")
}

#[cfg(not(feature = "fips"))]
fn linked() -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_module_is_named_in_a_fips_build_only() {
        let module = module(true).unwrap();
        assert_eq!(module.is_some(), FIPS);
        if let Some(name) = module {
            assert!(name.starts_with("AWS-LC FIPS "), "{name}");
        }
    }

    #[test]
    fn a_program_whose_tls_is_not_of_the_module_does_not_start() {
        assert_eq!(module(false).is_err(), FIPS);
        assert!(tls_fits(false).unwrap_err().contains("its TLS is not"));
    }

    #[test]
    fn blake3_is_refused_by_name() {
        assert!(hash_fits("", ChunkHash::Sha256).is_ok());
        let why = hash_fits("blake3", ChunkHash::Blake3).unwrap_err();
        assert!(why.contains("KISEKI_CHUNK_HASH is \"blake3\""), "{why}");
    }
}
