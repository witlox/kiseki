//! Device lifecycle and health state machine.
//!
//! Each device progresses through states: Healthy -> Warning -> Degraded
//! -> Evacuating -> Removed, or Healthy -> Failed. Transitions are
//! auditable (I-D2).
//!
//! Spec: ADR-024, I-D1, I-D2, I-D4.

use std::fmt;

/// Device health state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeviceState {
    /// Normal operation.
    Healthy,
    /// SMART or capacity warning — still serving I/O.
    Warning,
    /// Performance degraded — may need evacuation.
    Degraded,
    /// Background chunk migration in progress.
    Evacuating,
    /// All data migrated, device removed from pool.
    Removed,
    /// Unresponsive — EC repair triggered.
    Failed,
}

impl fmt::Display for DeviceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Healthy => write!(f, "Healthy"),
            Self::Warning => write!(f, "Warning"),
            Self::Degraded => write!(f, "Degraded"),
            Self::Evacuating => write!(f, "Evacuating"),
            Self::Removed => write!(f, "Removed"),
            Self::Failed => write!(f, "Failed"),
        }
    }
}

/// Pool health state based on capacity thresholds (ADR-024, I-C5).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PoolHealth {
    /// Below warning threshold — normal writes and background rebalance.
    Healthy,
    /// At or above warning threshold — writes still accepted, telemetry emitted.
    Warning,
    /// At or above critical threshold — new client placements rejected and
    /// redirected to same-class sibling pools; internal compaction/repair allowed.
    Critical,
    /// At or above read-only threshold — new internal migration/compaction
    /// target writes also stopped; in-flight writes drain (ADR-024).
    ReadOnly,
    /// At or above full threshold — permanent ENOSPC.
    Full,
}

impl PoolHealth {
    /// Whether external client chunk placements are admitted (I-C5).
    #[must_use]
    pub const fn accepts_client_placements(self) -> bool {
        matches!(self, Self::Healthy | Self::Warning)
    }

    /// Whether internal space-reclaiming compaction (`ADR-048`) or EC repair
    /// (`I-D1` / `I-D3`) writes are admitted (ADR-024).
    #[must_use]
    pub const fn accepts_internal_writes(self) -> bool {
        matches!(self, Self::Healthy | Self::Warning | Self::Critical)
    }
}

impl fmt::Display for PoolHealth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Healthy => write!(f, "Healthy"),
            Self::Warning => write!(f, "Warning"),
            Self::Critical => write!(f, "Critical"),
            Self::ReadOnly => write!(f, "ReadOnly"),
            Self::Full => write!(f, "Full"),
        }
    }
}

/// Per-device-class capacity thresholds (ADR-024).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapacityThresholds {
    /// Warning threshold (%).
    pub warning_pct: u8,
    /// Critical threshold (%) — new client placements rejected.
    pub critical_pct: u8,
    /// Read-only threshold (%) — new internal target writes stopped, in-flight drain.
    pub readonly_pct: u8,
    /// Full threshold (%) — ENOSPC.
    pub full_pct: u8,
}

impl CapacityThresholds {
    /// `NVMe` thresholds per ADR-024.
    #[must_use]
    pub const fn nvme() -> Self {
        Self {
            warning_pct: 75,
            critical_pct: 85,
            readonly_pct: 92,
            full_pct: 97,
        }
    }

    /// HDD thresholds per ADR-024.
    #[must_use]
    pub const fn hdd() -> Self {
        Self {
            warning_pct: 85,
            critical_pct: 92,
            readonly_pct: 97,
            full_pct: 99,
        }
    }

    /// Compute pool health from used percentage.
    #[must_use]
    pub const fn health(&self, used_pct: u8) -> PoolHealth {
        if used_pct >= self.full_pct {
            PoolHealth::Full
        } else if used_pct >= self.readonly_pct {
            PoolHealth::ReadOnly
        } else if used_pct >= self.critical_pct {
            PoolHealth::Critical
        } else if used_pct >= self.warning_pct {
            PoolHealth::Warning
        } else {
            PoolHealth::Healthy
        }
    }
}

/// Structured audit event for device state transitions (I-D2).
///
/// Captures the full context of a state change: which device, from what
/// state, to what state, and why. Used for compliance audit logging.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceStateTransition {
    /// Device that transitioned.
    pub device_id: String,
    /// Previous state.
    pub old_state: DeviceState,
    /// New state after transition.
    pub new_state: DeviceState,
    /// Human-readable reason for the transition.
    pub reason: String,
}

/// A managed device with state tracking.
#[derive(Clone, Debug)]
pub struct ManagedDevice {
    /// Device identifier.
    pub id: String,
    /// Device path (e.g., `/dev/nvme2n1`).
    pub path: String,
    /// Current state.
    pub state: DeviceState,
    /// Number of chunks stored.
    pub chunk_count: u64,
    /// Capacity in bytes.
    pub capacity_bytes: u64,
    /// SMART wear percentage (SSD only).
    pub smart_wear_pct: Option<u8>,
    /// Reallocated sector count (HDD).
    pub reallocated_sectors: Option<u32>,
    /// Temperature in Celsius.
    pub temperature_c: Option<u8>,
    /// Evacuation progress (0-100%).
    pub evacuation_progress: Option<u8>,
}

/// Pure I-D3 auto-evacuation predicate (ADR-024, `specs/invariants.md` I-D3):
/// triggers strictly above 90% SMART wear (SSD) or 100 reallocated sectors (HDD).
#[must_use]
pub const fn should_auto_evacuate_flags(
    has_wear: bool,
    wear_pct: u8,
    has_sectors: bool,
    reallocated_sectors: u32,
) -> bool {
    if has_wear && wear_pct > 90 {
        return true;
    }
    if has_sectors && reallocated_sectors > 100 {
        return true;
    }
    false
}

