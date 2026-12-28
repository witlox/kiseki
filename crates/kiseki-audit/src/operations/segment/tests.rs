use proptest::prelude::*;

use super::*;
use crate::operations::tests::{any_records, record, tenant};

/// Tenant 1's of `records`.
fn of_one(records: Vec<Record>) -> Vec<Record> {
    let mut records = records;
    records.retain(|r| r.tenant == tenant(1));
    records
}

const HEAD: Head = Head {
    node: NodeId(3),
    tenant: OrgId(uuid::Uuid::from_u128(1)),
};

fn read(bytes: &[u8]) -> Result<Segment, NotASegment> {
    Segment::decode(bytes.into())
}

proptest! {
    /// What goes in comes out, and the same bytes every time.
    #[test]
    fn records_come_back(records in any_records()) {
        let records = of_one(records);
        let bytes = encode(HEAD, &records).unwrap();
        prop_assert_eq!(&bytes, &encode(HEAD, &records).unwrap());
        let segment = read(&bytes).unwrap();
        prop_assert_eq!(segment.head(), &HEAD);
        prop_assert_eq!(segment.count(), records.len() as u64);
        prop_assert_eq!(segment.records(tenant(1)).unwrap(), records);
    }

    /// Damage is told, or changes nothing that is read; it never makes anything fall over.
    #[test]
    fn damage_does_no_harm(records in any_records(), at: prop::sample::Index, bit in 0..8_u32, end: prop::sample::Index) {
        let bytes = encode(HEAD, &of_one(records)).unwrap();
        let short = read(&bytes[..end.index(bytes.len())]).and_then(|s| s.records(tenant(1)));
        prop_assert!(short.is_err());
        let mut other = bytes.clone();
        other[at.index(bytes.len())] ^= 1 << bit;
        prop_assert_ne!(hash(&other), hash(&bytes));
        if let Ok(segment) = read(&other) {
            let _ = segment.records(segment.head().tenant);
        }
    }
}

#[test]
fn a_tenant_gets_nothing_of_another() {
    let bytes = encode(HEAD, &[record(1)]).unwrap();
    let segment = read(&bytes).unwrap();
    assert_eq!(segment.records(tenant(1)).unwrap().len(), 1);
    assert_eq!(
        segment.records(tenant(2)),
        Err(NotASegment("it is another tenant's"))
    );
    let other = Record {
        tenant: tenant(2),
        ..record(2)
    };
    assert_eq!(
        encode(HEAD, &[record(1), other]),
        Err(NotASegment("a record of another tenant"))
    );
}

#[test]
fn records_out_of_order_are_refused() {
    assert!(encode(HEAD, &[record(2), record(1)]).is_err());
}

#[test]
fn records_that_are_said_to_be_huge_are_not_unpacked() {
    let mut segment = read(&encode(HEAD, &[record(1)]).unwrap()).unwrap();
    segment.stored.plain = u64::MAX;
    assert_eq!(
        segment.records(tenant(1)),
        Err(NotASegment("the records are too large"))
    );
}

/// Nine in ten are reads of a thousand objects: the load of the parity file's table.
#[test]
fn records_take_little_room() {
    let records: Vec<_> = (1..20_000_u64)
        .map(|n| Record {
            at_ms: 1_700_000_000_000 + n / 27,
            operation: if n % 10 == 0 {
                Operation::Write
            } else {
                Operation::Read
            },
            object: Some(CompositionId(uuid::Uuid::from_u128(
                u128::from(n * n % 1000) << 64 | 0x9e37_79b9,
            ))),
            ..record(n)
        })
        .collect();
    let bytes = encode(HEAD, &records).unwrap().len();
    assert!(
        bytes < records.len() * 12,
        "{} bytes each",
        bytes / records.len()
    );
}
