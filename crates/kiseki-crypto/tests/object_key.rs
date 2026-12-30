#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! GH #332 phase 2: ADR-003 Rev 2's two-stage derivation and ADR-044
//! rev 3's tenant root, in `kiseki-crypto`.
//!
//! `sys_key = HKDF(master[e], object_id)`, then
//! `DEK = HKDF(sys_key || object_secret, object_id)`. Neither input alone
//! yields a DEK. A chunk's secret is a keyed hash of its plaintext under
//! a scope key derived from the tenant root (default) or from a public
//! constant (opt-in cross-tenant dedup).

use kiseki_common::ids::ChunkId;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::aead::Aead;
use kiseki_crypto::envelope::seal_envelope;
use kiseki_crypto::keys::{SystemMasterKey, TenantKek};
use kiseki_crypto::object_key::{
    chunk_scope_key, chunk_secret_with, derive_object_dek_and_nonce, open_object, packed_key,
    packed_len, seal_object, tenant_dedup_key, unwrap_object_secret, wrap_object_secret,
    wrap_packed_secret, wrapped_secret_epoch, ChunkScope, HashProfile, ObjectSecret, TenantRoot,
};

fn master(b: u8, e: u64) -> SystemMasterKey {
    SystemMasterKey::new([b; 32], KeyEpoch(e))
}

/// ADR-003 Rev 2: the secret is stored only wrapped under the tenant KEK,
/// bound to its object id. The wrap names the KEK epoch it needs; a wrong
/// KEK, a wrong object id, or a tampered blob gives no secret.
#[test]
fn object_secret_wrap_is_bound_to_the_kek_and_the_object_id() {
    let aead = Aead::new();
    let kek = TenantKek::new([5u8; 32], KeyEpoch(3));
    let secret = ObjectSecret::from_bytes([1u8; 32]);
    let wrapped = wrap_object_secret(&aead, &kek, &ID.0, &secret).unwrap();

    assert!(
        !wrapped.windows(32).any(|w| w == secret.as_bytes()),
        "the wrapped blob contains the secret in the clear"
    );
    assert_eq!(wrapped_secret_epoch(&wrapped).unwrap(), KeyEpoch(3));
    let back = unwrap_object_secret(&aead, &kek, &ID.0, &wrapped).unwrap();
    assert_eq!(back.as_bytes(), secret.as_bytes());

    let other_kek = TenantKek::new([6u8; 32], KeyEpoch(3));
    assert!(unwrap_object_secret(&aead, &other_kek, &ID.0, &wrapped).is_err());
    let other_epoch = TenantKek::new([5u8; 32], KeyEpoch(4));
    assert!(unwrap_object_secret(&aead, &other_epoch, &ID.0, &wrapped).is_err());
    assert!(
        unwrap_object_secret(&aead, &kek, &[8u8; 32], &wrapped).is_err(),
        "a wrapped secret moved to another object unwrapped"
    );
    let mut tampered = wrapped.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    assert!(unwrap_object_secret(&aead, &kek, &ID.0, &tampered).is_err());
    assert!(wrapped_secret_epoch(&wrapped[..4]).is_err());
}

/// ADR-044 C3: that a chunk is compressed, and how long it is stored, is under the tenant's key.
/// Whoever keeps the reference can neither say it, nor take it away, nor change the length.
#[test]
fn a_reference_says_that_its_chunk_is_compressed_and_only_the_tenant_can() {
    let aead = Aead::new();
    let kek = TenantKek::new([5u8; 32], KeyEpoch(3));
    let secret = ObjectSecret::from_bytes([1u8; 32]);
    let plain = wrap_object_secret(&aead, &kek, &ID.0, &secret).unwrap();
    let packed = wrap_packed_secret(&aead, &kek, &ID.0, &secret, 8192).unwrap();
    assert_eq!(packed_len(&plain), None);
    assert_eq!(packed_len(&packed), Some(8192));
    assert_eq!(wrapped_secret_epoch(&packed).unwrap(), KeyEpoch(3));
    let opened = |wrapped: &[u8]| unwrap_object_secret(&aead, &kek, &ID.0, wrapped);
    assert_eq!(opened(&packed).unwrap().as_bytes(), secret.as_bytes());

    let mut said = plain.clone();
    said.extend(8192u32.to_le_bytes());
    assert!(opened(&said).is_err(), "said of a chunk that is not");
    assert!(opened(&packed[..plain.len()]).is_err(), "taken away");
    let mut longer = packed.clone();
    longer[plain.len()] ^= 1;
    assert!(opened(&longer).is_err(), "another length");
    for len in [plain.len() + 1, plain.len() + 3, plain.len() + 5] {
        let mut cut = packed.clone();
        cut.resize(len, 0);
        assert_eq!(packed_len(&cut), None);
        assert!(wrapped_secret_epoch(&cut).is_err() && opened(&cut).is_err());
    }
}

