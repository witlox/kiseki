#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for device-management.feature.

use cucumber::given;

use crate::KisekiWorld;

// Background "a Kiseki cluster with N affinity pools:" reused from chunk.rs.
// Device-specific pools (fast-nvme with devices, bulk-hdd) are set up
// when first accessed in per-scenario steps. The chunk.rs background
// creates pools without devices; we add devices on demand.

#[given("a cluster admin authenticated with admin certificate")]
async fn given_admin_auth(w: &mut KisekiWorld) {
    // Auth implicit for BDD.
}

// === Device lifecycle ===

// === Evacuate device ===

// === Cancel evacuation ===

// === Capacity thresholds ===
