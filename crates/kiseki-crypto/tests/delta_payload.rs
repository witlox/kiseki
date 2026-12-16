#![allow(clippy::unwrap_used, clippy::expect_used)]
//! GH #332 phase 4 (I-K3, ADR-003 Rev 2): a delta payload is sealed under
//! a DEK derived from the system master key and a per-delta CSPRNG
//! secret, the secret wrapped under the tenant KEK in the payload's own
//! envelope. The log stores the sealed bytes; only a holder of the
//! tenant KEK (and the master key) can read them.

use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::aead::Aead;
use kiseki_crypto::delta_payload::{open_delta_payload, parse_sealed_delta, seal_delta_payload};
use kiseki_crypto::keys::{SystemMasterKey, TenantKek};
use kiseki_crypto::object_key::{derive_object_dek_and_nonce, ObjectSecret};

const NAME: &[u8] = b"quarterly-results-draft.xlsx";

fn master(b: u8, e: u64) -> SystemMasterKey {
    SystemMasterKey::new([b; 32], KeyEpoch(e))
}

fn kek(b: u8, e: u64) -> TenantKek {
    TenantKek::new([b; 32], KeyEpoch(e))
}

#[test]
fn sealed_payload_round_trips_and_hides_the_plaintext() {
    let aead = Aead::new();
    let sealed = seal_delta_payload(&aead, &master(9, 2), &kek(5, 3), NAME).unwrap();
    assert!(
        !sealed.windows(NAME.len()).any(|w| w == NAME),
        "the sealed payload contains the plaintext"
    );
    let header = parse_sealed_delta(&sealed).unwrap();
    assert_eq!(header.system_epoch, KeyEpoch(2));
    assert_eq!(header.tenant_epoch, KeyEpoch(3));
    assert_eq!(
        open_delta_payload(&aead, &master(9, 2), &kek(5, 3), &sealed).unwrap(),
        NAME
    );
}

/// I-K3: the system DEK cannot be derived without the tenant KEK. Holding
/// the master key, or another tenant's KEK, opens nothing.
#[test]
fn neither_the_master_key_alone_nor_another_tenants_kek_opens_it() {
    let aead = Aead::new();
    let sealed = seal_delta_payload(&aead, &master(9, 1), &kek(5, 1), NAME).unwrap();
    assert!(open_delta_payload(&aead, &master(9, 1), &kek(6, 1), &sealed).is_err());
    assert!(open_delta_payload(&aead, &master(8, 1), &kek(5, 1), &sealed).is_err());
}

/// I-K7: a fresh secret and object id per seal, so equal plaintexts give
/// unrelated ciphertexts (deltas are not deduplicated).
#[test]
fn equal_plaintexts_seal_differently() {
    let aead = Aead::new();
    let a = seal_delta_payload(&aead, &master(9, 1), &kek(5, 1), NAME).unwrap();
    let b = seal_delta_payload(&aead, &master(9, 1), &kek(5, 1), NAME).unwrap();
    assert_ne!(a, b);
    assert_ne!(
        parse_sealed_delta(&a).unwrap().object_id,
        parse_sealed_delta(&b).unwrap().object_id
    );
}

/// No migration: an unsealed (Rev 1 plaintext) payload is refused, never
/// passed through; so is any tampering.
#[test]
fn unsealed_or_tampered_payloads_are_refused() {
    let aead = Aead::new();
    assert!(parse_sealed_delta(NAME).is_err());
    assert!(parse_sealed_delta(&[]).is_err());
    assert!(open_delta_payload(&aead, &master(9, 1), &kek(5, 1), NAME).is_err());

    let sealed = seal_delta_payload(&aead, &master(9, 1), &kek(5, 1), NAME).unwrap();
    for i in [0, 5, 30, sealed.len() - 1] {
        let mut t = sealed.clone();
        t[i] ^= 1;
        assert!(
            open_delta_payload(&aead, &master(9, 1), &kek(5, 1), &t).is_err(),
            "tampering at byte {i} was not detected"
        );
    }
}

#[test]
fn empty_plaintext_is_sealed_too() {
    let aead = Aead::new();
    let sealed = seal_delta_payload(&aead, &master(9, 1), &kek(5, 1), b"").unwrap();
    assert!(parse_sealed_delta(&sealed).is_ok());
    assert_eq!(
        open_delta_payload(&aead, &master(9, 1), &kek(5, 1), &sealed).unwrap(),
        Vec::<u8>::new()
    );
}

/// I-K3 as a property, not an API refusal: whoever holds the master key
/// but not the tenant KEK has the object id and every clear header byte,
/// yet derives no DEK that opens the payload, whatever secret it guesses.
#[test]
fn the_master_key_holder_cannot_derive_the_dek() {
    let aead = Aead::new();
    let m = master(9, 1);
    let sealed = seal_delta_payload(&aead, &m, &kek(5, 1), NAME).unwrap();
    let header = parse_sealed_delta(&sealed).unwrap();
    // Prefix (28) and wrapped secret (68) are clear; the rest is AEAD.
    let (prefix, rest) = (&sealed[..28], &sealed[28 + 68..]);
    for guess in [[0u8; 32], [0xff; 32], [5u8; 32]] {
        let (dek, nonce) =
            derive_object_dek_and_nonce(&m, &header.object_id, &ObjectSecret::from_bytes(guess))
                .unwrap();
        assert!(
            aead.open(&dek, &nonce, rest, prefix).is_err(),
            "a DEK derived without the tenant-wrapped secret opened the payload"
        );
    }
}