/// ADR-044 C2: its id and its secret are of keys of their own.
#[test]
fn compressed_chunks_have_keys_of_their_own() {
    let keys = [[1u8; 32], [2u8; 32]].map(|key| (key, *packed_key(&key).unwrap()));
    let all: std::collections::BTreeSet<_> = keys.iter().flat_map(|(a, b)| [*a, *b]).collect();
    assert_eq!(all.len(), 4);
}

const ID: ChunkId = ChunkId([7u8; 32]);

/// I-K4's derivation half: the master key alone opens nothing, and the
/// object secret alone opens nothing; both together do.
#[test]
fn neither_the_master_key_nor_the_object_secret_alone_opens_an_object() {
    let aead = Aead::new();
    let secret = ObjectSecret::from_bytes([1u8; 32]);
    let env = seal_object(&aead, &master(9, 1), &ID, &secret, b"tenant data").unwrap();

    assert_eq!(
        open_object(&aead, &master(9, 1), &secret, &env).unwrap(),
        b"tenant data"
    );
    // Right master key, wrong secret (an attacker holding only the
    // master key must guess the secret).
    for wrong in [[0u8; 32], [2u8; 32]] {
        assert!(
            open_object(&aead, &master(9, 1), &ObjectSecret::from_bytes(wrong), &env).is_err(),
            "opened with the master key and a wrong object secret"
        );
    }
    // Right secret, wrong master key.
    assert!(
        open_object(&aead, &master(8, 1), &secret, &env).is_err(),
        "opened with the object secret and a wrong master key"
    );
}

/// The DEK is a function of both secret inputs.
#[test]
fn the_dek_depends_on_the_object_secret_and_the_master_key() {
    let s1 = ObjectSecret::from_bytes([1u8; 32]);
    let s2 = ObjectSecret::from_bytes([2u8; 32]);
    let (d1, n1) = derive_object_dek_and_nonce(&master(9, 1), &ID.0, &s1).unwrap();
    let (d2, n2) = derive_object_dek_and_nonce(&master(9, 1), &ID.0, &s2).unwrap();
    let (d3, _) = derive_object_dek_and_nonce(&master(8, 1), &ID.0, &s1).unwrap();
    assert_ne!(*d1, *d2, "the object secret does not reach the DEK");
    assert_ne!(n1, n2, "the object secret does not reach the nonce");
    assert_ne!(*d1, *d3, "the master key does not reach the DEK");
    // Deterministic: convergent encryption needs it (ADR-044).
    let (again, n_again) = derive_object_dek_and_nonce(&master(9, 1), &ID.0, &s1).unwrap();
    assert_eq!((*again, n_again), (*d1, n1));
}

