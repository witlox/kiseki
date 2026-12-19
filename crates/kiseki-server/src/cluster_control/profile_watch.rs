//! The deployment profile is per cluster (owner decision, 2026-12-19). The
//! control plane records it once, from the first leader to see none; every
//! node compares its own `KISEKI_PROFILE` with the recorded one and stops
//! on a mismatch, so no node runs a weaker profile than its cluster.

use std::sync::Arc;

use kiseki_common::profile::Profile;

use super::{ControlCommand, OpenRaftControlStore};

/// What a node does about the cluster profile on one tick (pure).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProfileAction {
    /// The recorded profile is this node's: nothing more to check.
    Agrees,
    /// Nothing is recorded and this node leads: record its profile.
    Record,
    /// The recorded profile differs from this node's: stop.
    Mismatch(String),
    /// Nothing recorded yet, and this node does not lead.
    Wait,
}

pub(crate) fn profile_action(recorded: Option<&str>, own: Profile, leads: bool) -> ProfileAction {
    match recorded {
        Some(p) if p == own.name() => ProfileAction::Agrees,
        Some(p) => ProfileAction::Mismatch(format!(
            "this node runs KISEKI_PROFILE={} but the cluster's profile is {p}; a node may \
             not run a different profile from its cluster",
            own.name()
        )),
        None if leads => ProfileAction::Record,
        None => ProfileAction::Wait,
    }
}

const TICK: std::time::Duration = std::time::Duration::from_millis(500);

/// Watch the recorded cluster profile until it agrees with `own`; record
/// it if this node leads and none is recorded; exit on a mismatch.
pub(crate) fn spawn_cluster_profile_watch(
    node_id: u64,
    own: Profile,
    control: Arc<OpenRaftControlStore>,
    handle: &tokio::runtime::Handle,
) {
    handle.spawn(async move {
        loop {
            let recorded = control.state().cluster_profile().await;
            let leads = control.raft().current_leader().await == Some(node_id);
            match profile_action(recorded.as_deref(), own, leads) {
                ProfileAction::Agrees => {
                    tracing::info!(profile = own.name(), "cluster profile agrees");
                    return;
                }
                ProfileAction::Mismatch(why) => {
                    tracing::error!(node = node_id, "{why}; exiting");
                    std::process::exit(1);
                }
                ProfileAction::Record => {
                    let cmd = ControlCommand::SetClusterProfile {
                        profile: own.name().to_owned(),
                    };
                    if let Err(e) = control.submit(cmd).await {
                        tracing::debug!(error = %e, "recording the cluster profile; retrying");
                    }
                }
                ProfileAction::Wait => {}
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_stops_unless_its_profile_is_the_clusters() {
        use Profile::{Dev, Production, Test};
        assert_eq!(
            profile_action(Some("test"), Test, false),
            ProfileAction::Agrees
        );
        assert_eq!(
            profile_action(Some("production"), Production, true),
            ProfileAction::Agrees
        );
        for (recorded, own) in [("production", Dev), ("test", Production), ("dev", Test)] {
            assert!(
                matches!(
                    profile_action(Some(recorded), own, true),
                    ProfileAction::Mismatch(_)
                ),
                "{recorded} cluster, {own:?} node"
            );
        }
        assert_eq!(profile_action(None, Test, true), ProfileAction::Record);
        assert_eq!(profile_action(None, Test, false), ProfileAction::Wait);
    }
}