impl ManagedDevice {
    /// Create a new healthy device.
    #[must_use]
    pub fn new(id: &str, path: &str, capacity_bytes: u64) -> Self {
        Self {
            id: id.to_owned(),
            path: path.to_owned(),
            state: DeviceState::Healthy,
            chunk_count: 0,
            capacity_bytes,
            smart_wear_pct: None,
            reallocated_sectors: None,
            temperature_c: None,
            evacuation_progress: None,
        }
    }

    /// Check if device should auto-evacuate based on health indicators (I-D3).
    #[must_use]
    pub fn should_auto_evacuate(&self) -> bool {
        let (has_wear, wear_pct) = match self.smart_wear_pct {
            Some(w) => (true, w),
            None => (false, 0),
        };
        let (has_sectors, sectors) = match self.reallocated_sectors {
            Some(s) => (true, s),
            None => (false, 0),
        };
        should_auto_evacuate_flags(has_wear, wear_pct, has_sectors, sectors)
    }

    /// Check if device is temperature-throttled.
    #[must_use]
    pub fn is_throttled(&self) -> bool {
        self.temperature_c.is_some_and(|t| t > 80)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvme_thresholds() {
        let t = CapacityThresholds::nvme();
        assert_eq!(t.health(74), PoolHealth::Healthy);
        assert_eq!(t.health(75), PoolHealth::Warning);
        assert_eq!(t.health(85), PoolHealth::Critical);
        assert_eq!(t.health(91), PoolHealth::Critical);
        assert_eq!(t.health(92), PoolHealth::ReadOnly);
        assert_eq!(t.health(96), PoolHealth::ReadOnly);
        assert_eq!(t.health(97), PoolHealth::Full);
        assert!(PoolHealth::Warning.accepts_client_placements());
        assert!(!PoolHealth::Critical.accepts_client_placements());
        assert!(PoolHealth::Critical.accepts_internal_writes());
        assert!(!PoolHealth::ReadOnly.accepts_internal_writes());
    }

    #[test]
    fn hdd_thresholds() {
        let t = CapacityThresholds::hdd();
        assert_eq!(t.health(84), PoolHealth::Healthy);
        assert_eq!(t.health(85), PoolHealth::Warning);
        assert_eq!(t.health(92), PoolHealth::Critical);
        assert_eq!(t.health(96), PoolHealth::Critical);
        assert_eq!(t.health(97), PoolHealth::ReadOnly);
        assert_eq!(t.health(98), PoolHealth::ReadOnly);
        assert_eq!(t.health(99), PoolHealth::Full);
    }

    #[test]
    fn auto_evacuate_ssd_wear() {
        let mut dev = ManagedDevice::new("d1", "/dev/nvme0n1", 1024);
        assert!(!dev.should_auto_evacuate());
        // I-D3: strictly > 90% triggers auto-evacuation.
        dev.smart_wear_pct = Some(90);
        assert!(!dev.should_auto_evacuate());
        dev.smart_wear_pct = Some(91);
        assert!(dev.should_auto_evacuate());
    }

    #[test]
    fn auto_evacuate_hdd_sectors() {
        let mut dev = ManagedDevice::new("d1", "/dev/sda", 1024);
        dev.reallocated_sectors = Some(150);
        assert!(dev.should_auto_evacuate());
    }

    #[test]
    fn temperature_throttle() {
        let mut dev = ManagedDevice::new("d1", "/dev/nvme0n1", 1024);
        assert!(!dev.is_throttled());
        dev.temperature_c = Some(82);
        assert!(dev.is_throttled());
    }

    // ---------------------------------------------------------------
    // Scenario: All device state transitions are audited (I-D2)
    // Transitions produce structured event data with from_state,
    // to_state, and reason.
    // ---------------------------------------------------------------
    #[test]
    fn device_state_transition_audit_event() {
        let mut dev = ManagedDevice::new("dev-1", "/dev/nvme0n1", 1_000_000);
        assert_eq!(dev.state, DeviceState::Healthy);

        let old_state = dev.state.clone();
        dev.state = DeviceState::Degraded;
        let new_state = dev.state.clone();
        let reason = "SMART wear";

        // Verify the audit event carries all required fields.
        assert_eq!(format!("{old_state}"), "Healthy");
        assert_eq!(format!("{new_state}"), "Degraded");
        assert_eq!(dev.id, "dev-1");
        assert!(!reason.is_empty());

        // Structured event data must include: device_id, old_state, new_state, reason.
        let event = DeviceStateTransition {
            device_id: dev.id.clone(),
            old_state,
            new_state,
            reason: reason.to_owned(),
        };
        assert_eq!(event.device_id, "dev-1");
        assert_eq!(event.old_state, DeviceState::Healthy);
        assert_eq!(event.new_state, DeviceState::Degraded);
        assert_eq!(event.reason, "SMART wear");
    }

    #[test]
    fn all_device_state_transitions_display() {
        // Verify Display for all states.
        assert_eq!(format!("{}", DeviceState::Healthy), "Healthy");
        assert_eq!(format!("{}", DeviceState::Warning), "Warning");
        assert_eq!(format!("{}", DeviceState::Degraded), "Degraded");
        assert_eq!(format!("{}", DeviceState::Evacuating), "Evacuating");
        assert_eq!(format!("{}", DeviceState::Removed), "Removed");
        assert_eq!(format!("{}", DeviceState::Failed), "Failed");
    }
}
