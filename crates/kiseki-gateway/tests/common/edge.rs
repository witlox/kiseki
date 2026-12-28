//! A protocol's edge that records, with a switch for what the tenant wants.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use kiseki_audit::operations::recorder::Recorder;
use kiseki_audit::operations::{Record, Surface};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_gateway::recording::{Demand, Demands, Edge};

#[derive(Default)]
pub struct Switch {
    pub reads: AtomicBool,
    pub first: AtomicBool,
}

#[async_trait::async_trait]
impl Demands for Switch {
    async fn of(&self, _: OrgId) -> Demand {
        Demand {
            first: self.first.load(Ordering::SeqCst),
            reads: self.reads.load(Ordering::SeqCst),
        }
    }

    async fn reads_in(&self, _: OrgId, _: NamespaceId) -> bool {
        false
    }
}

/// The records of one node, which nobody sends on.
pub struct Records {
    pub switch: Arc<Switch>,
    pub recorder: Arc<Recorder>,
}

impl Records {
    pub fn new() -> Self {
        Self {
            switch: Arc::default(),
            recorder: Recorder::new(1000, 1, 0, || 5),
        }
    }

    pub fn edge(&self, of: Surface) -> Arc<Edge> {
        let (recorder, switch) = (Arc::clone(&self.recorder), Arc::clone(&self.switch));
        let keys = crate::hydrate::tenant_keys();
        Arc::new(Edge::new(of, recorder, switch as _, keys))
    }

    pub fn reads(&self, on: bool) {
        self.switch.reads.store(on, Ordering::SeqCst);
    }

    pub fn first(&self, on: bool) {
        self.switch.first.store(on, Ordering::SeqCst);
    }

    /// Those since the last call.
    pub fn take(&self) -> Vec<Record> {
        let taken = self.recorder.take();
        assert_eq!(taken.lost, []);
        taken.records
    }

    /// Wait until a request says that it has to be recorded first, and tell no audit log.
    pub async fn nobody_records(&self) {
        let asks = async {
            while self.recorder.take().begun.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        };
        let within = std::time::Duration::from_secs(30);
        let asked = tokio::time::timeout(within, asks).await;
        asked.expect("no request asked to be recorded first");
    }
}
