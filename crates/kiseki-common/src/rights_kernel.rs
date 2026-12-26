//! Who may do what inside a tenant: the decision (`I-Acc4`; ADR-059 D1).
//!
//! Every surface asks this one decision, for every operation. It is made of
//! four small functions, and [`crate::rights`] folds them over a rights list
//! and a policy and is their only caller.
//!
//! Pure and dependency-free, so that it is verified in place under Anneal
//! (`verification/inplace_rights_kernel`).

/// Whether an entry of a list, or a statement of a policy, counts for a
/// request.
///
/// `has_right`: it names the right (and, in a policy, the name) that is asked
/// about. `names_requester`: it is for the requester's identity, for one of
/// its groups, or for every identity.
///
/// A request without an identity gets what is for anyone. What denies counts
/// for it whomever it names, since such a request cannot show that it is not
/// meant. So leaving a token out never gains anything.
#[allow(clippy::fn_params_excessive_bools)] // MIR profile: scalars only
#[must_use]
pub const fn entry_applies(
    has_identity: bool,
    for_anyone: bool,
    names_requester: bool,
    allows: bool,
    has_right: bool,
) -> bool {
    if !has_right {
        false
    } else if for_anyone {
        true
    } else if has_identity {
        names_requester
    } else {
        !allows
    }
}

/// One entry of a rights list, given what the entries after it say. So the
/// first that applies decides, and the end of the list says no.
#[must_use]
pub const fn list_step(applies: bool, allows: bool, rest: bool) -> bool {
    if applies {
        allows
    } else {
        rest
    }
}

/// What a policy says, given whether any of its statements that apply allows
/// and whether any denies. One that denies wins, and without one that allows
/// the answer is no.
#[must_use]
pub const fn policy_says(some_allows: bool, some_denies: bool) -> bool {
    some_allows && !some_denies
}

/// Whether one needed right is there.
///
/// `by_office`: the requester is the tenant's admin and the right is to change
/// rights (`I-Acc10`); nothing takes that away. `lets_through`: the namespace
/// and every directory above let the requester pass. A policy narrows and
/// never widens.
#[allow(clippy::fn_params_excessive_bools)] // MIR profile: scalars only
#[must_use]
pub const fn right_granted(
    by_office: bool,
    list_allows: bool,
    lets_through: bool,
    has_policy: bool,
    policy_allows: bool,
) -> bool {
    if by_office {
        true
    } else if !list_allows || !lets_through {
        false
    } else if has_policy {
        policy_allows
    } else {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_an_identity_only_what_is_for_anyone_gives() {
        // allows, for everybody with an identity
        assert!(!entry_applies(false, false, true, true, true));
        assert!(entry_applies(true, false, true, true, true));
        // allows, for anyone
        assert!(entry_applies(false, true, false, true, true));
        assert!(entry_applies(true, true, false, true, true));
    }

    #[test]
    fn whatever_denies_counts_without_an_identity() {
        assert!(entry_applies(false, false, false, false, true));
        assert!(!entry_applies(true, false, false, false, true));
    }

    #[test]
    fn an_entry_that_does_not_name_the_right_never_counts() {
        for bits in 0..16u8 {
            let b = |n: u8| bits & (1 << n) != 0;
            assert!(!entry_applies(b(0), b(1), b(2), b(3), false));
        }
    }

    #[test]
    fn the_first_that_applies_decides_a_list() {
        assert!(list_step(true, true, false));
        assert!(!list_step(true, false, true));
        assert!(list_step(false, false, true));
        assert!(!list_step(false, true, false));
    }

    #[test]
    fn one_that_denies_wins_in_a_policy() {
        assert!(policy_says(true, false));
        assert!(!policy_says(true, true));
        assert!(!policy_says(false, false));
        assert!(!policy_says(false, true));
    }

    #[test]
    fn a_policy_only_narrows_and_nothing_takes_the_office_away() {
        for bits in 0..8u8 {
            let b = |n: u8| bits & (1 << n) != 0;
            let without = right_granted(b(0), b(1), b(2), false, false);
            for policy in [false, true] {
                assert!(!right_granted(b(0), b(1), b(2), true, policy) || without);
            }
        }
        assert!(right_granted(true, false, false, true, false));
        assert!(right_granted(false, true, true, true, true));
        assert!(!right_granted(false, true, true, true, false));
        assert!(!right_granted(false, true, false, false, true));
        assert!(!right_granted(false, false, true, false, true));
    }
}
