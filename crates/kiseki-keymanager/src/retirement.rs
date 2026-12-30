//! Retiring epochs of the system key (ADR-003 Rev 3, "Retiring an epoch").
//!
//! A rotation leaves what is stored under its old epoch. A cluster admin asks
//! that nothing needs the old epochs any more, and the storage nodes hear of it
//! with the current epoch. The entry here is only the request: it destroys no
//! key, and to begin or cancel one leaves every epoch usable.

use serde::{Deserialize, Serialize};

/// What a cluster admin asked for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retirement {
    /// Tells it from an earlier one that was cancelled.
    pub id: uuid::Uuid,
    /// This epoch and all before it.
    pub up_to: u64,
    /// The admin's identity.
    pub by: String,
    /// Why.
    pub reason: String,
    /// The leader's clock when it was asked for, ms since the epoch.
    pub at_ms: u64,
}

/// Whether `wanted` takes the place of `ongoing`, where `current` is the
/// current epoch and `first` the earliest that there is.
///
/// # Errors
/// Why not.
pub fn may_begin(
    wanted: &Retirement,
    ongoing: Option<&Retirement>,
    first: u64,
    current: u64,
) -> Result<(), String> {
    if wanted.up_to >= current {
        return Err(format!(
            "epoch {} is not before the current one, {current}: rotate the key first",
            wanted.up_to
        ));
    }
    if wanted.up_to < first {
        return Err(format!(
            "there is no epoch up to {}: the first is {first}",
            wanted.up_to
        ));
    }
    // One that goes further takes in what the other was for.
    if let Some(ongoing) = ongoing.filter(|o| o.up_to >= wanted.up_to) {
        return Err(format!(
            "the epochs up to {} are being retired already: retirement {}",
            ongoing.up_to, ongoing.id
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up_to(up_to: u64) -> Retirement {
        Retirement {
            id: uuid::Uuid::from_u128(u128::from(up_to)),
            up_to,
            by: "CN=ops".into(),
            reason: "a laptop was lost".into(),
            at_ms: 1,
        }
    }

    #[test]
    fn only_what_is_before_the_current_epoch_can_be_retired() {
        assert_eq!(may_begin(&up_to(2), None, 1, 3), Ok(()));
        let why = may_begin(&up_to(3), None, 1, 3).unwrap_err();
        assert!(why.contains("rotate the key first"), "{why}");
        assert!(may_begin(&up_to(4), None, 1, 3).is_err());
        let why = may_begin(&up_to(1), None, 2, 3).unwrap_err();
        assert!(why.contains("the first is 2"), "{why}");
    }

    #[test]
    fn a_second_one_has_to_go_further() {
        let ongoing = up_to(2);
        assert!(may_begin(&up_to(1), Some(&ongoing), 1, 4).is_err());
        // Whoever has lost the id hears it again.
        let why = may_begin(&up_to(2), Some(&ongoing), 1, 4).unwrap_err();
        assert!(why.contains(&ongoing.id.to_string()), "{why}");
        assert_eq!(may_begin(&up_to(3), Some(&ongoing), 1, 4), Ok(()));
    }
}
