//! The telemetry that is served (I-WA5, ADR-021 §12): what a tenant uses of its own share of the
//! memory for unstored files. Nothing here is computed from another tenant's use, and all events
//! have one size.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use kiseki_common::ids::OrgId;
use kiseki_proto::v1::telemetry_event::Body;
use kiseki_proto::v1::{
    telemetry_subscription_op::Action, BackpressureSeverity, BackpressureSignal, HeadroomBucket,
    QosHeadroom, RetryAfterBucket, TelemetryChannel, TelemetryEvent, TelemetrySubscriptionOp,
};
use prost::Message;
use tokio::sync::watch;
use tonic::Status;

/// What tenants hold of the memory for unstored files, and what one of them gets.
pub trait OwnUse: Send + Sync {
    /// The bytes that each of `tenants` holds itself.
    fn held_by(&self, tenants: &[OrgId]) -> Vec<u64>;
    /// The bytes that one tenant gets.
    fn share(&self) -> u64;
}

/// Set once by the runtime, when the gateway is there.
pub type OwnUseSlot = Arc<OnceLock<Arc<dyn OwnUse>>>;

/// How much of its share a tenant uses, as coarse as it is told.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Level {
    /// Below half.
    Ample,
    /// From half.
    Moderate,
    /// From three quarters.
    Tight,
    /// From 95 %.
    Exhausted,
}

impl Level {
    /// Of `held` bytes of `share`.
    #[must_use]
    pub fn of(held: u64, share: u64) -> Self {
        let (held, share) = (u128::from(held) * 100, u128::from(share));
        match () {
            () if held >= share * 95 => Self::Exhausted,
            () if held >= share * 75 => Self::Tight,
            () if held >= share * 50 => Self::Moderate,
            () => Self::Ample,
        }
    }
}

/// A channel that is served.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Channel {
    /// Whether to slow down.
    Backpressure,
    /// What is left.
    QosHeadroom,
}

impl Channel {
    /// The channels that a request names, each once.
    ///
    /// # Errors
    /// It names none, or one that is not served, or does not add them.
    #[allow(clippy::result_large_err)] // tonic::Status is large by design
    pub fn asked(op: Option<&TelemetrySubscriptionOp>) -> Result<Vec<Self>, Status> {
        let op = op.filter(|op| op.action == Action::Add as i32 && !op.channels.is_empty());
        let op = op.ok_or_else(|| Status::invalid_argument("name the channels to add"))?;
        let mut channels = Vec::new();
        for channel in &op.channels {
            let channel = match TelemetryChannel::try_from(*channel) {
                Ok(TelemetryChannel::Backpressure) => Self::Backpressure,
                Ok(TelemetryChannel::QosHeadroom) => Self::QosHeadroom,
                _ => {
                    return Err(Status::unimplemented(
                        "this telemetry channel is not served",
                    ))
                }
            };
            if !channels.contains(&channel) {
                channels.push(channel);
            }
        }
        Ok(channels)
    }

    /// What it says of `level`.
    #[must_use]
    pub fn event(self, level: Level) -> TelemetryEvent {
        use BackpressureSeverity as Severity;
        let (channel, body) = match self {
            Self::Backpressure => {
                let (severity, retry_after) = match level {
                    Level::Ample | Level::Moderate => (Severity::Ok, RetryAfterBucket::Lt50ms),
                    Level::Tight => (Severity::Soft, RetryAfterBucket::RetryAfterBucket2501000ms),
                    Level::Exhausted => (Severity::Hard, RetryAfterBucket::RetryAfterBucket110s),
                };
                let body = Body::Backpressure(BackpressureSignal {
                    pool: None,
                    severity: severity.into(),
                    retry_after: retry_after.into(),
                });
                (TelemetryChannel::Backpressure, body)
            }
            Self::QosHeadroom => {
                let headroom = match level {
                    Level::Ample => HeadroomBucket::Ample,
                    Level::Moderate => HeadroomBucket::Moderate,
                    Level::Tight => HeadroomBucket::Tight,
                    Level::Exhausted => HeadroomBucket::Exhausted,
                };
                let headroom = headroom.into();
                let body = Body::QosHeadroom(QosHeadroom { headroom });
                (TelemetryChannel::QosHeadroom, body)
            }
        };
        emit_bucketed_response(TelemetryEvent {
            channel: channel.into(),
            body: Some(body),
            padding: Vec::new(),
        })
    }
}

/// `event`, padded to one of the sizes of ADR-021 §8.
fn emit_bucketed_response(mut event: TelemetryEvent) -> TelemetryEvent {
    // The padding's tag and its length, in one byte each: no event is near 128 bytes.
    let bare = event.encoded_len() + 2;
    let size = crate::telemetry_budget_kernel::select_telemetry_size_bucket(bare as u64);
    let size = usize::try_from(size).unwrap_or(bare);
    event.padding = vec![0; size.saturating_sub(bare)];
    event
}

/// One look at the memory each second, for all that have a subscription.
pub type Sample = Arc<HashMap<OrgId, Level>>;

/// Where the samples come from, and who hears of them.
pub struct Samples {
    of: OwnUseSlot,
    last: watch::Sender<Sample>,
}

impl Samples {
    /// Of what is in the slot.
    #[must_use]
    pub fn new(of: OwnUseSlot) -> Self {
        let last = watch::Sender::new(Sample::default());
        Self { of, last }
    }

    /// Whether there is anything to look at yet.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.of.get().is_some()
    }

    /// Looks, and tells all that listen.
    pub fn take(&self, tenants: &[OrgId]) {
        let Some(of) = self.of.get().filter(|_| !tenants.is_empty()) else {
            return;
        };
        let share = of.share();
        let levels = of.held_by(tenants).into_iter();
        let levels = levels.map(|held| Level::of(held, share));
        let sample = tenants.iter().copied().zip(levels).collect();
        self.last.send_replace(Arc::new(sample));
    }

    /// To hear of the next one.
    #[must_use]
    pub fn listen(&self) -> watch::Receiver<Sample> {
        let mut next = self.last.subscribe();
        next.mark_unchanged();
        next
    }
}