/// Per-tenant dedup (the default): one tenant's identical content
/// converges to one secret and one ciphertext; another tenant's does not.
/// Opt-in cross-tenant scope converges across tenants. Both hash
/// profiles (BLAKE3 default, FIPS HMAC/HKDF) behave the same.
#[test]
fn chunk_secrets_converge_within_their_scope_only() {
    let (ra, rb) = (
        TenantRoot::from_bytes([3u8; 32]),
        TenantRoot::from_bytes([4u8; 32]),
    );
    for profile in [HashProfile::Blake3, HashProfile::Fips] {
        let ka = chunk_scope_key(profile, ChunkScope::Tenant(&ra));
        let kb = chunk_scope_key(profile, ChunkScope::Tenant(&rb));
        let kx = chunk_scope_key(profile, ChunkScope::CrossTenant);
        let pt = b"same content";
        let a1 = chunk_secret_with(profile, &ka, pt);
        let a2 = chunk_secret_with(profile, &ka, pt);
        let b1 = chunk_secret_with(profile, &kb, pt);
        assert_eq!(a1.as_bytes(), a2.as_bytes(), "{profile:?}: not convergent");
        assert_ne!(
            a1.as_bytes(),
            b1.as_bytes(),
            "{profile:?}: tenants share secrets"
        );
        assert_ne!(
            chunk_secret_with(profile, &ka, b"other").as_bytes(),
            a1.as_bytes(),
            "{profile:?}: secret ignores content"
        );
        assert_eq!(
            chunk_secret_with(profile, &kx, pt).as_bytes(),
            chunk_secret_with(
                profile,
                &chunk_scope_key(profile, ChunkScope::CrossTenant),
                pt
            )
            .as_bytes(),
            "{profile:?}: cross-tenant scope is not shared"
        );
        assert_ne!(
            *ka, *kx,
            "{profile:?}: tenant scope equals cross-tenant scope"
        );
    }
    let (ka, kb) = (
        chunk_scope_key(HashProfile::Blake3, ChunkScope::Tenant(&ra)),
        chunk_scope_key(HashProfile::Fips, ChunkScope::Tenant(&ra)),
    );
    assert_ne!(*ka, *kb, "the two profiles derive the same scope key");

    // Convergent ciphertext for the same tenant and content.
    let aead = Aead::new();
    let s = chunk_secret_with(
        HashProfile::Blake3,
        &chunk_scope_key(HashProfile::Blake3, ChunkScope::Tenant(&ra)),
        b"x",
    );
    let e1 = seal_object(&aead, &master(9, 1), &ID, &s, b"x").unwrap();
    let e2 = seal_object(&aead, &master(9, 1), &ID, &s, b"x").unwrap();
    assert_eq!(e1, e2, "same tenant and content gave different ciphertext");
}

/// #110 / ADR-044 rev 3: the dedup key hangs off the tenant root, so it
/// is stable across master-key rotation and differs per tenant.
#[test]
fn dedup_key_comes_from_the_tenant_root() {
    let (ra, rb) = (
        TenantRoot::from_bytes([3u8; 32]),
        TenantRoot::from_bytes([4u8; 32]),
    );
    assert_eq!(*tenant_dedup_key(&ra), *tenant_dedup_key(&ra));
    assert_ne!(*tenant_dedup_key(&ra), *tenant_dedup_key(&rb));
    // Domain separation from the chunk-secret scope key.
    assert_ne!(
        *tenant_dedup_key(&ra),
        *chunk_scope_key(HashProfile::Blake3, ChunkScope::Tenant(&ra))
    );
    assert_ne!(
        *tenant_dedup_key(&ra),
        *chunk_scope_key(HashProfile::Fips, ChunkScope::Tenant(&ra))
    );
}

/// No migration (owner, 2026-12-16): a Rev 1 envelope is refused under
/// Rev 2, never misread.
#[test]
fn a_rev1_envelope_does_not_open_under_rev2() {
    let aead = Aead::new();
    let rev1 = seal_envelope(&aead, &master(9, 1), &ID, b"old").unwrap();
    for s in [[0u8; 32], [1u8; 32]] {
        assert!(open_object(&aead, &master(9, 1), &ObjectSecret::from_bytes(s), &rev1).is_err());
    }
}

/// Delta payloads get a fresh CSPRNG secret and object id (`I-K7`).
#[test]
fn random_secrets_and_object_ids_do_not_repeat() {
    let a = ObjectSecret::random().unwrap();
    let b = ObjectSecret::random().unwrap();
    assert_ne!(a.as_bytes(), b.as_bytes());
    assert_ne!(
        kiseki_crypto::object_key::random_object_id().unwrap(),
        kiseki_crypto::object_key::random_object_id().unwrap()
    );
}
