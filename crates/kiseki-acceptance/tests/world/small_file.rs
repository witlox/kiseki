#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Small-file placement state (ADR-030).

#[derive(Default)]
pub struct SmallFileState {
    pub node_count: u64,
    pub soft_limit_pct: u8,
    pub hard_limit_pct: u8,
    pub inline_floor: u16,
    pub inline_ceiling: u32,
    pub raft_inline_mbps: u32,
    pub inline_threshold: u64,
    pub inline_file_count: u64,
    pub last_write_size: u64,
    pub last_write_inline: bool,
    pub metadata_usage_pct: u64,
    pub disk_full: bool,
    pub gc_ran: bool,
    pub orphan_count: u64,
    pub scrub_ran: bool,
}

impl SmallFileState {
    pub fn new() -> Self {
        Self {
            node_count: 3,
            soft_limit_pct: 50,
            hard_limit_pct: 75,
            inline_floor: 128,
            inline_ceiling: 65536,
            raft_inline_mbps: 10,
            inline_threshold: 4096,
            ..Default::default()
        }
    }
}
