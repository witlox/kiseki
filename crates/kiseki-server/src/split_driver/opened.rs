//! Whether every node has opened the new shard of a split (ADR-033 §3b).
//!
//! A node that cannot open a shard of the map ends, and ends again at each start. So a split
//! that some node cannot open must not begin.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::ShardId;
use kiseki_proto::v1 as pb;

use crate::cluster_control::hold_registry::ControlRaftRegistry;

/// How often a node is asked that has not said yes.
const ASK_EVERY: Duration = Duration::from_millis(500);

/// So long an answer may take.
const ANSWER_WITHIN: Duration = Duration::from_millis(900);

/// A node that has said nothing for so long since the split was reserved is away, or of an
/// older version. The split does not wait for it any longer.
const AWAY_AFTER: Duration = Duration::from_secs(10);

/// What the other nodes have said about the new shard of one split.
#[derive(Debug, Default)]
pub(super) struct Opened {
    said: BTreeMap<u64, bool>,
    /// When they were asked last, since the split was seen.
    asked: Option<Duration>,
}

impl Opened {
    /// The nodes of `others` that the split has to wait for, `waited` after it was seen. One
    /// that has said that it has not opened the shard must say that it has: an answer that is
    /// lost afterwards does not make it one that is away.
    pub(super) fn missing(&self, others: &[u64], waited: Duration) -> Vec<u64> {
        let missing = others.iter().filter(|node| match self.said.get(node) {
            Some(opened) => !opened,
            None => waited < AWAY_AFTER,
        });
        missing.copied().collect()
    }

    /// Note what a node answered. A yes stays: what was opened is opened again after a restart.
    fn hear(&mut self, node: u64, opened: bool) {
        *self.said.entry(node).or_default() |= opened;
    }

    /// Ask those of `others` that have not said yes, all at the same time, if it is time to.
    pub(super) async fn ask(
        &mut self,
        registry: &Arc<ControlRaftRegistry>,
        new: ShardId,
        others: &[u64],
        waited: Duration,
    ) {
        if self.asked.is_some_and(|last| waited < last + ASK_EVERY) {
            return;
        }
        self.asked = Some(waited);
        let not_yet = others.iter().filter(|n| self.said.get(n) != Some(&true));
        let asked = not_yet.map(|&node| async move {
            let asked = tokio::time::timeout(ANSWER_WITHIN, has_shard(registry, node, new));
            (node, asked.await)
        });
        for (node, answer) in futures::future::join_all(asked).await {
            match answer {
                Ok(Ok(opened)) => self.hear(node, opened),
                Ok(Err(e)) => {
                    tracing::debug!(node, shard_id = %new.0, error = e.message(), "split: a node does not say whether it has the new shard");
                }
                Err(_) => {
                    tracing::debug!(node, shard_id = %new.0, "split: a node takes too long to say whether it has the new shard");
                }
            }
        }
    }
}

async fn has_shard(
    registry: &ControlRaftRegistry,
    node: u64,
    shard: ShardId,
) -> Result<bool, tonic::Status> {
    let mut there = registry.connect(node).await?;
    let shard_id = shard.0.as_bytes().to_vec();
    let answer = there.has_shard(pb::HasShardRequest { shard_id }).await?;
    Ok(answer.into_inner().open)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One lost answer must not let a split begin that a node cannot open.
    #[test]
    fn who_said_not_yet_has_to_say_yes() {
        let mut opened = Opened::default();
        let missing = |opened: &Opened, secs| opened.missing(&[2, 3, 4], Duration::from_secs(secs));
        assert_eq!(missing(&opened, 0), [2, 3, 4]);
        assert_eq!(missing(&opened, 9), [2, 3, 4]);
        assert_eq!(missing(&opened, 10), [0; 0], "all are away");
        opened.hear(2, false);
        opened.hear(3, true);
        assert_eq!(missing(&opened, 0), [2, 4]);
        assert_eq!(missing(&opened, 30), [2]);
        opened.hear(3, false);
        assert_eq!(missing(&opened, 30), [2], "it had it");
        opened.hear(2, true);
        assert_eq!(missing(&opened, 9), [4]);
        assert_eq!(missing(&opened, 10), [0; 0]);
        assert_eq!(opened.missing(&[], Duration::ZERO), [0; 0]);
    }
}
