#![allow(clippy::unwrap_used, clippy::expect_used)]
//! External KMS state (ADR-028).

use std::sync::Arc;

pub struct KmsState {
    pub circuit_open: bool,
    /// D26a: the scenario's own keyserver and its break-glass request.
    pub break_glass_keyserver: Option<Arc<crate::steps::keyserver_fixture::KeyserverFixture>>,
    pub break_glass_window_secs: u64,
    pub break_glass_request: Option<u64>,
    /// I-A7: the epoch the scenario's keyserver rotated to.
    pub rotated_epoch: Option<u64>,
    /// D26a: the last `kiseki-admin keys break-glass` JSON output.
    pub break_glass_cli_output: Option<serde_json::Value>,
}

impl KmsState {
    pub fn new() -> Self {
        Self {
            circuit_open: false,
            break_glass_keyserver: None,
            break_glass_window_secs: 0,
            break_glass_request: None,
            rotated_epoch: None,
            break_glass_cli_output: None,
        }
    }
}
