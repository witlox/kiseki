//! What the web page says to type. `kiseki-admin` has a test that it takes each of these.

pub const MAINTENANCE_ON: &str = "kiseki-admin maintenance on";
pub const MAINTENANCE_OFF: &str = "kiseki-admin maintenance off";
pub const SHARD_MAINTENANCE_OFF: &str = "kiseki-admin maintenance off --shard <shard>";
pub const DRAIN: &str = "kiseki-admin drain <node>";
pub const DRAIN_CANCEL: &str = "kiseki-admin drain cancel <node>";
pub const DRAIN_FORCE: &str = "kiseki-admin drain force <node> --reason <text>";
pub const FORCE_APPROVE: &str = "kiseki-admin drain force approve <request>";
pub const FORCE_REFUSE: &str = "kiseki-admin drain force refuse <request>";
pub const DEVICE_EVACUATE: &str = "kiseki-admin device evacuate <device>";
pub const DEVICE_CANCEL: &str = "kiseki-admin device cancel <device>";
pub const DEVICE_REMOVE: &str = "kiseki-admin device remove <device>";
pub const SCRUB: &str = "kiseki-admin scrub";
pub const SHARD_SPLIT: &str = "kiseki-admin shard split <shard>";
pub const SHARD_MERGE: &str = "kiseki-admin shard merge <shard> <shard>";
pub const BY_ITSELF: &str = "kiseki-admin shards by-itself on";
pub const LIMITS: &str = "kiseki-admin shards limits objects=<number>";
pub const CREATE_ORG: &str = "kiseki-admin tenant create-org <name>";
pub const QUOTA_SET: &str = "kiseki-admin quota set tenant <tenant> capacity=<size>";
pub const QUOTA_SHOW: &str = "kiseki-admin quota show";
pub const KEYS_ROTATE: &str = "kiseki-admin keys rotate --reason <text>";
pub const KEYS_RETIRE: &str = "kiseki-admin keys retire --up-to <number> --reason <text>";
pub const KEYS_DESTROY: &str = "kiseki-admin keys destroy --retirement <id> --reason <text>";
pub const RECORD_LIMITS: &str = "kiseki-admin operation-records limits <number> days";
pub const HOLD_SET: &str = "kiseki-admin retention-hold set <id> bucket <name> --reason <text>";
pub const HOLD_RELEASE: &str = "kiseki-admin retention-hold release <id>";
pub const HOLDS: &str = "kiseki-admin retention-hold list";

#[cfg(test)]
pub const ALL: &[&str] = &[
    MAINTENANCE_ON,
    MAINTENANCE_OFF,
    SHARD_MAINTENANCE_OFF,
    DRAIN,
    DRAIN_CANCEL,
    DRAIN_FORCE,
    FORCE_APPROVE,
    FORCE_REFUSE,
    DEVICE_EVACUATE,
    DEVICE_CANCEL,
    DEVICE_REMOVE,
    SCRUB,
    SHARD_SPLIT,
    SHARD_MERGE,
    BY_ITSELF,
    LIMITS,
    CREATE_ORG,
    QUOTA_SET,
    QUOTA_SHOW,
    KEYS_ROTATE,
    KEYS_RETIRE,
    KEYS_DESTROY,
    RECORD_LIMITS,
    HOLD_SET,
    HOLD_RELEASE,
    HOLDS,
];
