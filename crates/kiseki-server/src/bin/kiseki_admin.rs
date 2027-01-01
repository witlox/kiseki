#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
#![allow(
    clippy::assigning_clones,
    clippy::too_many_lines,
    clippy::map_unwrap_or,
    clippy::useless_format,
    clippy::write_literal
)]
//! kiseki-admin -- remote cluster administration CLI.
//!
//! Connects to any Kiseki node via the REST API at `:9090`.
//!
//! Default endpoint: `localhost:9090` (or `KISEKI_ENDPOINT` env var).

use std::fmt::Write as FmtWrite;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

#[path = "admin/advisory.rs"]
mod advisory;
#[path = "admin/bucket.rs"]
mod bucket;
#[path = "admin/cache.rs"]
mod cache;
#[path = "admin/client_keys.rs"]
mod client_keys;
#[path = "admin/compression.rs"]
mod compression;
#[path = "admin/forced.rs"]
mod forced;
#[path = "../idp_fetch/mod.rs"]
mod idp_fetch;
#[path = "admin/maintenance.rs"]
mod maintenance;
#[path = "admin/operation_records.rs"]
mod operation_records;
#[path = "admin/own_key.rs"]
mod own_key;
#[path = "admin/providers.rs"]
mod providers;
#[path = "admin/quota.rs"]
mod quota;
#[path = "admin/read_pins.rs"]
mod read_pins;
#[path = "admin/records_kept.rs"]
mod records_kept;
#[path = "admin/records_pipeline.rs"]
mod records_pipeline;
#[path = "admin/records_read.rs"]
mod records_read;
#[path = "admin/retention_hold.rs"]
mod retention_hold;
#[path = "admin/rights.rs"]
mod rights;
#[path = "admin/shards.rs"]
mod shards;

// ---------------------------------------------------------------------------
// ANSI colour helpers
// ---------------------------------------------------------------------------
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";

// ---------------------------------------------------------------------------
// HTTP helpers (raw TCP, no external crate)
// ---------------------------------------------------------------------------

/// Extract `host:port` from an `http://host:port/...` URL.
fn extract_host_port(url: &str) -> Option<String> {
    url.strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .map(String::from)
}

/// Read an HTTP response from a connected stream and return the body.
fn read_http_body(stream: &mut TcpStream) -> Result<String, String> {
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .map_err(|e| format!("read failed: {e}"))?;
    parse_http_response(&buf)
}

/// Parse a raw HTTP response buffer into either the decoded body
/// (on 2xx) or `Err("HTTP <code>: <snippet>")` (on non-2xx).
///
/// Split out from [`read_http_body`] so unit tests can exercise the
/// status-handling logic without a live `TcpStream`. Closes #56:
/// previously non-2xx bodies (e.g. 401 "missing Authorization: Bearer
/// header") were returned as Ok and the CLI's `json_u64` / `json_str`
/// parsed `total_nodes` as 0 → the famous `Nodes: 0/0` report against
/// a healthy cluster.
fn parse_http_response(buf: &[u8]) -> Result<String, String> {
    let text = String::from_utf8_lossy(buf);
    let body_start = text
        .find("\r\n\r\n")
        .map(|i| i + 4)
        .ok_or("malformed HTTP response")?;

    let headers = &text[..body_start];
    let status = headers
        .lines()
        .next()
        .and_then(|line| {
            line.split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
        })
        .unwrap_or(0);

    let body = &text[body_start..];
    let body_decoded = if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(body)
    } else {
        body.to_string()
    };

    if (200..300).contains(&status) {
        Ok(body_decoded)
    } else {
        // Trim + cap the error body so a giant HTML page from a
        // reverse proxy doesn't drown the operator's terminal.
        let snippet: String = body_decoded.trim().chars().take(200).collect();
        Err(format!("HTTP {status}: {snippet}"))
    }
}

/// The admin tier's token, as the server reads it: an empty one is none. It
/// is not an option of the command, as other users of the machine can see
/// those.
fn admin_token() -> Option<String> {
    let token = std::env::var("KISEKI_ADMIN_TOKEN").ok();
    token.filter(|token| !token.is_empty())
}

/// The bytes of a request. The body, if there is one, is JSON.
fn request(
    method: &str,
    host_port: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> Result<String, String> {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host_port}\r\n");
    if let Some(token) = token {
        if !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("KISEKI_ADMIN_TOKEN has a character that a header cannot have".into());
        }
        let _ = write!(req, "Authorization: Bearer {token}\r\n");
    }
    if let Some(body) = body {
        let length = body.len();
        let _ = write!(
            req,
            "Content-Type: application/json\r\nContent-Length: {length}\r\n"
        );
    }
    let _ = write!(req, "Connection: close\r\n\r\n{}", body.unwrap_or(""));
    Ok(req)
}

/// Send a request and return the body of the answer.
fn http(method: &str, endpoint: &str, path: &str, body: Option<&str>) -> Result<String, String> {
    let url = format!("{endpoint}{path}");
    let host_port = extract_host_port(&url).ok_or("invalid endpoint URL")?;
    let req = request(method, &host_port, path, admin_token().as_deref(), body)?;

    let mut stream = TcpStream::connect(&host_port)
        .map_err(|e| format!("connection failed ({host_port}): {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write failed: {e}"))?;
    stream.flush().map_err(|e| format!("flush failed: {e}"))?;

    read_http_body(&mut stream)
}

/// Perform a blocking HTTP GET, return the response body.
fn http_get(endpoint: &str, path: &str) -> Result<String, String> {
    http("GET", endpoint, path, None)
}

/// Perform a blocking HTTP POST with a JSON body, return the response body.
fn http_post(endpoint: &str, path: &str, body: &str) -> Result<String, String> {
    http("POST", endpoint, path, Some(body))
}

/// Decode a chunked transfer-encoding body.
fn decode_chunked(input: &str) -> String {
    let mut result = String::new();
    let mut remaining = input;
    loop {
        let remaining_trimmed = remaining.trim_start();
        if remaining_trimmed.is_empty() {
            break;
        }
        let line_end = remaining_trimmed
            .find("\r\n")
            .unwrap_or(remaining_trimmed.len());
        let size_str = &remaining_trimmed[..line_end];
        let size = usize::from_str_radix(size_str.trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let data_start = line_end + 2;
        if data_start + size <= remaining_trimmed.len() {
            result.push_str(&remaining_trimmed[data_start..data_start + size]);
            remaining = &remaining_trimmed[data_start + size..];
            if remaining.starts_with("\r\n") {
                remaining = &remaining[2..];
            }
        } else {
            result.push_str(&remaining_trimmed[data_start..]);
            break;
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Minimal JSON helpers (no serde -- this binary uses only std)
// ---------------------------------------------------------------------------

/// Extract a string value for a given key from a JSON object.
fn json_str<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("\"{key}\"");
    let idx = json.find(&pattern)?;
    let after_key = &json[idx + pattern.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let after_ws = after_colon.trim_start();
    let stripped = after_ws.strip_prefix('"')?;
    let end = stripped.find('"')?;
    Some(&stripped[..end])
}

/// Extract a numeric value (u64) for a given key.
fn json_u64(json: &str, key: &str) -> Option<u64> {
    let pattern = format!("\"{key}\"");
    let idx = json.find(&pattern)?;
    let after_key = &json[idx + pattern.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let after_ws = after_colon.trim_start();
    let end = after_ws
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(after_ws.len());
    let num_str = &after_ws[..end];
    if let Some(dot) = num_str.find('.') {
        num_str[..dot].parse().ok()
    } else {
        num_str.parse().ok()
    }
}

/// Extract a signed numeric value (i64) for a given key.
fn json_i64(json: &str, key: &str) -> Option<i64> {
    let pattern = format!("\"{key}\"");
    let idx = json.find(&pattern)?;
    let after_key = &json[idx + pattern.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let after_ws = after_colon.trim_start();
    let end = after_ws
        .find(|c: char| !c.is_ascii_digit() && c != '-' && c != '.')
        .unwrap_or(after_ws.len());
    let num_str = &after_ws[..end];
    if let Some(dot) = num_str.find('.') {
        num_str[..dot].parse().ok()
    } else {
        num_str.parse().ok()
    }
}

/// Extract a boolean value for a given key.
fn json_bool(json: &str, key: &str) -> Option<bool> {
    let pattern = format!("\"{key}\"");
    let idx = json.find(&pattern)?;
    let after_key = &json[idx + pattern.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let after_ws = after_colon.trim_start();
    if after_ws.starts_with("true") {
        Some(true)
    } else if after_ws.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

/// Split a JSON array (`[...]`) into individual object strings.
fn json_array_elements(json: &str) -> Vec<&str> {
    let trimmed = json.trim();
    let inner = if trimmed.starts_with('[') && trimmed.ends_with(']') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        return Vec::new();
    };

    let mut elements = Vec::new();
    let mut depth = 0i32;
    let mut start = None;

    for (i, c) in inner.char_indices() {
        match c {
            '{' => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start {
                        elements.push(&inner[s..=i]);
                    }
                    start = None;
                }
            }
            _ => {}
        }
    }
    elements
}

/// Extract the JSON array value for a given key.
fn json_array_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("\"{key}\"");
    let idx = json.find(&pattern)?;
    let after_key = &json[idx + pattern.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let after_ws = after_colon.trim_start();
    if !after_ws.starts_with('[') {
        return None;
    }
    let mut depth = 0i32;
    for (i, c) in after_ws.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&after_ws[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Formatters
// ---------------------------------------------------------------------------

#[allow(clippy::cast_precision_loss)]
fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_099_511_627_776 {
        format!("{:.1} TB", bytes as f64 / 1_099_511_627_776.0)
    } else if bytes >= 1_073_741_824 {
        format!("{:.1} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn format_number(n: u64) -> String {
    let s = n.to_string();
    let mut result = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push(',');
        }
        result.push(c);
    }
    result.chars().rev().collect()
}

/// Extract `HH:MM:SS` from an ISO timestamp, or return the input as-is.
fn shorten_timestamp(time: &str) -> &str {
    if let Some(t_pos) = time.find('T') {
        let after_t = &time[t_pos + 1..];
        &after_t[..after_t.len().min(8)]
    } else if time.len() > 8 {
        &time[..8]
    } else {
        time
    }
}

fn format_capacity(body: &str) -> String {
    use std::fmt::Write as _;
    let total_nodes = json_u64(body, "total_nodes").unwrap_or(0);
    let healthy = json_u64(body, "healthy_nodes").unwrap_or(0);

    let agg_start = body.find("\"aggregate\"").unwrap_or(0);
    let agg = &body[agg_start..];

    let used = json_u64(agg, "storage_used_bytes").unwrap_or(0);
    let total = json_u64(agg, "storage_total_bytes").unwrap_or(0);
    let logical = json_u64(agg, "storage_logical_bytes").unwrap_or(0);
    let physical = json_u64(agg, "storage_physical_bytes").unwrap_or(0);
    let chunks = json_u64(agg, "storage_chunk_count").unwrap_or(0);
    let free = total.saturating_sub(used);
    let saved = logical.saturating_sub(physical);

    let meta = json_u64(agg, "storage_meta_bytes").unwrap_or(0);
    let small = json_u64(agg, "storage_small_bytes").unwrap_or(0);
    let tiers = [
        (
            "fast (NVMe)",
            "storage_tier_fast_used",
            "storage_tier_fast_total",
        ),
        (
            "bulk (SSD) ",
            "storage_tier_bulk_used",
            "storage_tier_bulk_total",
        ),
        (
            "cold (HDD) ",
            "storage_tier_cold_used",
            "storage_tier_cold_total",
        ),
    ];
    let mut tier_lines = String::new();
    for (label, used_key, total_key) in tiers {
        let tu = json_u64(agg, used_key).unwrap_or(0);
        let tt = json_u64(agg, total_key).unwrap_or(0);
        if tt == 0 {
            continue; // tier not present in this cluster
        }
        #[allow(clippy::cast_precision_loss)]
        let tp = tu as f64 / tt as f64 * 100.0;
        let _ = writeln!(
            tier_lines,
            "  {label}  {} / {}  ({tp:.1}%)",
            format_bytes(tu),
            format_bytes(tt),
        );
    }

    #[allow(clippy::cast_precision_loss)] // display ratios; precision loss is fine
    let pct = if total == 0 {
        0.0
    } else {
        used as f64 / total as f64 * 100.0
    };
    #[allow(clippy::cast_precision_loss)]
    let dedup = if physical == 0 {
        1.0
    } else {
        logical as f64 / physical as f64
    };

    // ADR-024 capacity thresholds (SSD): warning 75 %, read-only 92 %.
    let color = if pct >= 92.0 {
        RED
    } else if pct >= 75.0 {
        YELLOW
    } else {
        GREEN
    };

    let by_tier = if tier_lines.is_empty() {
        String::new()
    } else {
        format!("By class (chunk pool):\n{tier_lines}")
    };

    format!(
        "\n{BOLD}Storage Capacity{RESET}\n\
         \u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\n\
         Nodes:    {healthy}/{total_nodes} reporting\n\
         Chunk pool: {color}{} / {}{RESET}  ({pct:.1}%)   free {}\n\
         Dedup:    {dedup:.2}\u{00d7}  (logical {} \u{2192} physical {}, saved {})\n\
         Chunks:   {}\n\
         {by_tier}\
         System disk (last-resort tiers): meta {}  small {}\n",
        format_bytes(used),
        format_bytes(total),
        format_bytes(free),
        format_bytes(logical),
        format_bytes(physical),
        format_bytes(saved),
        format_number(chunks),
        format_bytes(meta),
        format_bytes(small),
    )
}

fn format_cluster_status(body: &str) -> String {
    let total = json_u64(body, "total_nodes").unwrap_or(0);
    let healthy = json_u64(body, "healthy_nodes").unwrap_or(0);

    let agg_start = body.find("\"aggregate\"").unwrap_or(0);
    let agg = &body[agg_start..];

    let raft = json_u64(agg, "raft_entries").unwrap_or(0);
    let requests = json_u64(agg, "gateway_requests").unwrap_or(0);
    let written = json_u64(agg, "chunk_write_bytes").unwrap_or(0);
    let read = json_u64(agg, "chunk_read_bytes").unwrap_or(0);
    let conns = json_i64(agg, "transport_connections").unwrap_or(0);

    let health_color = if healthy == total { GREEN } else { RED };

    format!(
        "\n{BOLD}Cluster Status{RESET}\n\
         \u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\u{2550}\n\
         Nodes:       {health_color}{}/{}{RESET}\n\
         Raft:        {} entries\n\
         Requests:    {} served\n\
         Written:     {}\n\
         Read:        {}\n\
         Connections: {} active\n",
        healthy,
        total,
        format_number(raft),
        format_number(requests),
        format_bytes(written),
        format_bytes(read),
        conns,
    ) + &format_shared_disks(body)
}

/// Every node whose metadata or small files are on the disk of the system.
fn format_shared_disks(body: &str) -> String {
    let body: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let shared = body["shared_disks"].as_array().into_iter().flatten();
    let shared: Vec<_> = shared.filter_map(serde_json::Value::as_str).collect();
    if shared.is_empty() {
        return String::new();
    }
    format!(
        "\n{RED}{BOLD}!!! SHARED DISK !!!{RESET}\n\
         Metadata or small files are on the same disk as the system. If it fills up or\n\
         fails, all of them stop together. Give them a disk of their own (ADR-049).\n  {}\n",
        shared.join("\n  "),
    )
}

fn format_nodes(body: &str) -> String {
    let nodes = json_array_elements(body);
    if nodes.is_empty() {
        return "No nodes found.\n".to_string();
    }

    let mut out = format!(
        "\n{BOLD}{:<18}{:<10}{:<10}{:<10}{:<10}{:<10}{:<6}{RESET}\n",
        "NODE", "STATUS", "RAFT", "REQUESTS", "WRITTEN", "READ", "CONNS"
    );

    for node in &nodes {
        let addr = json_str(node, "address").unwrap_or("?");
        let healthy = json_bool(node, "healthy").unwrap_or(false);

        let sum_start = node.find("\"summary\"").unwrap_or(0);
        let sum = &node[sum_start..];

        let raft = json_u64(sum, "raft_entries").unwrap_or(0);
        let requests = json_u64(sum, "gateway_requests").unwrap_or(0);
        let written = json_u64(sum, "chunk_write_bytes").unwrap_or(0);
        let read = json_u64(sum, "chunk_read_bytes").unwrap_or(0);
        let conns = json_i64(sum, "transport_connections").unwrap_or(0);

        let (status, color) = if healthy {
            ("healthy", GREEN)
        } else {
            ("down", RED)
        };

        let _ = writeln!(
            out,
            "{:<18}{color}{:<10}{RESET}{:<10}{:<10}{:<10}{:<10}{:<6}",
            addr,
            status,
            format_number(raft),
            format_number(requests),
            format_bytes(written),
            format_bytes(read),
            conns,
        );
    }
    out
}

fn format_events(body: &str) -> String {
    let events_arr = json_array_value(body, "events").unwrap_or("[]");
    let events = json_array_elements(events_arr);

    if events.is_empty() {
        return "No events found.\n".to_string();
    }

    let count = json_u64(body, "count").unwrap_or(events.len() as u64);

    let mut out = format!(
        "\nEvents ({count} total)\n\
         {BOLD}{:<10}{:<10}{:<12}{:<12}{}{RESET}\n",
        "TIME", "SEVERITY", "CATEGORY", "SOURCE", "MESSAGE"
    );

    for ev in &events {
        let time = json_str(ev, "time").unwrap_or("?");
        let severity = json_str(ev, "severity").unwrap_or("info");
        let category = json_str(ev, "category").unwrap_or("?");
        let source = json_str(ev, "source").unwrap_or("?");
        let message = json_str(ev, "message").unwrap_or("");

        let color = match severity.to_ascii_lowercase().as_str() {
            "critical" | "error" => RED,
            "warning" => YELLOW,
            _ => GREEN,
        };

        let time_short = shorten_timestamp(time);

        let _ = writeln!(
            out,
            "{:<10}{color}{:<10}{RESET}{:<12}{:<12}{}",
            time_short,
            severity.to_ascii_uppercase(),
            category,
            source,
            message,
        );
    }
    out
}

fn format_history(body: &str) -> String {
    let hours = json_u64(body, "hours").unwrap_or(3);
    let points_arr = json_array_value(body, "points").unwrap_or("[]");
    let points = json_array_elements(points_arr);

    if points.is_empty() {
        return format!("No history data (last {hours} hours).\n");
    }

    let mut out = format!(
        "\n{BOLD}Metric History ({hours}h){RESET}\n\
         {BOLD}{:<12}{:<10}{:<10}{:<10}{:<10}{:<10}{:<6}{RESET}\n",
        "TIME", "RAFT", "REQUESTS", "WRITTEN", "READ", "CONNS", "DELTAS"
    );

    for pt in &points {
        let time = json_str(pt, "time").unwrap_or("?");
        let raft = json_u64(pt, "raft_entries").unwrap_or(0);
        let requests = json_u64(pt, "gateway_requests").unwrap_or(0);
        let written = json_u64(pt, "chunk_write_bytes").unwrap_or(0);
        let read = json_u64(pt, "chunk_read_bytes").unwrap_or(0);
        let conns = json_i64(pt, "transport_connections").unwrap_or(0);
        let deltas = json_u64(pt, "shard_deltas").unwrap_or(0);

        let time_short = shorten_timestamp(time);

        let _ = writeln!(
            out,
            "{:<12}{:<10}{:<10}{:<10}{:<10}{:<10}{:<6}",
            time_short,
            format_number(raft),
            format_number(requests),
            format_bytes(written),
            format_bytes(read),
            conns,
            format_number(deltas),
        );
    }
    out
}

fn format_ops_response(body: &str) -> String {
    let status = json_str(body, "status").unwrap_or("unknown");
    let message = json_str(body, "message").unwrap_or("(no message)");
    let color = if status == "ok" { GREEN } else { RED };
    format!(
        "{color}{}{RESET}: {}\n",
        status.to_ascii_uppercase(),
        message
    )
}

// ---------------------------------------------------------------------------
// Argument parsing
// ---------------------------------------------------------------------------

struct Args {
    endpoint: String,
    json: bool,
    command: Command,
}

enum Command {
    Status,
    Nodes,
    /// `capacity` (alias `df`) — cluster storage capacity + usage +
    /// dedup ratio, aggregated from per-node `/metrics` (GH #115).
    Capacity,
    Events {
        severity: Option<String>,
        hours: Option<f64>,
    },
    History {
        hours: Option<f64>,
    },
    /// `maintenance …`: no new writes to the cluster or to a shard (`I-O6`).
    Maintenance {
        step: maintenance::Step,
        control: ServerTarget,
    },
    Backup,
    Scrub,
    Help,
    /// `--version` short-circuit.
    Version,
    /// `shards` — per-shard leader map (mirrors `/cluster/info` shards).
    Shards,
    /// `shard split <id> [--pivot HEX]` — split a shard via the
    /// `StorageAdminService.SplitShard` hook (ADR-033 §4). Closes #59.
    /// The HTTP route on the metrics port (`/admin/topology/shards/split`)
    /// bridges into the gRPC service on the local data port; leader
    /// forwarding + 15 s retry semantics live in the gRPC handler.
    ShardSplit {
        shard_id: String,
        /// Optional 32-byte pivot key as 64-char hex. Empty = use
        /// the source range's midpoint (most common case).
        pivot_key: String,
    },
    /// `shard merge <left> <right>` — merge two adjacent shards via
    /// `StorageAdminService.MergeShards`. The upper one takes the keys
    /// of both and stays, whichever is named first (ADR-034 §2a).
    ShardMerge {
        left_shard_id: String,
        right_shard_id: String,
    },
    /// `topology namespace-create <namespace-id> --tenant <uuid> [--shards N]` —
    /// create a namespace with `N` shards from inception (#68). Posts
    /// to `/admin/topology/namespaces`; per-shard Raft groups spin up
    /// on apply across every node via `ShardStoreApplyHook`.
    ///
    /// `--shards` defaults to `compute_initial_shards(default, active_nodes)`
    /// (typically `3 × node_count` capped at 64). Pass an explicit
    /// value to align with `kiseki-client bench --namespace-fanout N`.
    TopologyCreateNamespace {
        namespace_id: String,
        tenant_id: String,
        shards: Option<u32>,
        /// ADR-045 §D3 tier policy: `(class, quota_bytes)` in spill order.
        tiers: Vec<(String, u64)>,
        /// ADR-024 amendment §"three-tier durability": per-namespace
        /// size-band pool overrides. Empty `Option` → inherit cluster
        /// default for that band.
        inline_pool: Option<String>,
        replicated_pool: Option<String>,
        ec_pool: Option<String>,
        /// I-K9: `--compliance hipaa|gdpr|revfadp`, repeatable. Set at
        /// creation only.
        compliance: Vec<String>,
    },
    /// `topology namespace-set-read-staleness <namespace-id> <ms>|default` —
    /// how old an object read may be (I-CS2). Compliance tags can only make
    /// it stricter (I-K9).
    TopologyNamespaceSetReadStaleness {
        namespace_id: String,
        max_age_ms: Option<u64>,
    },
    /// `topology namespace-set-size-band-pools <namespace-id> [--inline-pool P]
    /// [--replicated-pool P] [--ec-pool P]` — replace the per-namespace
    /// size-band selector on an existing namespace (ADR-024 amendment).
    /// Posts to `/admin/topology/namespaces/{ns}/size-band-pools`. An
    /// empty/missing flag leaves that band's pool unchanged. Pass the
    /// sentinel `default` to clear that band back to cluster default.
    TopologyNamespaceSetSizeBandPools {
        namespace_id: String,
        inline_pool: Option<String>,
        replicated_pool: Option<String>,
        ec_pool: Option<String>,
    },
    /// `topology namespace-set-tier-policy <namespace-id> --tier <class>:<bytes>...` —
    /// replace the ADR-045 §D3 tier policy on an existing namespace.
    /// Pass an empty list (omit all `--tier` flags) to clear.
    TopologyNamespaceSetTierPolicy {
        namespace_id: String,
        tiers: Vec<(String, u64)>,
    },
    /// `forwarding` — stale-leader counters per node.
    Forwarding,
    /// `device show <id>`: one data device, with what is on it.
    DeviceShow {
        device_id: String,
    },
    /// `device cancel <id>`: the device takes data again.
    DeviceCancel {
        device_id: String,
    },
    /// `device list [--pool <name>]` — ADR-025 `ListDevices`.
    DeviceList {
        pool: Option<String>,
    },
    /// `device add <id> --pool <name> [--capacity <size>] [--class <c>]`.
    DeviceAdd {
        device_id: String,
        pool: String,
        capacity: u64,
        class: String,
    },
    /// `device remove <id>` — ADR-025 `RemoveDevice`.
    DeviceRemove {
        device_id: String,
    },
    /// `device evacuate <id> [--throughput <mb/s>]` — ADR-025 `EvacuateDevice`.
    DeviceEvacuate {
        device_id: String,
        throughput: u64,
    },
    /// `pool rebalance <name> [--throughput <mb/s>]` — ADR-025 `RebalancePool`.
    PoolRebalance {
        pool: String,
        throughput: u64,
    },
    /// `pool set-threshold <name> [--warning N] [--critical N] [--readonly N] [--target N]`.
    PoolSetThreshold {
        pool: String,
        warning: u32,
        critical: u32,
        readonly: u32,
        target: u32,
    },
    /// `pool list` — show every pool with role, durability strategy,
    /// device class, capacity, and the ADR-024 amendment's size-band
    /// thresholds.
    PoolList,
    /// `pool describe <name>` — full pool record.
    PoolDescribe {
        pool: String,
    },
    /// `pool create <name>` (ADR-024 amendment) — create a pool with
    /// `--role` (`chunk`|`metadata`|`inline`), `--durability`
    /// (`replication`|`erasure_coding`|`inline`) + per-strategy counts,
    /// `--device-class` (`nvme`|`ssd`|`hdd`|`mixed`), `--initial-capacity`
    /// (bytes), and optional `--inline-threshold` / `--replication-ceiling`.
    PoolCreate {
        pool: String,
        role: String,
        device_class: String,
        durability_kind: String,
        replication_copies: u32,
        ec_data_shards: u32,
        ec_parity_shards: u32,
        initial_capacity_bytes: u64,
        inline_threshold_bytes: u64,
        replication_ceiling_bytes: u64,
        /// ADR-048 §"Decision" — slab-EC compactor migrates chunks
        /// from this pool. Default `false`; `--slab-ec` sets `true`.
        requires_migration: bool,
    },
    /// `metadata-capacity` — ADR-030 amendment §"admin-driven
    /// metadata device role" — show per-node + cluster-aggregate
    /// metadata-device capacity and the derived
    /// `cluster_max_files` estimate. Fans out via the metrics
    /// aggregator; nodes that are unreachable show as `unhealthy`
    /// but don't fail the call. (The plain `capacity` command
    /// shows the chunk-store side; this one shows the
    /// metadata-role side that gates file count.)
    MetadataCapacity,
    /// `audit query [--tenant T] [--type X] [--limit N] [--from S] [--local-only]`
    ///
    /// `--tenant` is refused with 403 unless the server runs with
    /// `KISEKI_AUDIT_CROSS_TENANT_READ=true` (I-A3): the admin surface
    /// authenticates a token, not a tenant, so a tenant-scoped read through
    /// it is unattributable. The refusal body names the knob.
    AuditQuery {
        tenant: Option<String>,
        event_type: Option<String>,
        limit: Option<usize>,
        from: Option<u64>,
        /// When true, query only the local node's audit shard.
        /// Default (false) fans out to all peers via the aggregating
        /// endpoint. See ADR-009 + 2026-05-15 follow-ups doc D5.
        local_only: bool,
    },
    /// `tenant <subcmd>`
    TenantCreateOrg {
        name: String,
    },
    TenantCreateProject {
        org_id: String,
        name: String,
    },
    TenantCreateWorkload {
        project_id: String,
        name: String,
    },
    TenantCreateNamespace {
        workload_id: String,
        name: String,
    },
    TenantDescribe {
        id: String,
        access: TenantAccess,
    },
    TenantDelete {
        id: String,
        yes: bool,
    },
    TenantList {
        kind: String,
        access: TenantAccess,
    },
    /// `snapshot {create|list|restore}`
    SnapshotCreate {
        note: Option<String>,
    },
    SnapshotList,
    SnapshotRestore {
        snapshot_id: String,
    },
    /// `drain <node-id>`
    Drain {
        node_id: u64,
    },
    DrainCancel {
        node_id: u64,
    },
    DrainStatus,
    /// `drain force ...` (ADR-047 R3-13): over mTLS with the operator's own
    /// certificate, on the control plane's leader.
    DrainForce {
        step: forced::Step,
        control: ServerTarget,
    },
    /// `keys status`
    KeysStatus,
    /// `keys rotate --reason TEXT`: the keyserver's `RotateSystemKey`, over
    /// mTLS with the operator's own certificate.
    KeysRotate {
        reason: String,
        keyserver: ServerTarget,
    },
    /// `keys retire <--up-to EPOCH | --cancel ID> --reason TEXT`: have all that
    /// is sealed under old epochs sealed again (ADR-003 Rev 3), as
    /// [`Command::KeysRotate`].
    KeysRetire {
        step: RetireStep,
        reason: String,
        keyserver: ServerTarget,
    },
    /// `keys destroy --retirement ID --reason TEXT [--yes]`: destroy the keys
    /// of a retirement that is through, as [`Command::KeysRotate`].
    KeysDestroy {
        retirement: uuid::Uuid,
        reason: String,
        keyserver: ServerTarget,
        yes: bool,
    },
    /// `keys shred <tenant-id> [--yes]`: the tenant's admin destroys its keys
    /// (D26a), over mTLS with that admin's certificate.
    KeysShred {
        tenant_id: String,
        /// `--without-hold-check` (ADR-010 §4), with its reason.
        unchecked: Option<String>,
        keyserver: ServerTarget,
        yes: bool,
    },
    /// `keys break-glass <propose|approve|respond|execute> ...` (D26a): the
    /// keyserver's break-glass shred RPCs, over mTLS with the operator's
    /// own certificate.
    KeysBreakGlass {
        step: BreakGlassStep,
        keyserver: ServerTarget,
        yes: bool,
    },
    /// `access-key <create|list|revoke>`: the S3 access keys of the tenant
    /// whose admin asks (ADR-058 D2), over mTLS with that admin's certificate.
    AccessKey {
        step: AccessKeyStep,
        control: ServerTarget,
    },
    /// `unnamed <list|name|remove>`: the objects of the tenant whose admin asks
    /// that no name leads to (ADR-059 D1), as [`Command::AccessKey`].
    Unnamed {
        step: UnnamedStep,
        /// The bucket's name, or the namespace's id.
        bucket: String,
        control: ServerTarget,
    },
    /// `identity-provider …`: whose tokens say who somebody of the tenant is
    /// (ADR-059 D2).
    IdentityProvider {
        step: providers::Step,
        control: ServerTarget,
    },
    /// `operation-records …`: which records are kept of what is done with the tenant's data
    /// (`I-NG7`).
    OperationRecords {
        step: operation_records::Step,
        control: ServerTarget,
    },
    /// `retention-hold …`: what is kept on the disks (I-C2b).
    RetentionHold {
        step: retention_hold::Step,
        control: ServerTarget,
    },
    /// `advisory …`: whether the advisory service is on, and for how much (`I-WA12`).
    Advisory {
        step: advisory::Step,
        control: ServerTarget,
    },
    /// `cache …`: what clients may keep on their disks (`I-CC9`).
    Cache {
        step: cache::Step,
        control: ServerTarget,
    },
    /// `own-key …`: a key that only the tenant has (ADR-028).
    OwnKey {
        step: own_key::Step,
        servers: own_key::Servers,
    },
    /// `quota …`: how much a tenant and its buckets may take (`I-T2`).
    Quota {
        step: quota::Step,
        control: ServerTarget,
    },
    /// `client-keys …`: whether the clients of a bucket decrypt what they read (`I-NG6c`).
    ClientKeys {
        step: client_keys::Step,
        bucket: String,
        control: ServerTarget,
    },
    /// `compression …`: whether the tenant's data is compressed (`I-K14`).
    Compression {
        step: compression::Step,
        control: ServerTarget,
    },
    /// `bucket make …`: a bucket with several shards (`I-L10`).
    MakeBucket {
        make: bucket::Make,
        control: ServerTarget,
    },
    /// `shards by-itself|limits|merges|keep|bounds …`: whether shards are split and merged by
    /// themselves (`I-L6`, `I-L13`), and with how many a bucket begins (`I-L10`).
    ShardsByItself {
        step: shards::Step,
        control: ServerTarget,
    },
    /// `read-pins …`: how long a read pin of a bucket may last (`I-V4`).
    ReadPins {
        step: read_pins::Step,
        control: ServerTarget,
    },
    /// `rights <show|set>`: the rights inside the tenant whose admin asks
    /// (ADR-059 D8), as [`Command::AccessKey`].
    Rights {
        step: rights::Step,
        of: rights::Of,
        control: ServerTarget,
    },
    /// `config show [--node N | --all]`
    ConfigShow {
        node: Option<String>,
        all: bool,
    },
}

/// Parse a byte size with an optional binary suffix (`K`/`M`/`G`/`T`,
/// case-insensitive; bare number = bytes; `0` = unbounded).
fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty size".into());
    }
    let (num, mult) = match s.chars().last().and_then(|c| c.to_uppercase().next()) {
        Some('K') => (&s[..s.len() - 1], 1024u64),
        Some('M') => (&s[..s.len() - 1], 1024 * 1024),
        Some('G') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        Some('T') => (&s[..s.len() - 1], 1024u64 * 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    let base: u64 = num
        .trim()
        .parse()
        .map_err(|e| format!("invalid size '{s}': {e}"))?;
    base.checked_mul(mult)
        .ok_or_else(|| format!("size '{s}' overflows u64"))
}

/// What to do with a tenant's S3 access keys.
#[derive(Debug, PartialEq, Eq)]
enum AccessKeyStep {
    Create,
    List,
    Revoke { id: String },
}

/// What to do with a tenant's objects that no name leads to.
#[derive(Debug, PartialEq, Eq)]
enum UnnamedStep {
    List,
    Name { id: String, name: String },
    Remove { id: String },
}

/// One step of the D26a break-glass shred.
#[derive(Debug, PartialEq, Eq)]
enum BreakGlassStep {
    /// A cluster admin proposes shredding `tenant_id`, with a reason.
    Propose {
        tenant_id: String,
        reason: String,
        without_hold_check: bool,
    },
    /// A second cluster admin approves.
    Approve {
        request_id: u64,
        without_hold_check: bool,
    },
    /// The tenant acknowledges (`true`) or objects (`false`).
    Respond {
        request_id: u64,
        acknowledge: bool,
        without_hold_check: bool,
    },
    /// A cluster admin runs the request.
    Execute { request_id: u64 },
}

/// The servers, asked in turn for the one that leads, and the operator's mTLS
/// material. Flags win over `KISEKI_KEYSERVER` (or `KISEKI_CONTROL`),
/// `KISEKI_ADMIN_CA`, `KISEKI_ADMIN_CERT` and `KISEKI_ADMIN_KEY`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ServerTarget {
    addrs: Vec<String>,
    ca: String,
    cert: String,
    key: String,
}

fn print_usage() {
    eprintln!(
        "kiseki-admin -- remote cluster administration CLI\n\
         \n\
         Usage:\n\
         \x20 kiseki-admin [--endpoint URL] [--json] <command> [options]\n\
         \n\
         Commands:\n\
         \x20 status                         Cluster status summary\n\
         \x20 nodes                          Node list with health and metrics\n\
         \x20 capacity (df)                  Storage capacity, usage + dedup ratio\n\
         \x20 device list                    The data devices of the node at the endpoint\n\
         \x20 device show <id>               One of them, and what is on it\n\
         \x20 device evacuate <id> [--throughput MB]  Move all that is on it to the others\n\
         \x20 device cancel <id>             Stop that; the device takes data again\n\
         \x20 device remove <id>             Ask whether it is empty and may be taken out\n\
         \x20 pool rebalance <name> [--throughput MB]  Rebalance a pool\n\
         \x20 pool set-threshold <name> [--warning N] [--critical N] [--readonly N]\n\
         \x20 events [--severity S] [--hours N]  Event log\n\
         \x20 history [--hours N]            Metric history time series\n\
         \x20 maintenance on|off [--shard ID] --control HOST:PORT --ca --cert --key\n\
         \x20                                Take no new writes, in the cluster or one shard\n\
         \x20 maintenance show --control ...  What is in maintenance, and whether every node is done\n\
         \x20 backup                         Trigger a backup\n\
         \x20 scrub                          Trigger an integrity scrub\n\
         \x20 shards                         Per-shard leader map (ADR-008 rev 2)\n\
         \x20 shard split <id> [--pivot HEX]  Split a shard (ADR-033 §4)\n\
         \x20 shard merge <left> <right>      Merge two adjacent shards\n\
         \x20 forwarding                     Stale-leader counters\n\
         \x20 metadata-capacity              Metadata-role device capacity + cluster_max_files (ADR-030)\n\
         \x20 tenant list [--type org|project|workload|namespace] [--access-request ID]\n\
         \x20 tenant create-org <name>\n\
         \x20 tenant create-project <org-id> <name>\n\
         \x20 tenant create-workload <project-id> <name>\n\
         \x20 tenant create-namespace <workload-id> <name>\n\
         \x20 tenant describe <id> [--access-request ID]\n\
         \x20 tenant delete <id> [--yes]\n\
         \x20 audit query [--tenant T] [--type X] [--limit N] [--from S] [--local-only]\n\
         \x20   (--tenant needs KISEKI_AUDIT_CROSS_TENANT_READ=true on the server:\n\
         \x20    a tenant-scoped read from the admin surface is a documented\n\
         \x20    downgrade per I-A3 and is logged in that tenant's audit shard)\n\
         \x20 snapshot create [--note T]     Create a snapshot\n\
         \x20 snapshot list                  List snapshots\n\
         \x20 snapshot restore <id>          Restore a snapshot\n\
         \x20 drain <node-id>                Initiate drain\n\
         \x20 drain status                   Show drain progress\n\
         \x20 drain cancel <node-id>         Cancel a drain\n\
         \x20 drain force <node-id> --reason TEXT\n\
         \x20     Ask to take a dead node out although other nodes are missing too.\n\
         \x20     Acknowledged writes can be lost: a second cluster admin has to approve\n\
         \x20 drain force status             Show the requests, and what each could lose\n\
         \x20 drain force approve <request> [--yes]\n\
         \x20 drain force refuse <request>\n\
         \x20     with --control, --ca, --cert, --key as for access-key\n\
         \x20 keys status                    System key epochs the node holds\n\
         \x20 keys rotate --reason TEXT      New system key epoch, on the keyserver\n\
         \x20 keys retire <--up-to EPOCH | --cancel ID> --reason TEXT\n\
         \x20                                Seal again what is under old epochs, on the keyserver\n\
         \x20 keys destroy --retirement ID --reason TEXT [--yes]\n\
         \x20     Destroy the epochs of a retirement that is through (IRREVERSIBLE). Only once all\n\
         \x20     keyservers run this version: an older one erases nothing\n\
         \x20 keys shred <tenant-id> [--yes] Destroy a tenant's keys, as its admin (IRREVERSIBLE)\n\
         \x20     refused while data that has to be retained is under no retention hold;\n\
         \x20     --without-hold-check --reason TEXT does it all the same, on record\n\
         \x20 keys break-glass propose <tenant-id> --reason TEXT [--without-hold-check]\n\
         \x20 keys break-glass approve <request-id> [--without-hold-check]\n\
         \x20 keys break-glass respond <request-id> --acknowledge|--object [--without-hold-check]\n\
         \x20 keys break-glass execute <request-id> [--yes]   (IRREVERSIBLE)\n\
         \x20     who approves or acknowledges says --without-hold-check if the proposal does\n\
         \x20     rotate, retire, destroy, shred and break-glass each with --keyserver HOST:PORT[,HOST:PORT...]\n\
         \x20     --ca PEM --cert PEM --key PEM\n\
         \x20     (or KISEKI_KEYSERVER, KISEKI_ADMIN_CA/_CERT/_KEY)\n\
         \x20 own-key mark <tenant-id>       The tenant takes a key of its own, in its Vault; before\n\
         \x20                                anything is stored for it. unmark <tenant-id> takes it back\n\
         \x20 own-key use --address URL --vault-key NAME [--role NAME] [--mount PATH] [--login PATH]\n\
         \x20     [--namespace NAME] [--authority PEM-FILE] [--one-node]\n\
         \x20                                Have two storage nodes try that key, and put it into force\n\
         \x20 own-key show                   What is in force, and how each node fares with it\n\
         \x20 own-key drop <id>              One that was in force is not needed any more\n\
         \x20     mark, unmark and drop with --keyserver, show with --control HOST:PORT[,HOST:PORT...],\n\
         \x20     and use with both, naming all storage nodes\n\
         \x20 access-key create              New S3 access key for your tenant, as its admin\n\
         \x20 access-key list                Your tenant's S3 access keys\n\
         \x20 access-key revoke <id>         Revoke one of them\n\
         \x20     each with --control HOST:PORT[,HOST:PORT...] (or KISEKI_CONTROL), the storage\n\
         \x20     nodes' management addresses, or data addresses where they have none,\n\
         \x20     and --ca, --cert, --key as above\n\
         \x20 unnamed list <bucket>          Your tenant's objects that no name leads to, as its\n\
         \x20                                admin: versions that were replaced are among them\n\
         \x20 unnamed name <bucket> <id> <name>   Give one a name that nothing has\n\
         \x20 unnamed remove <bucket> <id>   Remove one (IRREVERSIBLE)\n\
         \x20     with --control, --ca, --cert, --key as for access-key\n\
         \x20 rights show <bucket>|--tenant  Who may do what, as your tenant's admin\n\
         \x20 rights set <bucket>|--tenant <file>   Put what the file says in its place, in the\n\
         \x20                                form that show prints; - is the standard input\n\
         \x20 rights policy show|remove <bucket>   What narrows them: an S3 bucket policy\n\
         \x20 rights policy set <bucket> <file>    Give the bucket the policy in the file\n\
         \x20     with --control, --ca, --cert, --key as for access-key\n\
         \x20 identity-provider list         Whose tokens say who somebody of your tenant is\n\
         \x20 identity-provider set <issuer> --audience NAME [--keys <file>]\n\
         \x20                                [--groups-claim CLAIM] [--group-prefix TEXT]\n\
         \x20                                [--require CLAIM=VALUE]...   Enter or change one\n\
         \x20                                [--subject-claim CLAIM]\n\
         \x20                                [--realm REALM [--realm-in-subject] [--ignores-case]]\n\
         \x20 identity-provider keytab <issuer> <file>        Enter the keys of nfs/<name> in the realm\n\
         \x20 identity-provider remove-service-key <issuer> nfs/<name> [--version N]\n\
         \x20 identity-provider keys <issuer> <file>   Take the key set that it publishes now\n\
         \x20 identity-provider remove-key <issuer> <key id>   End what one key vouched for\n\
         \x20 identity-provider remove <issuer>\n\
         \x20 identity-provider end-sessions <issuer>|--all    Nothing issued before now counts\n\
         \x20     with --control, --ca, --cert, --key as for access-key\n\
         \x20 retention-hold set <hold-id> bucket <bucket>|tenant <tenant-id> --reason TEXT\n\
         \x20     Keep the data on the disks until the hold is released, as a cluster admin\n\
         \x20 retention-hold release <hold-id>\n\
         \x20 read-pins show <bucket>       How long a read pin of the bucket may last\n\
         \x20 read-pins longest <bucket> <seconds>|none|default   Set it, at most 300\n\
         \x20     with --control, --ca, --cert, --key as for access-key\n\
         \x20 shards by-itself show|on|off  Whether shards are split and merged, and votes moved, by themselves\n\
         \x20 shards limits [objects=N] [bytes=<size>] [writes=<size>] [floor-from=N]\n\
         \x20 shards merges [below=PCT] [after=HOURS]   When two quiet neighbours are merged; below=0: never\n\
         \x20 shards bounds <tenant> show|min=N max=N|off   How many shards the tenant's admin may ask for\n\
         \x20     as a cluster admin\n\
         \x20 shards bounds show           As above, of your tenant\n\
         \x20 bucket make <name> shards=N [keep]        A bucket that begins with N shards; keep: never merged\n\
         \x20 shards keep <bucket> show|on|PCT|off      Which of your bucket's shards are not merged\n\
         \x20     with --control, --ca, --cert, --key as for access-key\n\
         \x20 client-keys show BUCKET       Whether clients of the bucket get keys, and decrypt\n\
         \x20 client-keys accept|withdraw BUCKET   As the tenant's admin: such a key may outlive a shred\n\
         \x20 client-keys on|off BUCKET     As a cluster admin, once the tenant's has accepted it\n\
         \x20 compression show|on|off      Whether what your tenant writes is compressed\n\
         \x20     with --control, --ca, --cert, --key as for access-key\n\
         \x20 quota show [<bucket>]       How much your tenant may store, and stores\n\
         \x20 quota set [bucket <bucket>] capacity=<size>|none   Limit it, or one bucket\n\
         \x20 quota clear [bucket <bucket>]\n\
         \x20 quota show --cluster        The ceilings of all tenants, as a cluster admin\n\
         \x20 quota set tenant <id> capacity=<size>|none   Set one; also `clear tenant <id>`\n\
         \x20     a size is in bytes, or as 500GiB; with --control, … as for access-key\n\
         \x20 advisory show                Whether your tenant's jobs may give hints, and how many\n\
         \x20 advisory state enabled|draining|disabled   Switch that on, or off in two steps\n\
         \x20 advisory limits <name>=<number>|default …   hints, workflows, phases, prefetch-bytes,\n\
         \x20                                subscriptions; --cluster: for all tenants, as a\n\
         \x20                                cluster admin\n\
         \x20 cache show                   What your tenant's clients may keep on their disks\n\
         \x20 cache set <name>=<value>|default …   enabled, modes, max-bytes, metadata-ttl, staging;\n\
         \x20                                --cluster: for all tenants, as a cluster admin\n\
         \x20 operation-records show         Which records are kept of what is done with your\n\
         \x20                                tenant's data, as its admin\n\
         \x20 operation-records reads on|off [<bucket>]   Record reads and listings too\n\
         \x20 operation-records first on|off   Do nothing before there is a record of it; what\n\
         \x20                                cannot be recorded is refused\n\
         \x20 operation-records read <from> [<to>]   What was done, by whom and when; times such\n\
         \x20                                as 2026-12-28T17:00:00Z or 2026-12-28\n\
         \x20 operation-records hold show|on|off [<tenant>]   While held, no record leaves;\n\
         \x20                                a cluster admin names the tenant\n\
         \x20 operation-records limits show   How long records are kept, for a cluster admin\n\
         \x20 operation-records limits [node <id>] [<n> days] [<n> percent]\n\
         \x20 operation-records pipeline show|on|off   No record leaves before the tenant's\n\
         \x20                                receiver has it\n\
         \x20 operation-records pipeline off <tenant>   A cluster admin, once its key is destroyed\n\
         \x20 operation-records receive <directory> [once]   Be that receiver\n\
         \x20 operation-records pipeline give-up <node> <segment>   It goes on without this one\n\
         \x20 operation-records pipeline waiting   For whom how much waits, for a cluster admin\n\
         \x20     with --control, --ca, --cert, --key as for access-key\n\
         \x20 config show [--node N | --all] Show runtime knobs\n\
         \x20 --version                      Print version\n\
         \x20 help                           Show this message\n\
         \n\
         Global flags:\n\
         \x20 --json                         Emit machine-readable JSON instead of human tables\n\
         \x20 --endpoint URL                 Defaults to KISEKI_ENDPOINT or http://localhost:9090\n\
         \n\
         KISEKI_ADMIN_TOKEN is sent as the bearer token if it is set."
    );
}

/// Parse the global `--endpoint` and `--json` flags. Returns (endpoint, json, remaining index).
fn parse_globals(args: &[String]) -> (String, bool, usize) {
    let mut endpoint: Option<String> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--endpoint" => {
                i += 1;
                endpoint = args.get(i).cloned();
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other if other.starts_with("--endpoint=") => {
                endpoint = Some(other.trim_start_matches("--endpoint=").to_string());
                i += 1;
            }
            _ => break,
        }
    }

    (endpoint.unwrap_or_else(default_endpoint), json, i)
}

/// Parse the subcommand and its options from remaining args.
fn parse_subcommand(args: &[String], start: usize) -> Result<Command, String> {
    if start >= args.len() {
        return Ok(Command::Help);
    }

    let cmd = args[start].as_str();
    let mut i = start + 1;

    match cmd {
        "status" => Ok(Command::Status),
        "nodes" => Ok(Command::Nodes),
        "capacity" | "df" => Ok(Command::Capacity),
        "events" => {
            let mut severity = None;
            let mut hours = None;
            while i < args.len() {
                match args[i].as_str() {
                    "--severity" => {
                        i += 1;
                        severity = Some(args.get(i).ok_or("--severity requires a value")?.clone());
                    }
                    "--hours" => {
                        i += 1;
                        hours = Some(
                            args.get(i)
                                .ok_or("--hours requires a value")?
                                .parse::<f64>()
                                .map_err(|_| "--hours must be a number")?,
                        );
                    }
                    other => return Err(format!("unknown option for events: {other}")),
                }
                i += 1;
            }
            Ok(Command::Events { severity, hours })
        }
        "history" => {
            let mut hours = None;
            while i < args.len() {
                match args[i].as_str() {
                    "--hours" => {
                        i += 1;
                        hours = Some(
                            args.get(i)
                                .ok_or("--hours requires a value")?
                                .parse::<f64>()
                                .map_err(|_| "--hours must be a number")?,
                        );
                    }
                    other => return Err(format!("unknown option for history: {other}")),
                }
                i += 1;
            }
            Ok(Command::History { hours })
        }
        "maintenance" => {
            let asked = maintenance::parse(&args[i..]);
            asked.map(|(step, control)| Command::Maintenance { step, control })
        }
        "backup" => Ok(Command::Backup),
        "scrub" => Ok(Command::Scrub),
        "shards" if args.get(i).is_none() => Ok(Command::Shards),
        "shards" => {
            let asked = shards::parse(&args[i..]);
            asked.map(|(step, control)| Command::ShardsByItself { step, control })
        }
        "bucket" => {
            let asked = bucket::parse(&args[i..]);
            asked.map(|(make, control)| Command::MakeBucket { make, control })
        }
        "shard" => parse_shard(&args[i..]),
        "topology" => parse_topology(&args[i..]),
        "device" => parse_device(&args[i..]),
        "pool" => parse_pool(&args[i..]),
        "forwarding" => Ok(Command::Forwarding),
        "metadata-capacity" | "meta-capacity" => Ok(Command::MetadataCapacity),
        "audit" => parse_audit(&args[i..]),
        "tenant" => parse_tenant(&args[i..]),
        "snapshot" => parse_snapshot(&args[i..]),
        "drain" => parse_drain(&args[i..]),
        "keys" => parse_keys(&args[i..]),
        "access-key" => parse_access_key(&args[i..]),
        "unnamed" => parse_unnamed(&args[i..]),
        "rights" => parse_rights(&args[i..]),
        "retention-hold" => {
            let asked = retention_hold::parse(&args[i..]);
            asked.map(|(step, control)| Command::RetentionHold { step, control })
        }
        "own-key" => {
            let asked = own_key::parse(&args[i..]);
            asked.map(|(step, servers)| Command::OwnKey { step, servers })
        }
        "cache" => {
            let asked = cache::parse(&args[i..]);
            asked.map(|(step, control)| Command::Cache { step, control })
        }
        "advisory" => {
            let asked = advisory::parse(&args[i..]);
            asked.map(|(step, control)| Command::Advisory { step, control })
        }
        "quota" => {
            let asked = quota::parse(&args[i..]);
            asked.map(|(step, control)| Command::Quota { step, control })
        }
        "client-keys" => {
            let asked = client_keys::parse(&args[i..]);
            asked.map(|(step, bucket, control)| Command::ClientKeys {
                step,
                bucket,
                control,
            })
        }
        "compression" => {
            let asked = compression::parse(&args[i..]);
            asked.map(|(step, control)| Command::Compression { step, control })
        }
        "read-pins" => {
            let asked = read_pins::parse(&args[i..]);
            asked.map(|(step, control)| Command::ReadPins { step, control })
        }
        "operation-records" => {
            let asked = operation_records::parse(&args[i..]);
            asked.map(|(step, control)| Command::OperationRecords { step, control })
        }
        "identity-provider" => {
            let asked = providers::parse(&args[i..]);
            asked.map(|(step, control)| Command::IdentityProvider { step, control })
        }
        "config" => parse_config(&args[i..]),
        "version" | "--version" | "-V" => Ok(Command::Version),
        "help" | "--help" | "-h" => Ok(Command::Help),
        other => Err(format!("unknown command: {other}")),
    }
}

fn parse_device(rest: &[String]) -> Result<Command, String> {
    let sub = rest
        .first()
        .map(String::as_str)
        .ok_or("device requires a subcommand (list|show|evacuate|cancel|remove)")?;
    match sub {
        "list" => {
            let mut pool = None;
            let mut i = 1;
            while i < rest.len() {
                if rest[i] == "--pool" {
                    pool = rest.get(i + 1).cloned();
                    i += 2;
                } else {
                    return Err(format!("unknown device list flag: {}", rest[i]));
                }
            }
            Ok(Command::DeviceList { pool })
        }
        "add" => {
            let device_id = rest
                .get(1)
                .cloned()
                .ok_or("device add requires <device-id>")?;
            let mut pool = None;
            let mut capacity = 0u64;
            let mut class = String::new();
            let mut i = 2;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--pool" => {
                        pool = rest.get(i + 1).cloned();
                        i += 2;
                    }
                    "--capacity" => {
                        capacity =
                            parse_size(rest.get(i + 1).ok_or("--capacity requires a size")?)?;
                        i += 2;
                    }
                    "--class" => {
                        class = rest.get(i + 1).cloned().unwrap_or_default();
                        i += 2;
                    }
                    other => return Err(format!("unknown device add flag: {other}")),
                }
            }
            let pool = pool.ok_or("device add requires --pool <name>")?;
            Ok(Command::DeviceAdd {
                device_id,
                pool,
                capacity,
                class,
            })
        }
        "show" | "cancel" | "remove" => {
            let device_id = rest.get(1).cloned();
            let device_id = device_id.ok_or(format!("device {sub} requires <device-id>"))?;
            Ok(match sub {
                "show" => Command::DeviceShow { device_id },
                "cancel" => Command::DeviceCancel { device_id },
                _ => Command::DeviceRemove { device_id },
            })
        }
        "evacuate" => {
            let device_id = rest
                .get(1)
                .cloned()
                .ok_or("device evacuate requires <device-id>")?;
            let mut throughput = 0u64;
            if let Some(p) = rest.iter().position(|a| a == "--throughput") {
                throughput = rest
                    .get(p + 1)
                    .ok_or("--throughput requires a value (MB/s)")?
                    .parse()
                    .map_err(|e| format!("--throughput: {e}"))?;
            }
            Ok(Command::DeviceEvacuate {
                device_id,
                throughput,
            })
        }
        other => Err(format!("unknown device subcommand: {other}")),
    }
}

fn parse_pool(rest: &[String]) -> Result<Command, String> {
    let sub = rest
        .first()
        .map(String::as_str)
        .ok_or("pool requires a subcommand (list|describe|create|rebalance|set-threshold)")?;
    match sub {
        "rebalance" => {
            let pool = rest
                .get(1)
                .cloned()
                .ok_or("pool rebalance requires <pool-name>")?;
            let mut throughput = 0u64;
            if let Some(p) = rest.iter().position(|a| a == "--throughput") {
                throughput = rest
                    .get(p + 1)
                    .ok_or("--throughput requires a value (MB/s)")?
                    .parse()
                    .map_err(|e| format!("--throughput: {e}"))?;
            }
            Ok(Command::PoolRebalance { pool, throughput })
        }
        "set-threshold" => {
            let pool = rest
                .get(1)
                .cloned()
                .ok_or("pool set-threshold requires <pool-name>")?;
            let pct = |flag: &str| -> Result<u32, String> {
                match rest.iter().position(|a| a == flag) {
                    Some(p) => rest
                        .get(p + 1)
                        .ok_or_else(|| format!("{flag} requires a percentage"))?
                        .parse()
                        .map_err(|e| format!("{flag}: {e}")),
                    None => Ok(0),
                }
            };
            Ok(Command::PoolSetThreshold {
                pool,
                warning: pct("--warning")?,
                critical: pct("--critical")?,
                readonly: pct("--readonly")?,
                target: pct("--target")?,
            })
        }
        "list" => Ok(Command::PoolList),
        "describe" => {
            let pool = rest
                .get(1)
                .cloned()
                .ok_or("pool describe requires <pool-name>")?;
            Ok(Command::PoolDescribe { pool })
        }
        "create" => {
            let pool = rest
                .get(1)
                .cloned()
                .ok_or("pool create requires <pool-name>")?;
            // String-valued flags.
            let flag = |name: &str| -> Option<String> {
                rest.iter()
                    .position(|a| a == name)
                    .and_then(|p| rest.get(p + 1).cloned())
            };
            // Numeric flags with parse.
            let num_u64 = |name: &str| -> Result<u64, String> {
                match flag(name) {
                    Some(s) => s.parse().map_err(|e| format!("{name}: {e}")),
                    None => Ok(0),
                }
            };
            let num_u32 = |name: &str| -> Result<u32, String> {
                match flag(name) {
                    Some(s) => s.parse().map_err(|e| format!("{name}: {e}")),
                    None => Ok(0),
                }
            };
            // Allow `--initial-capacity 100GiB` shorthand via parse_size.
            let initial_capacity_bytes = match flag("--initial-capacity") {
                Some(s) => parse_size(&s).map_err(|e| format!("--initial-capacity: {e}"))?,
                None => 0,
            };
            let inline_threshold_bytes = match flag("--inline-threshold") {
                Some(s) => parse_size(&s).map_err(|e| format!("--inline-threshold: {e}"))?,
                None => 0,
            };
            let replication_ceiling_bytes = match flag("--replication-ceiling") {
                Some(s) => parse_size(&s).map_err(|e| format!("--replication-ceiling: {e}"))?,
                None => 0,
            };
            let requires_migration = rest.iter().any(|a| a == "--slab-ec");
            Ok(Command::PoolCreate {
                pool,
                role: flag("--role").unwrap_or_default(),
                device_class: flag("--device-class").unwrap_or_default(),
                durability_kind: flag("--durability").unwrap_or_default(),
                replication_copies: num_u32("--replication-copies")?,
                ec_data_shards: num_u32("--ec-data")?,
                ec_parity_shards: num_u32("--ec-parity")?,
                initial_capacity_bytes,
                inline_threshold_bytes,
                replication_ceiling_bytes,
                requires_migration,
            })
            .inspect(|_| {
                let _ = num_u64; // num_u64 reserved for future numeric flags.
            })
        }
        other => Err(format!("unknown pool subcommand: {other}")),
    }
}

fn parse_shard(rest: &[String]) -> Result<Command, String> {
    let sub = rest
        .first()
        .ok_or("shard requires a subcommand (split|merge)")?;
    match sub.as_str() {
        "split" => {
            let shard_id = rest
                .get(1)
                .cloned()
                .ok_or("shard split requires <shard-id> (a UUID)")?;
            let mut pivot_key = String::new();
            let mut i = 2;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--pivot" | "--split-key" => {
                        i += 1;
                        pivot_key = rest
                            .get(i)
                            .cloned()
                            .ok_or("--pivot requires a 64-char hex value")?;
                    }
                    other => return Err(format!("unknown shard split flag: {other}")),
                }
                i += 1;
            }
            Ok(Command::ShardSplit {
                shard_id,
                pivot_key,
            })
        }
        "merge" => {
            let left_shard_id = rest
                .get(1)
                .cloned()
                .ok_or("shard merge requires <left-shard-id> <right-shard-id>")?;
            let right_shard_id = rest
                .get(2)
                .cloned()
                .ok_or("shard merge requires <right-shard-id> as second arg")?;
            if rest.len() > 3 {
                return Err(format!("unknown shard merge args: {:?}", &rest[3..]));
            }
            Ok(Command::ShardMerge {
                left_shard_id,
                right_shard_id,
            })
        }
        other => Err(format!(
            "unknown shard subcommand: {other} (try: shard split | shard merge)"
        )),
    }
}

/// `topology namespace-create <namespace-id> --tenant <uuid> [--shards N]`
fn parse_topology(rest: &[String]) -> Result<Command, String> {
    let sub = rest
        .first()
        .ok_or("topology requires a subcommand (namespace-create)")?;
    match sub.as_str() {
        "namespace-create" => {
            let namespace_id = rest
                .get(1)
                .cloned()
                .ok_or("topology namespace-create requires <namespace-id>")?;
            let mut tenant_id: Option<String> = None;
            let mut shards: Option<u32> = None;
            let mut compliance: Vec<String> = Vec::new();
            let mut tiers: Vec<(String, u64)> = Vec::new();
            let mut inline_pool: Option<String> = None;
            let mut replicated_pool: Option<String> = None;
            let mut ec_pool: Option<String> = None;
            let mut i = 2;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--tenant" | "--tenant-id" => {
                        i += 1;
                        tenant_id = rest.get(i).cloned();
                        i += 1;
                    }
                    "--shards" => {
                        i += 1;
                        let raw = rest.get(i).ok_or("--shards requires a positive u32")?;
                        let n: u32 = raw.parse().map_err(|e| format!("--shards: {raw}: {e}"))?;
                        if n == 0 {
                            return Err("--shards must be > 0".into());
                        }
                        shards = Some(n);
                        i += 1;
                    }
                    "--compliance" => {
                        i += 1;
                        let tag = rest
                            .get(i)
                            .ok_or("--compliance requires hipaa, gdpr or revfadp")?;
                        compliance.push(tag.clone());
                        i += 1;
                    }
                    // ADR-045 §D3: --tier <class>=<quota>, repeatable.
                    // Order is the spill order. <quota> accepts size
                    // suffixes (10T / 500G / 0 = unbounded).
                    "--tier" | "--class" => {
                        i += 1;
                        let raw = rest
                            .get(i)
                            .ok_or("--tier requires <class>=<quota> (e.g. fast=10T)")?;
                        let (class, quota) = match raw.split_once('=') {
                            Some((c, q)) => (c.to_owned(), parse_size(q)?),
                            // `--class fast` sugar = unbounded.
                            None => (raw.clone(), 0),
                        };
                        if !matches!(class.as_str(), "fast" | "bulk" | "cold") {
                            return Err(format!(
                                "--tier class must be fast|bulk|cold, got '{class}'"
                            ));
                        }
                        tiers.push((class, quota));
                        i += 1;
                    }
                    // ADR-024 amendment §"three-tier durability" — per-band pool overrides.
                    "--inline-pool" => {
                        i += 1;
                        inline_pool = Some(
                            rest.get(i)
                                .ok_or("--inline-pool requires a pool name")?
                                .clone(),
                        );
                        i += 1;
                    }
                    "--replicated-pool" => {
                        i += 1;
                        replicated_pool = Some(
                            rest.get(i)
                                .ok_or("--replicated-pool requires a pool name")?
                                .clone(),
                        );
                        i += 1;
                    }
                    "--ec-pool" => {
                        i += 1;
                        ec_pool = Some(
                            rest.get(i)
                                .ok_or("--ec-pool requires a pool name")?
                                .clone(),
                        );
                        i += 1;
                    }
                    other => {
                        return Err(format!("unknown topology namespace-create flag: {other}"));
                    }
                }
            }
            let tenant_id =
                tenant_id.ok_or("topology namespace-create requires --tenant <uuid>")?;
            Ok(Command::TopologyCreateNamespace {
                namespace_id,
                tenant_id,
                shards,
                tiers,
                inline_pool,
                replicated_pool,
                ec_pool,
                compliance,
            })
        }
        "namespace-set-read-staleness" => {
            let [_, namespace_id, max_age] = rest else {
                return Err(
                    "topology namespace-set-read-staleness requires <namespace-id> <ms>|default"
                        .into(),
                );
            };
            let max_age_ms = match max_age.as_str() {
                "default" => None,
                ms => Some(ms.parse().map_err(|e| format!("{ms}: {e}"))?),
            };
            Ok(Command::TopologyNamespaceSetReadStaleness {
                namespace_id: namespace_id.clone(),
                max_age_ms,
            })
        }
        "namespace-set-size-band-pools" => {
            let namespace_id = rest
                .get(1)
                .cloned()
                .ok_or("topology namespace-set-size-band-pools requires <namespace-id>")?;
            let mut inline_pool: Option<String> = None;
            let mut replicated_pool: Option<String> = None;
            let mut ec_pool: Option<String> = None;
            let mut i = 2;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--inline-pool" => {
                        i += 1;
                        inline_pool = Some(
                            rest.get(i)
                                .ok_or("--inline-pool requires a pool name")?
                                .clone(),
                        );
                        i += 1;
                    }
                    "--replicated-pool" => {
                        i += 1;
                        replicated_pool = Some(
                            rest.get(i)
                                .ok_or("--replicated-pool requires a pool name")?
                                .clone(),
                        );
                        i += 1;
                    }
                    "--ec-pool" => {
                        i += 1;
                        ec_pool = Some(
                            rest.get(i)
                                .ok_or("--ec-pool requires a pool name")?
                                .clone(),
                        );
                        i += 1;
                    }
                    other => {
                        return Err(format!(
                            "unknown topology namespace-set-size-band-pools flag: {other}"
                        ));
                    }
                }
            }
            if inline_pool.is_none() && replicated_pool.is_none() && ec_pool.is_none() {
                return Err("topology namespace-set-size-band-pools requires at least one of --inline-pool / --replicated-pool / --ec-pool (use 'default' to clear)".into());
            }
            Ok(Command::TopologyNamespaceSetSizeBandPools {
                namespace_id,
                inline_pool,
                replicated_pool,
                ec_pool,
            })
        }
        "namespace-set-tier-policy" => {
            let namespace_id = rest
                .get(1)
                .cloned()
                .ok_or("topology namespace-set-tier-policy requires <namespace-id>")?;
            let mut tiers: Vec<(String, u64)> = Vec::new();
            let mut i = 2;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--tier" | "--class" => {
                        i += 1;
                        let raw = rest
                            .get(i)
                            .ok_or("--tier requires <class>=<quota> (e.g. fast=10T)")?;
                        let (class, quota) = match raw.split_once('=') {
                            Some((c, q)) => (c.to_owned(), parse_size(q)?),
                            None => (raw.clone(), 0),
                        };
                        if !matches!(class.as_str(), "fast" | "bulk" | "cold") {
                            return Err(format!(
                                "--tier class must be fast|bulk|cold, got '{class}'"
                            ));
                        }
                        tiers.push((class, quota));
                        i += 1;
                    }
                    other => {
                        return Err(format!(
                            "unknown topology namespace-set-tier-policy flag: {other}"
                        ));
                    }
                }
            }
            Ok(Command::TopologyNamespaceSetTierPolicy {
                namespace_id,
                tiers,
            })
        }
        other => Err(format!(
            "unknown topology subcommand: {other} (try: topology namespace-create | namespace-set-read-staleness | namespace-set-tier-policy | namespace-set-size-band-pools)"
        )),
    }
}

fn parse_audit(rest: &[String]) -> Result<Command, String> {
    let sub = rest.first().ok_or("audit requires a subcommand (query)")?;
    if sub != "query" {
        return Err(format!("unknown audit subcommand: {sub}"));
    }
    let mut tenant = None;
    let mut event_type = None;
    let mut limit = None;
    let mut from = None;
    let mut local_only = false;
    let mut i = 1;
    while i < rest.len() {
        match rest[i].as_str() {
            "--tenant" => {
                i += 1;
                tenant = Some(rest.get(i).ok_or("--tenant requires a value")?.clone());
            }
            "--type" => {
                i += 1;
                event_type = Some(rest.get(i).ok_or("--type requires a value")?.clone());
            }
            "--limit" => {
                i += 1;
                limit = Some(
                    rest.get(i)
                        .ok_or("--limit requires a value")?
                        .parse::<usize>()
                        .map_err(|_| "--limit must be a positive integer")?,
                );
            }
            "--from" => {
                i += 1;
                from = Some(
                    rest.get(i)
                        .ok_or("--from requires a value")?
                        .parse::<u64>()
                        .map_err(|_| "--from must be a positive integer")?,
                );
            }
            "--local-only" => {
                local_only = true;
            }
            other => return Err(format!("unknown audit query option: {other}")),
        }
        i += 1;
    }
    Ok(Command::AuditQuery {
        tenant,
        event_type,
        limit,
        from,
        local_only,
    })
}

/// What a read of a tenant's data relies on (I-T4, I-A7): the tenant's
/// approval, or, on a server that opted in, only the tenant's name.
#[derive(Debug, Default, PartialEq, Eq)]
struct TenantAccess {
    access_request: Option<String>,
    tenant: Option<String>,
}

impl TenantAccess {
    /// Take the option at `rest[*i]` if it is one of these.
    fn take(&mut self, rest: &[String], i: &mut usize) -> Result<bool, String> {
        let slot = match rest[*i].as_str() {
            "--access-request" => &mut self.access_request,
            "--tenant" => &mut self.tenant,
            _ => return Ok(false),
        };
        let value = rest
            .get(*i + 1)
            .ok_or_else(|| format!("{} requires a value", rest[*i]))?;
        *slot = Some(value.clone());
        *i += 2;
        Ok(true)
    }

    /// `path` with these as query parameters.
    fn on(&self, path: &str) -> String {
        let mut out = path.to_owned();
        for (key, value) in [
            ("access_request", &self.access_request),
            ("tenant", &self.tenant),
        ] {
            if let Some(v) = value {
                out.push(if out.contains('?') { '&' } else { '?' });
                let _ = write!(out, "{key}={}", url_encode(v));
            }
        }
        out
    }
}

fn parse_tenant(rest: &[String]) -> Result<Command, String> {
    let sub = rest
        .first()
        .ok_or("tenant requires a subcommand (list, create-org, create-project, create-workload, create-namespace, describe, delete)")?;
    match sub.as_str() {
        "list" => {
            // optional --type flag; default = orgs
            let mut kind = String::from("org");
            let mut access = TenantAccess::default();
            let mut i = 1;
            while i < rest.len() {
                if access.take(rest, &mut i)? {
                    continue;
                }
                match rest[i].as_str() {
                    "--type" => {
                        i += 1;
                        kind = rest.get(i).ok_or("--type requires a value")?.clone();
                    }
                    other => return Err(format!("unknown tenant list option: {other}")),
                }
                i += 1;
            }
            Ok(Command::TenantList { kind, access })
        }
        "create-org" => {
            let name = rest.get(1).ok_or("create-org requires <name>")?.clone();
            Ok(Command::TenantCreateOrg { name })
        }
        "create-project" => {
            let org_id = rest
                .get(1)
                .ok_or("create-project requires <org-id> <name>")?
                .clone();
            let name = rest
                .get(2)
                .ok_or("create-project requires <org-id> <name>")?
                .clone();
            Ok(Command::TenantCreateProject { org_id, name })
        }
        "create-workload" => {
            let project_id = rest
                .get(1)
                .ok_or("create-workload requires <project-id> <name>")?
                .clone();
            let name = rest
                .get(2)
                .ok_or("create-workload requires <project-id> <name>")?
                .clone();
            Ok(Command::TenantCreateWorkload { project_id, name })
        }
        "create-namespace" => {
            let workload_id = rest
                .get(1)
                .ok_or("create-namespace requires <workload-id> <name>")?
                .clone();
            let name = rest
                .get(2)
                .ok_or("create-namespace requires <workload-id> <name>")?
                .clone();
            Ok(Command::TenantCreateNamespace { workload_id, name })
        }
        "describe" => {
            let id = rest.get(1).ok_or("describe requires <id>")?.clone();
            let mut access = TenantAccess::default();
            let mut i = 2;
            while i < rest.len() {
                if !access.take(rest, &mut i)? {
                    return Err(format!("unknown tenant describe option: {}", rest[i]));
                }
            }
            Ok(Command::TenantDescribe { id, access })
        }
        "delete" => {
            let id = rest.get(1).ok_or("delete requires <id>")?.clone();
            let mut yes = false;
            let mut i = 2;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--yes" => yes = true,
                    other => return Err(format!("unknown tenant delete option: {other}")),
                }
                i += 1;
            }
            Ok(Command::TenantDelete { id, yes })
        }
        other => Err(format!("unknown tenant subcommand: {other}")),
    }
}

fn parse_snapshot(rest: &[String]) -> Result<Command, String> {
    let sub = rest
        .first()
        .ok_or("snapshot requires a subcommand (create, list, restore)")?;
    match sub.as_str() {
        "create" => {
            let mut note = None;
            let mut i = 1;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--note" => {
                        i += 1;
                        note = Some(rest.get(i).ok_or("--note requires a value")?.clone());
                    }
                    other => return Err(format!("unknown snapshot create option: {other}")),
                }
                i += 1;
            }
            Ok(Command::SnapshotCreate { note })
        }
        "list" => Ok(Command::SnapshotList),
        "restore" => {
            let id = rest.get(1).ok_or("restore requires <snapshot-id>")?.clone();
            Ok(Command::SnapshotRestore { snapshot_id: id })
        }
        other => Err(format!("unknown snapshot subcommand: {other}")),
    }
}

fn parse_drain(rest: &[String]) -> Result<Command, String> {
    let head = rest
        .first()
        .ok_or("drain requires <node-id> or 'status' / 'cancel' / 'force'")?;
    match head.as_str() {
        "status" => Ok(Command::DrainStatus),
        "force" => {
            let asked = forced::parse(&rest[1..]);
            asked.map(|(step, control)| Command::DrainForce { step, control })
        }
        "cancel" => {
            let id = rest
                .get(1)
                .ok_or("drain cancel requires <node-id>")?
                .parse::<u64>()
                .map_err(|_| "node-id must be a positive integer")?;
            Ok(Command::DrainCancel { node_id: id })
        }
        other => {
            let id = other
                .parse::<u64>()
                .map_err(|_| format!("drain expects a node-id, got '{other}'"))?;
            Ok(Command::Drain { node_id: id })
        }
    }
}

fn parse_keys(rest: &[String]) -> Result<Command, String> {
    let sub = rest.first().ok_or(
        "keys requires a subcommand (status, rotate, retire, destroy, shred, break-glass)",
    )?;
    match sub.as_str() {
        "status" => Ok(Command::KeysStatus),
        "rotate" => parse_keys_rotate(&rest[1..]),
        "retire" => parse_keys_retire(&rest[1..]),
        "destroy" => parse_keys_destroy(&rest[1..]),
        "break-glass" => parse_break_glass(&rest[1..]),
        "shred" => parse_keys_shred(&rest[1..]),
        other => Err(format!("unknown keys subcommand: {other}")),
    }
}

/// The value after the flag at `rest[*i]`; advances `i` past it.
fn flag_value(rest: &[String], i: &mut usize) -> Result<String, String> {
    *i += 1;
    rest.get(*i)
        .cloned()
        .ok_or_else(|| format!("{} requires a value", rest[*i - 1]))
}

/// The flags that name servers, as given so far; the environment fills the
/// rest.
struct ServerFlags {
    /// `--keyserver` or `--control`.
    flag: &'static str,
    /// The variable in its place.
    variable: &'static str,
    addr: Option<String>,
    ca: Option<String>,
    cert: Option<String>,
    key: Option<String>,
}

impl ServerFlags {
    fn keyservers() -> Self {
        Self::from_env("--keyserver", "KISEKI_KEYSERVER")
    }

    fn from_env(flag: &'static str, variable: &'static str) -> Self {
        let env = |k: &str| std::env::var(k).ok();
        Self {
            flag,
            variable,
            addr: env(variable),
            ca: env("KISEKI_ADMIN_CA"),
            cert: env("KISEKI_ADMIN_CERT"),
            key: env("KISEKI_ADMIN_KEY"),
        }
    }

    /// Take the flag at `rest[*i]` with its value if it is one of these.
    fn take(&mut self, rest: &[String], i: &mut usize) -> Result<bool, String> {
        let slot = match rest[*i].as_str() {
            flag if flag == self.flag => &mut self.addr,
            "--ca" => &mut self.ca,
            "--cert" => &mut self.cert,
            "--key" => &mut self.key,
            _ => return Ok(false),
        };
        *slot = Some(flag_value(rest, i)?);
        Ok(true)
    }

    fn target(self, command: &str) -> Result<ServerTarget, String> {
        let need =
            |v: Option<String>, what: &str| v.ok_or_else(|| format!("{command} requires {what}"));
        let (flag, variable) = (self.flag, self.variable);
        let missing = format!("{flag} HOST:PORT[,HOST:PORT...] (or {variable})");
        let addrs: Vec<String> = need(self.addr, &missing)?
            .split(',')
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .collect();
        if addrs.is_empty() {
            return Err(format!("{command}: {flag} names no address"));
        }
        Ok(ServerTarget {
            addrs,
            ca: need(self.ca, "--ca PEM (or KISEKI_ADMIN_CA)")?,
            cert: need(self.cert, "--cert PEM (or KISEKI_ADMIN_CERT)")?,
            key: need(self.key, "--key PEM (or KISEKI_ADMIN_KEY)")?,
        })
    }
}

fn parse_access_key(rest: &[String]) -> Result<Command, String> {
    let sub = rest.first().map(String::as_str);
    let mut i = 1;
    let step = match sub {
        Some("create") => AccessKeyStep::Create,
        Some("list") => AccessKeyStep::List,
        Some("revoke") => {
            i = 2;
            let id = rest.get(1).filter(|id| !id.starts_with("--"));
            AccessKeyStep::Revoke {
                id: id.ok_or("access-key revoke requires <id>")?.clone(),
            }
        }
        Some(other) => return Err(format!("unknown access-key subcommand: {other}")),
        None => return Err("access-key requires a subcommand (create, list, revoke)".into()),
    };
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    while i < rest.len() {
        if !flags.take(rest, &mut i)? {
            return Err(format!("unknown access-key option: {}", rest[i]));
        }
        i += 1;
    }
    let control = flags.target("access-key")?;
    Ok(Command::AccessKey { step, control })
}

fn parse_unnamed(rest: &[String]) -> Result<Command, String> {
    let words = rest.iter().take_while(|word| !word.starts_with("--"));
    let words: Vec<&str> = words.map(String::as_str).collect();
    let (bucket, step) = match words[..] {
        ["list", bucket] => (bucket, UnnamedStep::List),
        ["name", bucket, id, name] => {
            let (id, name) = (id.to_owned(), name.to_owned());
            (bucket, UnnamedStep::Name { id, name })
        }
        ["remove", bucket, id] => (bucket, UnnamedStep::Remove { id: id.to_owned() }),
        _ => {
            return Err(
                "unnamed takes `list <bucket>`, `name <bucket> <id> <name>` \
                        or `remove <bucket> <id>`"
                    .into(),
            )
        }
    };
    let bucket = bucket.to_owned();
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let mut i = words.len();
    while i < rest.len() {
        if !flags.take(rest, &mut i)? {
            return Err(format!("unknown unnamed option: {}", rest[i]));
        }
        i += 1;
    }
    let control = flags.target("unnamed")?;
    Ok(Command::Unnamed {
        step,
        bucket,
        control,
    })
}

fn parse_rights(rest: &[String]) -> Result<Command, String> {
    use rights::{Of, Step};
    let mut flags = ServerFlags::from_env("--control", "KISEKI_CONTROL");
    let (mut words, mut tenant) = (Vec::new(), false);
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "--tenant" {
            tenant = true;
        } else if !rest[i].starts_with("--") {
            words.push(rest[i].clone());
        } else if !flags.take(rest, &mut i)? {
            return Err(format!("unknown rights option: {}", rest[i]));
        }
        i += 1;
    }
    let mut words = words.into_iter().peekable();
    let policy = words.next_if(|word| word == "policy").is_some();
    if policy && tenant {
        return Err("a policy is a bucket's, not the tenant's".into());
    }
    let step = words.next();
    let of = if tenant {
        Some(Of::Tenant)
    } else {
        words.next().map(Of::Bucket)
    };
    let step = match (policy, step.as_deref()) {
        (false, Some("show")) => Some(Step::Show),
        (false, Some("set")) => words.next().map(|file| Step::Set { file }),
        (true, Some("show")) => Some(Step::ShowPolicy),
        (true, Some("set")) => words.next().map(|file| Step::SetPolicy { file }),
        (true, Some("remove")) => Some(Step::RemovePolicy),
        _ => None,
    };
    let (Some(step), Some(of), None) = (step, of, words.next()) else {
        return Err(
            "rights takes `show <bucket>|--tenant`, `set <bucket>|--tenant <file>`, or \
             `policy show|set|remove <bucket> [<file>]`"
                .into(),
        );
    };
    let control = flags.target("rights")?;
    Ok(Command::Rights { step, of, control })
}

fn parse_keys_rotate(rest: &[String]) -> Result<Command, String> {
    let mut flags = ServerFlags::keyservers();
    let mut reason = None;
    let mut i = 0;
    while i < rest.len() {
        if !flags.take(rest, &mut i)? {
            match rest[i].as_str() {
                "--reason" => reason = Some(flag_value(rest, &mut i)?),
                other => return Err(format!("unknown keys rotate option: {other}")),
            }
        }
        i += 1;
    }
    Ok(Command::KeysRotate {
        reason: reason
            .filter(|r| !r.trim().is_empty())
            .ok_or("keys rotate requires --reason TEXT")?,
        keyserver: flags.target("keys rotate")?,
    })
}

/// A step of a retirement of old epochs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetireStep {
    /// This epoch and all before it.
    UpTo(u64),
    Cancel(uuid::Uuid),
}

fn parse_keys_retire(rest: &[String]) -> Result<Command, String> {
    let mut flags = ServerFlags::keyservers();
    let (mut reason, mut step) = (None, None);
    let mut i = 0;
    while i < rest.len() {
        if !flags.take(rest, &mut i)? {
            let one = match rest[i].as_str() {
                "--reason" => {
                    reason = Some(flag_value(rest, &mut i)?);
                    None
                }
                "--up-to" => {
                    let epoch = flag_value(rest, &mut i)?;
                    let epoch = epoch.parse();
                    Some(RetireStep::UpTo(
                        epoch.map_err(|_| "--up-to takes an epoch's number")?,
                    ))
                }
                "--cancel" => {
                    let id = flag_value(rest, &mut i)?;
                    let id = id.parse();
                    Some(RetireStep::Cancel(
                        id.map_err(|_| "--cancel takes a retirement's id")?,
                    ))
                }
                other => return Err(format!("unknown keys retire option: {other}")),
            };
            if one.is_some() && step.is_some() {
                return Err("keys retire takes one of --up-to and --cancel".into());
            }
            step = step.or(one);
        }
        i += 1;
    }
    Ok(Command::KeysRetire {
        step: step.ok_or("keys retire requires --up-to EPOCH or --cancel ID")?,
        reason: reason
            .filter(|r| !r.trim().is_empty())
            .ok_or("keys retire requires --reason TEXT")?,
        keyserver: flags.target("keys retire")?,
    })
}

fn parse_keys_destroy(rest: &[String]) -> Result<Command, String> {
    let mut flags = ServerFlags::keyservers();
    let (mut reason, mut retirement, mut yes) = (None, None, false);
    let mut i = 0;
    while i < rest.len() {
        if !flags.take(rest, &mut i)? {
            match rest[i].as_str() {
                "--yes" => yes = true,
                "--reason" => reason = Some(flag_value(rest, &mut i)?),
                "--retirement" => {
                    let id = flag_value(rest, &mut i)?;
                    let id = id.parse::<uuid::Uuid>();
                    retirement = Some(id.map_err(|_| "--retirement takes a retirement's id")?);
                }
                other => return Err(format!("unknown keys destroy option: {other}")),
            }
        }
        i += 1;
    }
    Ok(Command::KeysDestroy {
        retirement: retirement.ok_or("keys destroy requires --retirement ID")?,
        reason: reason
            .filter(|r| !r.trim().is_empty())
            .ok_or("keys destroy requires --reason TEXT")?,
        keyserver: flags.target("keys destroy")?,
        yes,
    })
}

/// ADR-010 §4: shred although data has to be retained and is under no hold.
const WITHOUT_HOLD_CHECK: &str = "--without-hold-check";

fn parse_keys_shred(rest: &[String]) -> Result<Command, String> {
    let tenant_id = rest
        .first()
        .filter(|id| !id.starts_with("--"))
        .ok_or("keys shred requires <tenant-id>")?
        .clone();
    let mut flags = ServerFlags::keyservers();
    let (mut yes, mut without, mut reason) = (false, false, None);
    let mut i = 1;
    while i < rest.len() {
        if !flags.take(rest, &mut i)? {
            match rest[i].as_str() {
                "--yes" => yes = true,
                WITHOUT_HOLD_CHECK => without = true,
                "--reason" => reason = Some(flag_value(rest, &mut i)?),
                other => return Err(format!("unknown keys shred option: {other}")),
            }
        }
        i += 1;
    }
    let reason = reason.filter(|r| !r.trim().is_empty());
    if without != reason.is_some() {
        return Err(format!(
            "keys shred: {WITHOUT_HOLD_CHECK} and --reason TEXT go together"
        ));
    }
    Ok(Command::KeysShred {
        tenant_id,
        unchecked: reason,
        keyserver: flags.target("keys shred")?,
        yes,
    })
}

fn parse_break_glass(rest: &[String]) -> Result<Command, String> {
    let sub = rest
        .first()
        .ok_or("keys break-glass requires propose, approve, respond or execute")?;
    let arg = rest
        .get(1)
        .ok_or_else(|| format!("keys break-glass {sub} requires an argument"))?
        .clone();
    let mut flags = ServerFlags::keyservers();
    let (mut reason, mut answer, mut yes) = (None, None, false);
    let mut without_hold_check = false;
    let mut i = 2;
    while i < rest.len() {
        if !flags.take(rest, &mut i)? {
            match rest[i].as_str() {
                "--reason" => reason = Some(flag_value(rest, &mut i)?),
                "--acknowledge" => answer = Some(true),
                "--object" => answer = Some(false),
                "--yes" => yes = true,
                WITHOUT_HOLD_CHECK => without_hold_check = true,
                other => return Err(format!("unknown keys break-glass option: {other}")),
            }
        }
        i += 1;
    }
    let request_id = || {
        arg.parse::<u64>()
            .map_err(|_| format!("request id `{arg}` is not a number"))
    };
    if without_hold_check && sub == "execute" {
        return Err(format!(
            "{WITHOUT_HOLD_CHECK} is proposed, approved and acknowledged; execute follows it"
        ));
    }
    let step = match sub.as_str() {
        "propose" => BreakGlassStep::Propose {
            without_hold_check,
            tenant_id: arg.clone(),
            reason: reason
                .filter(|r| !r.trim().is_empty())
                .ok_or("keys break-glass propose requires --reason TEXT")?,
        },
        "approve" => BreakGlassStep::Approve {
            without_hold_check,
            request_id: request_id()?,
        },
        "respond" => BreakGlassStep::Respond {
            without_hold_check,
            request_id: request_id()?,
            acknowledge: answer
                .ok_or("keys break-glass respond requires --acknowledge or --object")?,
        },
        "execute" => BreakGlassStep::Execute {
            request_id: request_id()?,
        },
        other => return Err(format!("unknown keys break-glass step: {other}")),
    };
    Ok(Command::KeysBreakGlass {
        step,
        keyserver: flags.target("keys break-glass")?,
        yes,
    })
}

/// Run `call` on the key group's leader. A keyserver that cannot be reached,
/// or that says it does not lead, has attempted nothing, so the next one is
/// asked. Any other failure ends it: the change may have been made.
fn on_key_leader<T, F>(
    ks: &ServerTarget,
    call: impl Fn(tonic::transport::Channel) -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, tonic::Status>>,
{
    // A round to confirm the leader (5 s), two audit records (15 s each) and
    // the change (10 s). Before keys are destroyed all nodes are asked (8 s).
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(60);
    let asked = Asked {
        what: "keyserver",
        role: kiseki_transport::roles::ROLE_KEYSERVER,
        not_leader: kiseki_keymanager::grpc::NOT_LEADER,
        limit: LIMIT,
    };
    on_leader(ks, &asked, call)
}

/// Run `call` on the storage node that leads the control plane.
fn on_control_leader<T, F>(
    control: &ServerTarget,
    call: impl Fn(tonic::transport::Channel) -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, tonic::Status>>,
{
    // The caller's turn (10 s), two audit records (15 s each) and the change
    // (20 s); before them the tenant's keys from a keyserver.
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(90);
    let asked = Asked {
        what: "storage node",
        role: kiseki_transport::roles::ROLE_FABRIC,
        not_leader: kiseki_control::access_keys::NOT_LEADER,
        limit: LIMIT,
    };
    on_leader(control, &asked, call)
}

/// The servers that a command asks.
struct Asked {
    what: &'static str,
    /// The role that their certificates must carry.
    role: &'static str,
    /// What one that does not lead says, having attempted nothing.
    not_leader: &'static str,
    limit: std::time::Duration,
}

fn on_leader<T, F>(
    servers: &ServerTarget,
    asked: &Asked,
    call: impl Fn(tonic::transport::Channel) -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, tonic::Status>>,
{
    on_named_leader(servers, asked, |channel, _| call(channel))
}

/// As [`on_leader`]; `call` also gets the name in the server's certificate. What a server says of
/// itself is no proof of who it is.
fn on_named_leader<T, F>(
    servers: &ServerTarget,
    asked: &Asked,
    call: impl Fn(tonic::transport::Channel, String) -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, tonic::Status>>,
{
    use kiseki_keymanager::keyserver_client as client;
    let what = asked.what;
    let cfg = client::KeyserverClientConfig {
        addrs: servers.addrs.clone(),
        ca_path: (&servers.ca).into(),
        cert_path: (&servers.cert).into(),
        key_path: (&servers.key).into(),
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    rt.block_on(async {
        let mut passed = Vec::new();
        for addr in &servers.addrs {
            let channel = client::mtls_channel_to(&cfg, addr, asked.role, asked.limit);
            let (channel, leaf) = match channel.await {
                Ok(there) => there,
                Err(e) => {
                    passed.push(format!("{what} {e}"));
                    continue;
                }
            };
            let name = kiseki_transport::roles::unique_cluster_role_id(&leaf, asked.role);
            match call(channel, name.unwrap_or_default()).await {
                Ok(answer) => return Ok(answer),
                Err(s) if s.message() == asked.not_leader => {
                    passed.push(format!("{what} {addr}: {}", asked.not_leader));
                }
                Err(s) => return Err(format!("{what} {addr}: {:?}: {}", s.code(), s.message())),
            }
        }
        Err(passed.join("; "))
    })
}

/// Create, list or revoke the S3 access keys of the tenant whose admin's
/// certificate this is (ADR-058 D2).
fn run_access_key(
    step: &AccessKeyStep,
    control: &ServerTarget,
    json: bool,
) -> Result<String, String> {
    use kiseki_proto::v1 as pb;
    use pb::control_service_client::ControlServiceClient as Client;
    match step {
        AccessKeyStep::Create => {
            let made = on_control_leader(control, |channel| async move {
                let made = Client::new(channel)
                    .create_access_key(pb::CreateAccessKeyRequest {})
                    .await?
                    .into_inner();
                let none = || tonic::Status::internal("the server named no access key");
                Ok((made.access_key.ok_or_else(none)?, made.secret_access_key))
            })
            .map_err(|e| {
                format!("{e}\nIf `access-key list` shows a key whose secret nobody has, revoke it.")
            })?;
            let (pb::AccessKey { access_key_id, .. }, secret) = made;
            Ok(if json {
                format!(
                    r#"{{"access_key_id":"{}","secret_access_key":"{}"}}"#,
                    json_escape(&access_key_id),
                    json_escape(&secret)
                )
            } else {
                format!(
                    "access key id:     {access_key_id}\nsecret access key: {secret}\n\
                     The secret is not shown again.\n"
                )
            })
        }
        AccessKeyStep::List => {
            let keys = on_control_leader(control, |channel| async move {
                let mut client = Client::new(channel);
                let keys = client.list_access_keys(pb::ListAccessKeysRequest {});
                Ok(keys.await?.into_inner().access_keys)
            })?;
            let line = |key: &pb::AccessKey| {
                let (id, issued) = (&key.access_key_id, key.issued_ms);
                if json {
                    let id = json_escape(id);
                    format!(r#"{{"access_key_id":"{id}","issued_ms":{issued}}}"#)
                } else {
                    format!("{id}  {issued}\n")
                }
            };
            let lines: Vec<String> = keys.iter().map(line).collect();
            Ok(if json {
                format!("[{}]", lines.join(","))
            } else if lines.is_empty() {
                "the tenant has no access keys\n".to_owned()
            } else {
                format!("ID                    ISSUED (ms)\n{}", lines.concat())
            })
        }
        AccessKeyStep::Revoke { id } => {
            on_control_leader(control, |channel| async move {
                let access_key_id = id.clone();
                Client::new(channel)
                    .revoke_access_key(pb::RevokeAccessKeyRequest { access_key_id })
                    .await
            })?;
            Ok(if json {
                format!(
                    r#"{{"access_key_id":"{}","revoked":true}}"#,
                    json_escape(id)
                )
            } else {
                format!("revoked access key {id}\n")
            })
        }
    }
}

/// The namespace of a bucket, as the S3 listener has it, or the one that has
/// this id.
fn namespace_of(bucket: &str) -> kiseki_proto::v1::NamespaceId {
    kiseki_proto::v1::NamespaceId {
        value: kiseki_common::ids::NamespaceId::named(bucket).0.to_string(),
    }
}

/// List, name or remove the objects that no name leads to, of the tenant whose
/// admin's certificate this is (ADR-059 D1).
fn run_unnamed(
    step: &UnnamedStep,
    bucket: &str,
    control: &ServerTarget,
    json: bool,
) -> Result<String, String> {
    use kiseki_proto::v1 as pb;
    use pb::control_service_client::ControlServiceClient as Client;
    let namespace_id = || Some(namespace_of(bucket));
    let object = |id: &str| Some(pb::CompositionId { value: id.into() });
    match step {
        UnnamedStep::List => {
            let objects = on_control_leader(control, |channel| async move {
                let mut client = Client::new(channel);
                let (mut objects, mut after) = (Vec::new(), None);
                loop {
                    let page = client.list_unnamed_objects(pb::ListUnnamedObjectsRequest {
                        namespace_id: namespace_id(),
                        after: after.take(),
                        limit: 0,
                    });
                    let page = page.await?.into_inner();
                    after = page.objects.last().and_then(|o| o.object_id.clone());
                    objects.extend(page.objects);
                    if !page.more || after.is_none() {
                        return Ok(objects);
                    }
                }
            })?;
            let line = |object: &pb::UnnamedObject| {
                let id = object.object_id.as_ref().map_or("", |id| &id.value);
                let (size, written) = (object.size_bytes, object.written_ms);
                let replaced = object.replaced;
                if json {
                    let id = json_escape(id);
                    format!(
                        r#"{{"id":"{id}","size_bytes":{size},"written_ms":{written},"replaced":{replaced}}}"#
                    )
                } else {
                    let leaves = if replaced { "  replaced" } else { "" };
                    format!("{id}  {written:>13}  {size}{leaves}\n")
                }
            };
            let lines: Vec<String> = objects.iter().map(line).collect();
            Ok(if json {
                format!("[{}]", lines.join(","))
            } else if lines.is_empty() {
                "every object has a name\n".to_owned()
            } else {
                let head = "ID                                    WRITTEN (ms)   BYTES";
                format!("{head}\n{}", lines.concat())
            })
        }
        UnnamedStep::Name { id, name } => {
            let named = on_control_leader(control, |channel| async move {
                let mut client = Client::new(channel);
                let named = client.name_unnamed_object(pb::NameUnnamedObjectRequest {
                    namespace_id: namespace_id(),
                    object_id: object(id),
                    name: name.clone(),
                });
                Ok(named.await?.into_inner())
            })?;
            let made = named.object_id.map_or(String::new(), |id| id.value);
            let old_removed = named.old_removed;
            Ok(if json {
                let made = json_escape(&made);
                format!(r#"{{"id":"{made}","old_removed":{old_removed}}}"#)
            } else if old_removed {
                format!("named; it is object {made} now\n")
            } else {
                format!("named; it is object {made} now, and {id} is still in the list: remove it, unless HIPAA keeps it\n")
            })
        }
        UnnamedStep::Remove { id } => {
            let removed = on_control_leader(control, |channel| async move {
                let mut client = Client::new(channel);
                let removed = client.remove_unnamed_object(pb::RemoveUnnamedObjectRequest {
                    namespace_id: namespace_id(),
                    object_id: object(id),
                });
                Ok(removed.await?.into_inner())
            })?;
            let until = removed.kept_until_ms;
            Ok(if json {
                let (id, gone) = (json_escape(id), until == 0);
                format!(r#"{{"id":"{id}","removed":{gone},"kept_until_ms":{until}}}"#)
            } else if until != 0 {
                let until = until / 1000;
                format!("{id} is over now. HIPAA applies, so it stays until {until} (seconds since 1970)\n")
            } else {
                format!("removed {id}\n")
            })
        }
    }
}

/// Rotate the system key (#367): new data is sealed under a new epoch, and
/// every older one keeps opening what it sealed.
fn run_keys_rotate(reason: &str, ks: &ServerTarget, json: bool) -> Result<String, String> {
    use kiseki_proto::v1 as pb;
    let epoch = on_key_leader(ks, |channel| async move {
        pb::key_manager_service_client::KeyManagerServiceClient::new(channel)
            .rotate_system_key(pb::RotateSystemKeyRequest {
                triggered_by: reason.to_owned(),
            })
            .await?
            .into_inner()
            .new_epoch
            .map(|e| e.value)
            .ok_or_else(|| tonic::Status::internal("the keyserver named no epoch"))
    })?;
    Ok(if json {
        format!(r#"{{"epoch":{epoch}}}"#)
    } else {
        format!(
            "rotated the system key; the current epoch is {epoch}. Each node follows at its \
             next check (KISEKI_MASTER_KEY_POLL_SECS): see `keys status` per node.\n"
        )
    })
}

/// Ask that nothing needs the old epochs any more, or give that up (#365).
fn run_keys_retire(
    step: RetireStep,
    reason: &str,
    ks: &ServerTarget,
    json: bool,
) -> Result<String, String> {
    use kiseki_proto::v1 as pb;
    use pb::key_manager_service_client::KeyManagerServiceClient;
    match step {
        RetireStep::UpTo(up_to) => {
            let id = on_key_leader(ks, |channel| async move {
                let request = pb::RetireSystemKeysRequest {
                    up_to,
                    reason: reason.to_owned(),
                };
                let mut keyserver = KeyManagerServiceClient::new(channel);
                let answer = keyserver.retire_system_keys(request).await?.into_inner();
                let id = answer.retirement.map(|r| uuid::Uuid::from_slice(&r.id));
                id.and_then(Result::ok)
                    .ok_or_else(|| tonic::Status::internal("the keyserver named no retirement"))
            })?;
            Ok(if json {
                format!(r#"{{"retirement":"{id}","up_to":{up_to}}}"#)
            } else {
                format!(
                    "retirement {id}: what is sealed under epoch {up_to} and before is sealed \
                     again from now on, in the background. No key is destroyed.\n"
                )
            })
        }
        RetireStep::Cancel(id) => {
            on_key_leader(ks, |channel| async move {
                let request = pb::CancelRetirementRequest {
                    id: id.as_bytes().to_vec(),
                    reason: reason.to_owned(),
                };
                KeyManagerServiceClient::new(channel)
                    .cancel_retirement(request)
                    .await
                    .map(drop)
            })?;
            Ok(if json {
                format!(r#"{{"cancelled":"{id}"}}"#)
            } else {
                format!("retirement {id} is cancelled. What is sealed again already stays so.\n")
            })
        }
    }
}

/// Destroy the keys of a retirement, for good (#365).
fn run_keys_destroy(
    retirement: uuid::Uuid,
    reason: &str,
    ks: &ServerTarget,
    json: bool,
) -> Result<String, String> {
    use kiseki_proto::v1 as pb;
    let up_to = on_key_leader(ks, |channel| async move {
        let request = pb::DestroySystemKeysRequest {
            retirement: retirement.as_bytes().to_vec(),
            reason: reason.to_owned(),
        };
        let done = pb::key_manager_service_client::KeyManagerServiceClient::new(channel)
            .destroy_system_keys(request)
            .await;
        Ok(done?.into_inner().up_to)
    })?;
    Ok(if json {
        format!(r#"{{"retirement":"{retirement}","destroyed_up_to":{up_to}}}"#)
    } else {
        format!(
            "epoch {up_to} and all before it are destroyed. A storage node that holds them in \
             memory drops them at its next check.\nBackups of the keyservers' data still have \
             them: destroy those too.\n"
        )
    })
}

/// Destroy the tenant's keys, as its admin (#363).
fn run_keys_shred(
    tenant_id: &str,
    unchecked: Option<&str>,
    ks: &ServerTarget,
    json: bool,
) -> Result<String, String> {
    use kiseki_proto::v1 as pb;
    on_key_leader(ks, |channel| async move {
        pb::tenant_key_store_service_client::TenantKeyStoreServiceClient::new(channel)
            .shred_tenant_keys(pb::ShredTenantKeysRequest {
                tenant_id: Some(pb::OrgId {
                    value: tenant_id.to_owned(),
                }),
                force_without_hold_check: unchecked.is_some(),
                reason: unchecked.unwrap_or_default().to_owned(),
            })
            .await
    })?;
    Ok(if json {
        format!(
            r#"{{"tenant_id":"{}","shredded":true}}"#,
            json_escape(tenant_id)
        )
    } else {
        format!(
            "destroyed tenant {tenant_id}'s keys. A storage node that holds them in memory \
             drops them at its next check.\nIf the tenant has a key of its own at a provider, \
             destroy that one there, too.\n"
        )
    })
}

/// Run one break-glass step against the keyserver over mTLS.
fn run_break_glass(step: &BreakGlassStep, ks: &ServerTarget, json: bool) -> Result<String, String> {
    use kiseki_proto::v1 as pb;
    let (text, js) = on_key_leader(ks, |channel| async move {
        let mut client =
            pb::tenant_key_store_service_client::TenantKeyStoreServiceClient::new(channel);
        let r = |request_id, force_without_hold_check| pb::TenantShredRequestRef {
            request_id,
            force_without_hold_check,
        };
        Ok(match step {
            BreakGlassStep::Propose {
                tenant_id,
                reason,
                without_hold_check,
            } => {
                let resp = client
                    .propose_tenant_shred(pb::ProposeTenantShredRequest {
                        tenant_id: Some(pb::OrgId {
                            value: tenant_id.clone(),
                        }),
                        reason: reason.clone(),
                        force_without_hold_check: *without_hold_check,
                    })
                    .await?
                    .into_inner();
                (
                    format!(
                        "proposed break-glass shred request {} for tenant {tenant_id}; \
                         objection window {}s\n{}",
                        resp.request_id,
                        resp.window_seconds,
                        if resp.would_refuse.is_empty() {
                            String::new()
                        } else {
                            format!("as things are it will be refused: {}\n", resp.would_refuse)
                        }
                    ),
                    format!(
                        r#"{{"request_id":{},"window_seconds":{},"would_refuse":"{}"}}"#,
                        resp.request_id,
                        resp.window_seconds,
                        json_escape(&resp.would_refuse)
                    ),
                )
            }
            BreakGlassStep::Approve {
                request_id,
                without_hold_check,
            } => {
                let request = r(*request_id, *without_hold_check);
                client.approve_tenant_shred(request).await?;
                (
                    format!("approved break-glass shred request {request_id}\n"),
                    format!(r#"{{"request_id":{request_id},"approved":true}}"#),
                )
            }
            BreakGlassStep::Respond {
                request_id,
                acknowledge,
                without_hold_check,
            } => {
                client
                    .respond_tenant_shred(pb::RespondTenantShredRequest {
                        request_id: *request_id,
                        acknowledge: *acknowledge,
                        force_without_hold_check: *without_hold_check,
                    })
                    .await?;
                let word = if *acknowledge {
                    "acknowledged"
                } else {
                    "objected to"
                };
                (
                    format!("{word} break-glass shred request {request_id}\n"),
                    format!(r#"{{"request_id":{request_id},"acknowledge":{acknowledge}}}"#),
                )
            }
            BreakGlassStep::Execute { request_id } => {
                let resp = client
                    .execute_tenant_shred(r(*request_id, false))
                    .await?
                    .into_inner();
                let how = if resp.acknowledged {
                    "acknowledged by the tenant"
                } else {
                    "a force override"
                };
                (
                    format!("executed break-glass shred request {request_id} ({how})\n"),
                    format!(
                        r#"{{"request_id":{request_id},"acknowledged":{}}}"#,
                        resp.acknowledged
                    ),
                )
            }
        })
    })?;
    Ok(if json { js } else { text })
}

fn parse_config(rest: &[String]) -> Result<Command, String> {
    let sub = rest.first().ok_or("config requires 'show' subcommand")?;
    if sub != "show" {
        return Err(format!("unknown config subcommand: {sub}"));
    }
    let mut node = None;
    let mut all = false;
    let mut i = 1;
    while i < rest.len() {
        match rest[i].as_str() {
            "--node" => {
                i += 1;
                node = Some(rest.get(i).ok_or("--node requires a value")?.clone());
            }
            "--all" => {
                all = true;
                i += 1;
                continue;
            }
            other => return Err(format!("unknown config show option: {other}")),
        }
        i += 1;
    }
    Ok(Command::ConfigShow { node, all })
}

fn parse_args() -> Result<Args, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.is_empty() {
        return Ok(Args {
            endpoint: default_endpoint(),
            json: false,
            command: Command::Help,
        });
    }

    // Short-circuit --version before any other parsing so it works
    // even with no other args.
    if args.iter().any(|a| a == "--version" || a == "-V") {
        return Ok(Args {
            endpoint: default_endpoint(),
            json: false,
            command: Command::Version,
        });
    }

    let (endpoint, json, sub_start) = parse_globals(&args);
    let command = parse_subcommand(&args, sub_start)?;

    Ok(Args {
        endpoint,
        json,
        command,
    })
}

fn default_endpoint() -> String {
    std::env::var("KISEKI_ENDPOINT").unwrap_or_else(|_| "http://localhost:9090".to_string())
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{RED}error{RESET}: {e}");
            print_usage();
            std::process::exit(2);
        }
    };

    let json = args.json;
    let result = match args.command {
        Command::Status => http_get(&args.endpoint, "/ui/api/cluster").map(|b| {
            if json {
                b
            } else {
                format_cluster_status(&b)
            }
        }),
        Command::Nodes => {
            http_get(&args.endpoint, "/ui/api/nodes")
                .map(|b| if json { b } else { format_nodes(&b) })
        }
        Command::Capacity => http_get(&args.endpoint, "/ui/api/cluster").map(|b| {
            if json {
                b
            } else {
                format_capacity(&b)
            }
        }),
        Command::Events { severity, hours } => {
            let mut params = Vec::new();
            if let Some(s) = &severity {
                params.push(format!("severity={s}"));
            }
            if let Some(h) = hours {
                params.push(format!("hours={h}"));
            }
            let path = if params.is_empty() {
                "/ui/api/events".to_string()
            } else {
                format!("/ui/api/events?{}", params.join("&"))
            };
            http_get(&args.endpoint, &path).map(|b| if json { b } else { format_events(&b) })
        }
        Command::History { hours } => {
            let path = if let Some(h) = hours {
                format!("/ui/api/history?hours={h}")
            } else {
                "/ui/api/history".to_string()
            };
            http_get(&args.endpoint, &path).map(|b| if json { b } else { format_history(&b) })
        }
        Command::Maintenance { step, control } => maintenance::run(&step, &control, json),
        Command::Backup => http_post(&args.endpoint, "/ui/api/ops/backup", "{}").map(|b| {
            if json {
                b
            } else {
                format_ops_response(&b)
            }
        }),
        Command::Scrub => http_post(&args.endpoint, "/ui/api/ops/scrub", "{}").map(|b| {
            if json {
                b
            } else {
                format_ops_response(&b)
            }
        }),
        Command::Shards => http_get(&args.endpoint, "/admin/topology/shards").map(|b| {
            if json {
                b
            } else {
                format_shards(&b)
            }
        }),
        Command::ShardSplit {
            shard_id,
            pivot_key,
        } => {
            let body = format!(
                "{{\"shard_id\":\"{}\",\"pivot_key\":\"{}\"}}",
                json_escape(&shard_id),
                json_escape(&pivot_key)
            );
            http_post(&args.endpoint, "/admin/topology/shards/split", &body).map(|b| {
                if json {
                    b
                } else {
                    format_shard_split(&b)
                }
            })
        }
        Command::ShardMerge {
            left_shard_id,
            right_shard_id,
        } => {
            let body = format!(
                "{{\"left_shard_id\":\"{}\",\"right_shard_id\":\"{}\"}}",
                json_escape(&left_shard_id),
                json_escape(&right_shard_id)
            );
            http_post(&args.endpoint, "/admin/topology/shards/merge", &body).map(|b| {
                if json {
                    b
                } else {
                    format_shard_merge(&b)
                }
            })
        }
        Command::Forwarding => http_get(&args.endpoint, "/admin/topology/forwarding").map(|b| {
            if json {
                b
            } else {
                format_forwarding(&b)
            }
        }),
        Command::MetadataCapacity => http_get(&args.endpoint, "/admin/storage/cluster-capacity")
            .map(|b| {
                if json {
                    b
                } else {
                    format_metadata_capacity(&b)
                }
            }),
        Command::DeviceList { pool } => {
            let path = match pool {
                Some(p) => format!("/admin/storage/devices?pool={p}"),
                None => "/admin/storage/devices".to_string(),
            };
            http_get(&args.endpoint, &path)
        }
        Command::DeviceAdd {
            device_id,
            pool,
            capacity,
            class,
        } => {
            let body = format!(
                "{{\"device_id\":\"{}\",\"pool_name\":\"{}\",\"capacity_bytes\":{capacity},\"device_class\":\"{}\"}}",
                json_escape(&device_id),
                json_escape(&pool),
                json_escape(&class),
            );
            http_post(&args.endpoint, "/admin/storage/devices/add", &body)
        }
        Command::DeviceShow { device_id } => {
            let id: String = device_id
                .chars()
                .filter(|c| c.is_ascii_hexdigit() || *c == '-')
                .collect();
            http_get(
                &args.endpoint,
                &format!("/admin/storage/devices?device={id}"),
            )
        }
        Command::DeviceCancel { device_id } => {
            let body = format!("{{\"device_id\":\"{}\"}}", json_escape(&device_id));
            http_post(&args.endpoint, "/admin/storage/devices/cancel", &body)
        }
        Command::DeviceRemove { device_id } => {
            let body = format!("{{\"device_id\":\"{}\"}}", json_escape(&device_id));
            http_post(&args.endpoint, "/admin/storage/devices/remove", &body)
        }
        Command::DeviceEvacuate {
            device_id,
            throughput,
        } => {
            let body = format!(
                "{{\"device_id\":\"{}\",\"throughput_mb_s\":{throughput}}}",
                json_escape(&device_id),
            );
            http_post(&args.endpoint, "/admin/storage/devices/evacuate", &body)
        }
        Command::PoolRebalance { pool, throughput } => {
            let body = format!(
                "{{\"pool_name\":\"{}\",\"throughput_mb_s\":{throughput}}}",
                json_escape(&pool),
            );
            http_post(&args.endpoint, "/admin/storage/pools/rebalance", &body)
        }
        Command::PoolSetThreshold {
            pool,
            warning,
            critical,
            readonly,
            target,
        } => {
            let body = format!(
                "{{\"pool_name\":\"{}\",\"warning_pct\":{warning},\"critical_pct\":{critical},\"readonly_pct\":{readonly},\"target_fill_pct\":{target}}}",
                json_escape(&pool),
            );
            http_post(&args.endpoint, "/admin/storage/pools/thresholds", &body)
        }
        Command::PoolList => http_get(&args.endpoint, "/admin/storage/pools"),
        Command::PoolDescribe { pool } => http_get(
            &args.endpoint,
            &format!("/admin/storage/pools/{}", url_encode(&pool)),
        ),
        Command::PoolCreate {
            pool,
            role,
            device_class,
            durability_kind,
            replication_copies,
            ec_data_shards,
            ec_parity_shards,
            initial_capacity_bytes,
            inline_threshold_bytes,
            replication_ceiling_bytes,
            requires_migration,
        } => {
            let body = format!(
                "{{\"pool_name\":\"{}\",\"role\":\"{}\",\"device_class\":\"{}\",\"durability_kind\":\"{}\",\"replication_copies\":{replication_copies},\"ec_data_shards\":{ec_data_shards},\"ec_parity_shards\":{ec_parity_shards},\"initial_capacity_bytes\":{initial_capacity_bytes},\"inline_threshold_bytes\":{inline_threshold_bytes},\"replication_ceiling_bytes\":{replication_ceiling_bytes},\"requires_migration\":{requires_migration}}}",
                json_escape(&pool),
                json_escape(&role),
                json_escape(&device_class),
                json_escape(&durability_kind),
            );
            http_post(&args.endpoint, "/admin/storage/pools/create", &body)
        }
        Command::TopologyCreateNamespace {
            namespace_id,
            tenant_id,
            shards,
            tiers,
            inline_pool,
            replicated_pool,
            ec_pool,
            compliance,
        } => {
            let compliance_field = if compliance.is_empty() {
                String::new()
            } else {
                let tags: Vec<String> = compliance
                    .iter()
                    .map(|t| format!("\"{}\"", json_escape(t)))
                    .collect();
                format!(",\"compliance_tags\":[{}]", tags.join(","))
            };
            let shards_field = match shards {
                Some(n) => format!(",\"shards\":{n}"),
                None => String::new(),
            };
            // ADR-045 §D3: tier policy as a JSON array of {tier, quota_bytes}.
            let tiers_field = if tiers.is_empty() {
                String::new()
            } else {
                let entries: Vec<String> = tiers
                    .iter()
                    .map(|(c, q)| {
                        format!("{{\"tier\":\"{}\",\"quota_bytes\":{q}}}", json_escape(c))
                    })
                    .collect();
                format!(",\"tier_policy\":[{}]", entries.join(","))
            };
            // ADR-024 amendment §"three-tier durability": optional
            // per-band pool selector. Each band emits only if set.
            let bands_field = build_size_band_pools_field(
                inline_pool.as_deref(),
                replicated_pool.as_deref(),
                ec_pool.as_deref(),
            )
            .map_or_else(String::new, |s| format!(",\"size_band_pools\":{s}"));
            let body = format!(
                "{{\"namespace_id\":\"{}\",\"tenant_id\":\"{}\"{}{}{}{}}}",
                json_escape(&namespace_id),
                json_escape(&tenant_id),
                shards_field,
                tiers_field,
                bands_field,
                compliance_field,
            );
            http_post(&args.endpoint, "/admin/topology/namespaces", &body).map(|b| {
                if json {
                    b
                } else {
                    format_topology_create_namespace(&b)
                }
            })
        }
        Command::TopologyNamespaceSetSizeBandPools {
            namespace_id,
            inline_pool,
            replicated_pool,
            ec_pool,
        } => {
            // The CLI sentinel `default` clears that band back to the
            // cluster default. Anything else sets the pool name.
            let body = build_size_band_pools_field(
                inline_pool.as_deref(),
                replicated_pool.as_deref(),
                ec_pool.as_deref(),
            )
            .unwrap_or_else(|| "{}".to_string());
            http_post(
                &args.endpoint,
                &format!(
                    "/admin/topology/namespaces/{}/size-band-pools",
                    url_encode(&namespace_id)
                ),
                &body,
            )
        }
        Command::TopologyNamespaceSetReadStaleness {
            namespace_id,
            max_age_ms,
        } => {
            let ms = max_age_ms.map_or_else(|| "null".to_owned(), |ms| ms.to_string());
            http_post(
                &args.endpoint,
                &format!(
                    "/admin/topology/namespaces/{}/read-staleness",
                    url_encode(&namespace_id)
                ),
                &format!("{{\"max_age_ms\":{ms}}}"),
            )
        }
        Command::TopologyNamespaceSetTierPolicy {
            namespace_id,
            tiers,
        } => {
            let entries: Vec<String> = tiers
                .iter()
                .map(|(c, q)| format!("{{\"tier\":\"{}\",\"quota_bytes\":{q}}}", json_escape(c)))
                .collect();
            let body = format!("{{\"tier_policy\":[{}]}}", entries.join(","));
            http_post(
                &args.endpoint,
                &format!(
                    "/admin/topology/namespaces/{}/tier-policy",
                    url_encode(&namespace_id)
                ),
                &body,
            )
        }
        Command::AuditQuery {
            tenant,
            event_type,
            limit,
            from,
            local_only,
        } => {
            let mut params = Vec::new();
            if let Some(t) = &tenant {
                params.push(format!("tenant={t}"));
            }
            if let Some(t) = &event_type {
                params.push(format!("event_type={t}"));
            }
            if let Some(n) = limit {
                params.push(format!("limit={n}"));
            }
            if let Some(s) = from {
                params.push(format!("from={s}"));
            }
            if local_only {
                params.push("local_only=true".to_string());
            }
            let path = if params.is_empty() {
                "/admin/audit/query".to_string()
            } else {
                format!("/admin/audit/query?{}", params.join("&"))
            };
            http_get(&args.endpoint, &path).map(|b| if json { b } else { format_audit(&b) })
        }
        Command::TenantList { kind, access } => {
            let path = match kind.as_str() {
                "project" | "projects" => "/admin/tenants/projects",
                "workload" | "workloads" => "/admin/tenants/workloads",
                "namespace" | "namespaces" => "/admin/tenants/namespaces",
                _ => "/admin/tenants/orgs",
            };
            http_get(&args.endpoint, &access.on(path)).map(|b| {
                if json {
                    b
                } else {
                    format_tenants(&b, &kind)
                }
            })
        }
        Command::TenantCreateOrg { name } => {
            let body = format!(r#"{{"name":"{}"}}"#, json_escape(&name));
            http_post(&args.endpoint, "/admin/tenants/orgs", &body).map(|b| {
                if json {
                    b
                } else {
                    format!("Created org: {b}\n")
                }
            })
        }
        Command::TenantCreateProject { org_id, name } => {
            let body = format!(
                r#"{{"org_id":"{}","name":"{}"}}"#,
                json_escape(&org_id),
                json_escape(&name),
            );
            http_post(&args.endpoint, "/admin/tenants/projects", &body).map(|b| {
                if json {
                    b
                } else {
                    format!("Created project: {b}\n")
                }
            })
        }
        Command::TenantCreateWorkload { project_id, name } => {
            let body = format!(
                r#"{{"project_id":"{}","name":"{}"}}"#,
                json_escape(&project_id),
                json_escape(&name),
            );
            http_post(&args.endpoint, "/admin/tenants/workloads", &body).map(|b| {
                if json {
                    b
                } else {
                    format!("Created workload: {b}\n")
                }
            })
        }
        Command::TenantCreateNamespace { workload_id, name } => {
            let body = format!(
                r#"{{"workload_id":"{}","name":"{}"}}"#,
                json_escape(&workload_id),
                json_escape(&name),
            );
            http_post(&args.endpoint, "/admin/tenants/namespaces", &body).map(|b| {
                if json {
                    b
                } else {
                    format!("Created namespace: {b}\n")
                }
            })
        }
        Command::TenantDescribe { id, access } => {
            let path = format!("/admin/tenants/describe?id={}", url_encode(&id));
            http_get(&args.endpoint, &access.on(&path))
                .map(|b| if json { b } else { format!("{b}\n") })
        }
        Command::TenantDelete { id, yes } => {
            if !yes
                && !confirm_destructive(&format!("This permanently removes tenant `{id}`."), &id)
            {
                Ok(format!("{YELLOW}cancelled{RESET}\n"))
            } else {
                let body = format!(r#"{{"id":"{}"}}"#, json_escape(&id));
                http_post(&args.endpoint, "/admin/tenants/delete", &body).map(|b| {
                    if json {
                        b
                    } else {
                        format_ops_response(&b)
                    }
                })
            }
        }
        Command::SnapshotCreate { note } => {
            let body = note
                .map(|n| format!(r#"{{"note":"{}"}}"#, json_escape(&n)))
                .unwrap_or_else(|| "{}".to_string());
            http_post(&args.endpoint, "/admin/snapshots", &body).map(|b| {
                if json {
                    b
                } else {
                    format_ops_response(&b)
                }
            })
        }
        Command::SnapshotList => http_get(&args.endpoint, "/admin/snapshots").map(|b| {
            if json {
                b
            } else {
                format_snapshots(&b)
            }
        }),
        Command::SnapshotRestore { snapshot_id } => {
            let body = format!(r#"{{"snapshot_id":"{}"}}"#, json_escape(&snapshot_id));
            http_post(&args.endpoint, "/admin/snapshots/restore", &body).map(|b| {
                if json {
                    b
                } else {
                    format_ops_response(&b)
                }
            })
        }
        Command::Drain { node_id } => {
            let body = format!(r#"{{"node_id":{node_id}}}"#);
            http_post(&args.endpoint, "/admin/drains", &body).map(|b| {
                if json {
                    b
                } else {
                    format_ops_response(&b)
                }
            })
        }
        Command::DrainCancel { node_id } => {
            let body = format!(r#"{{"node_id":{node_id}}}"#);
            http_post(&args.endpoint, "/admin/drains/cancel", &body).map(|b| {
                if json {
                    b
                } else {
                    format_ops_response(&b)
                }
            })
        }
        Command::DrainForce { step, control } => forced::run(&step, &control, json),
        Command::DrainStatus => {
            http_get(&args.endpoint, "/admin/drains")
                .map(|b| if json { b } else { format_drains(&b) })
        }
        Command::KeysStatus => http_get(&args.endpoint, "/admin/keys/status").map(|b| {
            if json {
                b
            } else {
                format_keys_status(&b)
            }
        }),
        Command::AccessKey { step, control } => run_access_key(&step, &control, json),
        Command::Unnamed {
            step,
            bucket,
            control,
        } => run_unnamed(&step, &bucket, &control, json),
        Command::IdentityProvider { step, control } => providers::run(step, &control, json),
        Command::RetentionHold { step, control } => retention_hold::run(&step, &control, json),
        Command::Quota { step, control } => quota::run(step, &control, json),
        Command::Advisory { step, control } => advisory::run(&step, &control, json),
        Command::OwnKey { step, servers } => own_key::run(&step, &servers, json),
        Command::Cache { step, control } => cache::run(&step, &control, json),
        Command::ClientKeys {
            step,
            bucket,
            control,
        } => client_keys::run(step, &bucket, &control, json),
        Command::Compression { step, control } => compression::run(step, &control, json),
        Command::ShardsByItself { step, control } => shards::run(step, &control, json),
        Command::MakeBucket { make, control } => bucket::run(&make, &control, json),
        Command::ReadPins { step, control } => read_pins::run(&step, &control, json),
        Command::OperationRecords { step, control } => {
            operation_records::run(&step, &control, json)
        }
        Command::Rights { step, of, control } => rights::run(&step, &of, &control, json),
        Command::KeysRotate { reason, keyserver } => run_keys_rotate(&reason, &keyserver, json),
        Command::KeysRetire {
            step,
            reason,
            keyserver,
        } => run_keys_retire(step, &reason, &keyserver, json),
        Command::KeysDestroy {
            retirement,
            reason,
            keyserver,
            yes,
        } => {
            let warning = format!(
                "{RED}IRREVERSIBLE:{RESET} whatever is still sealed under the keys of retirement \
                 {retirement} can never be read again."
            );
            if yes || confirm_destructive(&warning, &retirement.to_string()) {
                run_keys_destroy(retirement, &reason, &keyserver, json)
            } else {
                Ok(format!("{YELLOW}cancelled{RESET}\n"))
            }
        }
        Command::KeysShred {
            tenant_id,
            unchecked,
            keyserver,
            yes,
        } => {
            let mut warning = format!(
                "{RED}IRREVERSIBLE:{RESET} destroying tenant {tenant_id}'s keys makes all \
                 its data unreadable, for everybody."
            );
            if unchecked.is_some() {
                warning.push_str(
                    " Nobody looks whether some of it has to be retained: that is yours to know.",
                );
            }
            if yes || confirm_destructive(&warning, &tenant_id) {
                run_keys_shred(&tenant_id, unchecked.as_deref(), &keyserver, json)
            } else {
                Ok(format!("{YELLOW}cancelled{RESET}\n"))
            }
        }
        Command::KeysBreakGlass {
            step,
            keyserver,
            yes,
        } => {
            let cancelled = match &step {
                BreakGlassStep::Execute { request_id } if !yes => {
                    let id = request_id.to_string();
                    !confirm_destructive(
                        &format!(
                            "{RED}IRREVERSIBLE:{RESET} executing break-glass request {id} \
                             destroys the tenant's keys (D26a)."
                        ),
                        &id,
                    )
                }
                _ => false,
            };
            if cancelled {
                Ok(format!("{YELLOW}cancelled{RESET}\n"))
            } else {
                run_break_glass(&step, &keyserver, json)
            }
        }
        Command::ConfigShow { node, all } => {
            // The HTTP endpoint always reports the local node's config.
            // --all = scrape /admin/config on every peer (discovered via /cluster/info).
            // --node N picks one peer's metrics_addr from /cluster/info.
            if all {
                fetch_config_for_all_peers(&args.endpoint).map(|b| {
                    if json {
                        b
                    } else {
                        format_config_all(&b)
                    }
                })
            } else if let Some(n) = node {
                fetch_config_for_peer(&args.endpoint, &n).map(|b| {
                    if json {
                        b
                    } else {
                        format_config(&b)
                    }
                })
            } else {
                http_get(&args.endpoint, "/admin/config").map(|b| {
                    if json {
                        b
                    } else {
                        format_config(&b)
                    }
                })
            }
        }
        Command::Version => {
            println!("kiseki-admin {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        Command::Help => {
            print_usage();
            std::process::exit(0);
        }
    };

    match result {
        Ok(output) => {
            print!("{output}");
        }
        Err(e) => {
            eprintln!("{RED}error{RESET}: {e}");
            std::process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------
// Formatters for new subcommand responses
// ---------------------------------------------------------------------------

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Build the JSON object for the ADR-024 amendment `size_band_pools`
/// field, or return `None` when no band is set. The CLI sentinel
/// `default` clears that band on update endpoints (server-side
/// interprets it as "no override → cluster default"); on the create
/// endpoint a sentinel is treated the same as omitting the field
/// since the band would default anyway.
fn build_size_band_pools_field(
    inline_pool: Option<&str>,
    replicated_pool: Option<&str>,
    ec_pool: Option<&str>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut push = |key: &str, val: Option<&str>| {
        if let Some(v) = val {
            // `default` sentinel emits the field with empty-string
            // value so the server clears it; any other value sets it.
            if v == "default" {
                parts.push(format!("\"{key}\":\"\""));
            } else {
                parts.push(format!("\"{}\":\"{}\"", key, json_escape(v)));
            }
        }
    };
    push("inline", inline_pool);
    push("replicated", replicated_pool);
    push("ec", ec_pool);
    if parts.is_empty() {
        None
    } else {
        Some(format!("{{{}}}", parts.join(",")))
    }
}

/// URL-encode a query-string value. Only the limited subset needed by
/// the admin CLI (alphanumerics + `-._~` pass through; everything else
/// gets %-encoded). No external dependency.
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Prompt the operator to retype the destructive-action target id.
/// Returns `true` only when stdin echoed the exact `target` string.
///
/// Skipped (returns `true`) when `--yes` was passed at the call site.
/// The caller is responsible for `--yes` short-circuit; this helper
/// only handles the interactive confirmation.
fn confirm_destructive(message: &str, target: &str) -> bool {
    eprintln!("{message}");
    eprint!("Type `{target}` to confirm (or anything else to cancel): ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    line.trim() == target
}

fn format_shard_split(body: &str) -> String {
    let source = json_str(body, "source_shard_id").unwrap_or("?");
    let left = json_str(body, "left_shard_id").unwrap_or("?");
    let right = json_str(body, "right_shard_id").unwrap_or("?");
    let idx = json_u64(body, "committed_at_log_index").unwrap_or(0);
    if let Some(err) = json_str(body, "error") {
        return format!("Shard split failed: {err}\n");
    }
    format!(
        "Shard split:\n  source: {source}\n  left:   {left}\n  right:  {right}\n  log_index: {idx}\n"
    )
}

fn format_topology_create_namespace(body: &str) -> String {
    if let Some(err) = json_str(body, "error") {
        let existing = json_u64(body, "existing_shard_count");
        if let Some(n) = existing {
            return format!("Namespace already exists: {err} (existing_shard_count={n})\n");
        }
        return format!("Namespace create failed: {err}\n");
    }
    let ns = json_str(body, "namespace_id").unwrap_or("?");
    let tenant = json_str(body, "tenant_id").unwrap_or("?");
    let count = json_u64(body, "shard_count").unwrap_or(0);
    format!(
        "Namespace created:\n  namespace_id: {ns}\n  tenant_id:    {tenant}\n  shard_count:  {count}\n"
    )
}

fn format_shard_merge(body: &str) -> String {
    let left = json_str(body, "left_shard_id").unwrap_or("?");
    let right = json_str(body, "right_shard_id").unwrap_or("?");
    let merged = json_str(body, "merged_shard_id").unwrap_or("?");
    let idx = json_u64(body, "committed_at_log_index").unwrap_or(0);
    if let Some(err) = json_str(body, "error") {
        return format!("Shard merge failed: {err}\n");
    }
    format!(
        "Shard merge:\n  left:   {left}\n  right:  {right} (retired)\n  merged: {merged}\n  log_index: {idx}\n"
    )
}

fn format_shards(body: &str) -> String {
    let arr = json_array_value(body, "shards").unwrap_or("[]");
    let shards = json_array_elements(arr);
    if shards.is_empty() {
        return "No shards reported.\n".to_string();
    }
    let mut out = format!(
        "\n{BOLD}{:<40} {:<24} {:<8} {:<24}{RESET}\n",
        "SHARD", "NAMESPACE", "LEADER", "LEADER-ADDR"
    );
    for s in &shards {
        let _ = writeln!(
            out,
            "{:<40} {:<24} {:<8} {:<24}",
            json_str(s, "shard_id").unwrap_or("?"),
            json_str(s, "namespace_id").unwrap_or("?"),
            json_u64(s, "leader_id")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
            json_str(s, "leader_data_addr").unwrap_or("-"),
        );
    }
    out
}

fn format_forwarding(body: &str) -> String {
    let mut out = String::new();
    let stale = json_array_value(body, "stale_leader_redirects").unwrap_or("[]");
    let stale = json_array_elements(stale);
    let _ = writeln!(out);
    let _ = writeln!(out, "{BOLD}{:<14} {:>10}{RESET}", "PROTOCOL", "REDIRECTS");
    if stale.is_empty() {
        let _ = writeln!(out, "(none yet)");
    } else {
        for r in &stale {
            let labels = json_object_value(r, "labels").unwrap_or("{}");
            let val = json_u64(r, "value").unwrap_or(0);
            let _ = writeln!(
                out,
                "{:<14} {:>10}",
                json_str(labels, "protocol").unwrap_or("?"),
                val,
            );
        }
    }
    out
}

/// ADR-030 amendment §"admin-driven metadata device role" — format
/// the cluster-capacity payload returned by
/// `GET /admin/storage/cluster-capacity`. The headline figure is the
/// derived `cluster_max_files_estimate`; per-node rows surface media
/// class + soft/hard breach state so operators can spot a degraded
/// node without leaving the CLI.
fn format_metadata_capacity(body: &str) -> String {
    let agg = json_object_value(body, "aggregate").unwrap_or("{}");
    let healthy = json_u64(agg, "healthy_nodes").unwrap_or(0);
    let total_nodes = json_u64(agg, "total_nodes").unwrap_or(0);
    let cluster_max_files = json_u64(agg, "cluster_max_files_estimate").unwrap_or(0);
    let total_b = json_u64(agg, "total_bytes").unwrap_or(0);
    let used_b = json_u64(agg, "used_bytes").unwrap_or(0);
    let soft_b = json_u64(agg, "soft_limit_bytes").unwrap_or(0);
    let footprint = json_u64(agg, "per_file_metadata_footprint_bytes").unwrap_or(0);

    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n{BOLD}Cluster metadata capacity{RESET} ({healthy}/{total_nodes} nodes healthy)"
    );
    let _ = writeln!(
        out,
        "  cluster_max_files_estimate : {cluster_max_files}  (Σ soft_limit ÷ {footprint} B/file)"
    );
    let _ = writeln!(out, "  total_bytes : {total_b}");
    let _ = writeln!(out, "  used_bytes  : {used_b}");
    let _ = writeln!(out, "  soft_limit  : {soft_b}");

    let nodes = json_array_value(body, "nodes").unwrap_or("[]");
    let nodes = json_array_elements(nodes);
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{BOLD}{:<24} {:<8} {:>14} {:>14} {:>14} {:>8} {:<7}{RESET}",
        "NODE", "MEDIA", "TOTAL", "USED", "SOFT_LIMIT", "USED_%", "BREACH",
    );
    if nodes.is_empty() {
        let _ = writeln!(out, "(no nodes yet)");
    } else {
        for n in &nodes {
            let node_id = json_str(n, "node_id").unwrap_or("?");
            let media = json_str(n, "media_type").unwrap_or("?");
            let total = json_u64(n, "total_bytes").unwrap_or(0);
            let used = json_u64(n, "used_bytes").unwrap_or(0);
            let soft = json_u64(n, "soft_limit_bytes").unwrap_or(0);
            let used_pct = json_str(n, "used_pct").unwrap_or("0.0");
            let breach = json_str(n, "breach").unwrap_or("ok");
            let _ = writeln!(
                out,
                "{node_id:<24} {media:<8} {total:>14} {used:>14} {soft:>14} {used_pct:>8} {breach:<7}",
            );
        }
    }
    out
}

fn format_audit(body: &str) -> String {
    let events_arr = json_array_value(body, "events").unwrap_or("[]");
    let events = json_array_elements(events_arr);
    // I-A8: none is not the same as that nothing happened.
    let before = json_u64(body, "removed_before_ms").filter(|ms| *ms > 0);
    let before = before.map_or_else(String::new, |ms| {
        let before = records_read::shown(ms);
        format!("// what was recorded before {before} may have been removed\n")
    });
    if events.is_empty() {
        return format!("No audit events.\n{before}");
    }
    let mut out = format!(
        "\n{BOLD}{:<8} {:<22} {:<20} {:<24} {}{RESET}\n",
        "SEQ", "TYPE", "ACTOR", "ORIGIN", "DESCRIPTION"
    );
    for e in &events {
        let _ = writeln!(
            out,
            "{:<8} {:<22} {:<20} {:<24} {}",
            json_u64(e, "sequence").unwrap_or(0),
            json_str(e, "type").unwrap_or("?"),
            json_str(e, "actor").unwrap_or("?"),
            // D32c: `-` for a record committed locally.
            json_str(e, "origin_node").unwrap_or("-"),
            json_str(e, "description").unwrap_or(""),
        );
    }
    out + &before
}

fn format_tenants(body: &str, kind: &str) -> String {
    let key = match kind {
        "project" | "projects" => "projects",
        "workload" | "workloads" => "workloads",
        "namespace" | "namespaces" => "namespaces",
        _ => "orgs",
    };
    let arr = json_array_value(body, key).unwrap_or("[]");
    let items = json_array_elements(arr);
    if items.is_empty() {
        return format!("No {key}.\n");
    }
    let mut out = format!("\n{BOLD}{:<40} {}{RESET}\n", "ID", "NAME");
    for it in &items {
        let _ = writeln!(
            out,
            "{:<40} {}",
            json_str(it, "id").unwrap_or("?"),
            json_str(it, "name").unwrap_or(""),
        );
    }
    out
}

fn format_snapshots(body: &str) -> String {
    let arr = json_array_value(body, "snapshots").unwrap_or("[]");
    let snaps = json_array_elements(arr);
    if snaps.is_empty() {
        return "No snapshots.\n".to_string();
    }
    let mut out = format!(
        "\n{BOLD}{:<40} {:>12} {:>12} {}{RESET}\n",
        "SNAPSHOT-ID", "META-BYTES", "DATA-BYTES", "CREATED-AT"
    );
    for s in &snaps {
        let _ = writeln!(
            out,
            "{:<40} {:>12} {:>12} {}",
            json_str(s, "snapshot_id").unwrap_or("?"),
            json_u64(s, "metadata_bytes").unwrap_or(0),
            json_u64(s, "data_bytes").unwrap_or(0),
            json_str(s, "created_at").unwrap_or(""),
        );
    }
    out
}

fn format_drains(body: &str) -> String {
    let arr = json_array_value(body, "drains").unwrap_or("[]");
    let drains = json_array_elements(arr);
    if drains.is_empty() {
        return "No drains active.\n".to_string();
    }
    let mut out = format!(
        "\n{BOLD}{:<10} {:<12} {:>10}{RESET}\n",
        "NODE", "STATE", "SHARDS"
    );
    for d in &drains {
        let _ = writeln!(
            out,
            "{:<10} {:<12} {:>10}",
            json_u64(d, "node_id").unwrap_or(0),
            json_str(d, "state").unwrap_or("?"),
            json_u64(d, "voter_in_shards").unwrap_or(0),
        );
        if let Some(number) = json_u64(d, "forced_removal") {
            let state = match json_bool(d, "forced_removal_approved") {
                Some(true) => "approved",
                _ => "waits for another admin",
            };
            let _ = writeln!(out, "  forced removal {number}: {state}");
        }
    }
    out
}

fn format_keys_status(body: &str) -> String {
    let Some(current) = json_u64(body, "current_epoch") else {
        return "\nThis node holds no system key: it refuses all data.\n".into();
    };
    let mut out = format!("\n{BOLD}Current epoch:{RESET} {current}\n");
    let _ = writeln!(out, "{BOLD}{:>6} CURRENT{RESET}", "EPOCH");
    for e in &json_array_elements(json_array_value(body, "epochs").unwrap_or("[]")) {
        let _ = writeln!(
            out,
            "{:>6} {}",
            json_u64(e, "epoch").unwrap_or(0),
            json_bool(e, "is_current").unwrap_or(false),
        );
    }
    let body: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    if let Some(retirement) = body.get("retirement").filter(|r| r.is_object()) {
        out.push_str(&format_retirement(retirement));
    }
    out
}

/// How far it is with the old keys that somebody has asked to retire.
fn format_retirement(all: &serde_json::Value) -> String {
    const DAY_MS: u64 = 86_400_000;
    let text = |name: &str| all[name].as_str().unwrap_or("?").to_owned();
    let number = |name: &str| all[name].as_u64().unwrap_or(0);
    let mut out = format!(
        "\n{BOLD}Retiring:{RESET} all epochs up to {}\n  asked by {} at {}: {}\n  id {}\n",
        number("up_to"),
        text("by"),
        records_read::shown(number("asked_at_ms")),
        text("reason"),
        text("id"),
    );
    let since = number("quiet_since_ms");
    let is_open = all["waits_for_words_only"] == true;
    let _ = if since == 0 {
        // The nodes below say what is known.
        writeln!(
            out,
            "  It is not so yet that nobody has anything under these keys."
        )
    } else {
        writeln!(
            out,
            "  Nobody has anything under these keys since {}: {} of {} days.{}",
            records_read::shown(since),
            number("quiet_ms") / DAY_MS,
            number("keep_ms") / DAY_MS,
            if all["through"] == true {
                " That is enough: `keys destroy` can destroy them."
            } else {
                ""
            },
        )
    };
    if since > 0 {
        let _ = writeln!(
            out,
            "  The nodes said so last at {}. While they do not, no time passes.",
            records_read::shown(number("quiet_last_ms")),
        );
    }
    let _ = writeln!(
        out,
        "  This is what the keyservers said at {}.",
        records_read::shown(number("heard_at_ms")),
    );
    if let Some(why) = all["why"].as_str() {
        let _ = writeln!(out, "  What the nodes have is not known: {why}");
    }
    if is_open
        && all["nodes"]
            .as_array()
            .is_some_and(|all| all.iter().any(|n| n["state"] == "not known"))
    {
        let _ = writeln!(
            out,
            "  No node is known to have something, but not all have told."
        );
    }
    for node in all["nodes"].as_array().into_iter().flatten() {
        let kinds = [
            ("chunk_parts", "parts of chunks"),
            ("slab_parts", "parts of slabs"),
            ("small_objects", "small objects"),
            ("logs", "logs of shards"),
            ("closed_shards", "closed shards"),
        ];
        let some = kinds.iter().filter_map(|(name, what)| {
            let n = node[*name].as_u64().filter(|n| *n > 0)?;
            Some(format!("{n} {what}"))
        });
        let some = some.collect::<Vec<_>>().join(", ");
        let state = node["state"].as_str().unwrap_or("?");
        let _ = writeln!(
            out,
            "  node {}: {state}{}{some}",
            node["node_id"].as_u64().unwrap_or(0),
            if some.is_empty() { "" } else { ": " },
        );
    }
    out
}

fn format_config(body: &str) -> String {
    let node_id = json_u64(body, "node_id").unwrap_or(0);
    let mut out = format!("\n{BOLD}Node {node_id} config{RESET}\n");
    // The "config" object isn't easy to parse with the homegrown JSON
    // utilities (no recursive walk); just append the raw body for
    // operator readability.
    let cfg = json_object_value(body, "config").unwrap_or("{}");
    let _ = writeln!(out, "{cfg}");
    out
}

fn format_config_all(body: &str) -> String {
    // body is `{"nodes":[{node_id, config}, ...]}`
    let nodes_arr = json_array_value(body, "nodes").unwrap_or("[]");
    let nodes = json_array_elements(nodes_arr);
    let mut out = String::new();
    for n in &nodes {
        out.push_str(&format_config(n));
    }
    out
}

/// Discover all peer metrics endpoints from `/cluster/info` and scrape
/// `/admin/config` on each, returning a synthesized JSON object.
fn fetch_config_for_all_peers(endpoint: &str) -> Result<String, String> {
    let info = http_get(endpoint, "/cluster/info")?;
    let peers_arr = json_array_value(&info, "peers").unwrap_or("[]");
    let peers = json_array_elements(peers_arr);
    let mut out = String::from(r#"{"nodes":["#);
    for (i, p) in peers.iter().enumerate() {
        let metrics_addr = json_str(p, "metrics_addr").unwrap_or("");
        if metrics_addr.is_empty() {
            continue;
        }
        let url = format!("http://{metrics_addr}");
        let body = http_get(&url, "/admin/config").unwrap_or_else(|_| "{}".to_string());
        if i > 0 {
            out.push(',');
        }
        out.push_str(&body);
    }
    out.push_str("]}");
    Ok(out)
}

fn fetch_config_for_peer(endpoint: &str, node: &str) -> Result<String, String> {
    // `node` may be either a NodeId (decimal) or a `host:port`. If it
    // parses as integer, look it up via `/cluster/info` `peers`.
    if let Ok(target_id) = node.parse::<u64>() {
        let info = http_get(endpoint, "/cluster/info")?;
        let peers_arr = json_array_value(&info, "peers").unwrap_or("[]");
        let peers = json_array_elements(peers_arr);
        for p in &peers {
            if json_u64(p, "id") == Some(target_id) {
                let metrics_addr = json_str(p, "metrics_addr").unwrap_or("");
                if metrics_addr.is_empty() {
                    return Err(format!("node {target_id} has no metrics_addr"));
                }
                let url = format!("http://{metrics_addr}");
                return http_get(&url, "/admin/config");
            }
        }
        Err(format!("node {target_id} not found in /cluster/info peers"))
    } else {
        let url = if node.starts_with("http://") {
            node.to_string()
        } else {
            format!("http://{node}")
        };
        http_get(&url, "/admin/config")
    }
}

/// Extract a JSON object substring (`{...}`) for a key. Like
/// `json_array_value` but for `{...}` instead of `[...]`.
fn json_object_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("\"{key}\"");
    let idx = json.find(&pattern)?;
    let after_key = &json[idx + pattern.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let after_ws = after_colon.trim_start();
    if !after_ws.starts_with('{') {
        return None;
    }
    let mut depth = 0i32;
    for (i, c) in after_ws.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&after_ws[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tests — argument parsers (no I/O).
//
// These cover the parser surface added under the 2026-05-15 UI/CLI
// follow-ups (D3 nested tenant CRUD, D4 keys shred, D5 audit
// --local-only). Each test isolates one option matrix so future
// drift surfaces a precise failure.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_warns_of_a_shared_disk_for_as_long_as_there_is_one() {
        let status = |shared: &str| {
            format_cluster_status(&format!(
                r#"{{"total_nodes":3,"healthy_nodes":3,"shared_disks":[{shared}],"aggregate":{{}}}}"#
            ))
        };
        let told = status(r#""n1:9090: small files, file metadata","n2:9090: small files""#);
        assert!(told.contains("SHARED DISK"), "{told}");
        assert!(
            told.contains("n1:9090: small files, file metadata"),
            "{told}"
        );
        assert!(told.contains("n2:9090"), "{told}");
        assert!(!status("").contains("SHARED DISK"));
    }

    /// D32c: the CLI's audit table shows the origin node, and `-` for a
    /// record committed locally.
    #[test]
    fn the_audit_table_shows_the_origin_node() {
        let body = r#"{"events":[
            {"sequence":1,"type":"AdminAction","actor":"a","description":"d","origin_node":"storage-2.example"},
            {"sequence":2,"type":"AdminAction","actor":"a","description":"e","origin_node":null}]}"#;
        let out = format_audit(body);
        assert!(out.contains("ORIGIN"), "{out}");
        assert!(out.contains("storage-2.example"), "{out}");
        let local = out.lines().find(|l| l.contains(" e")).expect("row 2");
        assert!(local.contains(" - "), "{local}");
    }

    /// I-A8: whoever finds nothing is told that something may have been there.
    #[test]
    fn the_audit_table_says_what_has_been_removed() {
        for events in ["[]", r#"[{"sequence":9,"type":"AdminAction","actor":"a"}]"#] {
            let told = |ms| {
                format_audit(&format!(
                    r#"{{"events":{events},"removed_before_ms":{ms}}}"#
                ))
            };
            let before = "before 1970-01-01T00:00:01.000Z may have been removed";
            assert!(
                told(1000).ends_with(&format!("{before}\n")),
                "{}",
                told(1000)
            );
            assert!(!told(0).contains("removed"));
        }
    }

    fn parse(argv: &[&str]) -> Result<Command, String> {
        let owned: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        parse_subcommand(&owned, 0)
    }

    // --- D3: nested tenant CRUD ----------------------------------------

    // --- #56: HTTP status-line error surfacing -------------------------

    #[test]
    fn parse_http_response_returns_body_on_2xx() {
        let raw = b"HTTP/1.1 200 OK\r\n\
                    Content-Type: application/json\r\n\
                    Content-Length: 17\r\n\
                    \r\n\
                    {\"total_nodes\":3}";
        let body = parse_http_response(raw).expect("2xx must return Ok");
        assert_eq!(body, "{\"total_nodes\":3}");
    }

    #[test]
    fn parse_http_response_errors_on_401_with_status_and_snippet() {
        // The exact body kiseki-server's admin_required middleware sends.
        let raw = b"HTTP/1.1 401 Unauthorized\r\n\
                    Content-Type: text/plain\r\n\
                    Content-Length: 35\r\n\
                    \r\n\
                    missing Authorization: Bearer header";
        let err = parse_http_response(raw).expect_err("401 must be an Err");
        assert!(
            err.starts_with("HTTP 401: "),
            "error message must surface the status code; got: {err}"
        );
        assert!(
            err.contains("missing Authorization"),
            "error body snippet must be included for diagnosis; got: {err}"
        );
    }

    #[test]
    fn parse_http_response_errors_on_503() {
        let raw = b"HTTP/1.1 503 Service Unavailable\r\n\r\n\
                    cluster booting";
        let err = parse_http_response(raw).expect_err("503 must be Err");
        assert!(err.contains("HTTP 503"));
    }

    #[test]
    fn parse_http_response_handles_http_1_0() {
        // Some misconfigured proxies still speak 1.0; status parser
        // must not care about the protocol version.
        let raw = b"HTTP/1.0 200 OK\r\n\r\nbody";
        assert_eq!(parse_http_response(raw).unwrap(), "body");
    }

    #[test]
    fn parse_http_response_errors_on_malformed_response() {
        // No \r\n\r\n separator at all → diagnostic, not a panic.
        let raw = b"definitely not an HTTP response";
        let err = parse_http_response(raw).expect_err("malformed must Err");
        assert!(err.contains("malformed"), "got: {err}");
    }

    #[test]
    fn parse_http_response_decodes_chunked_transfer_encoding() {
        // Three chunks: "ab", "cdef", terminator (0\r\n\r\n)
        let raw = b"HTTP/1.1 200 OK\r\n\
                    Transfer-Encoding: chunked\r\n\
                    \r\n\
                    2\r\nab\r\n4\r\ncdef\r\n0\r\n\r\n";
        let body = parse_http_response(raw).expect("chunked 2xx Ok");
        assert_eq!(body, "abcdef", "chunked decoder must concatenate chunks");
    }

    // --- #59: shard split parser ---------------------------------------

    #[test]
    fn shard_split_requires_id_and_optionally_takes_pivot() {
        // Bare `shard split <id>` — no pivot key.
        let cmd = parse(&["shard", "split", "abc-uuid"]).expect("bare id");
        match cmd {
            Command::ShardSplit {
                shard_id,
                pivot_key,
            } => {
                assert_eq!(shard_id, "abc-uuid");
                assert!(pivot_key.is_empty(), "no --pivot → empty pivot_key");
            }
            _ => panic!("expected ShardSplit"),
        }
        // With --pivot
        let pivot = "7f".repeat(32);
        let cmd = parse(&["shard", "split", "abc-uuid", "--pivot", &pivot]).expect("with pivot");
        match cmd {
            Command::ShardSplit {
                shard_id,
                pivot_key,
            } => {
                assert_eq!(shard_id, "abc-uuid");
                assert_eq!(pivot_key.len(), 64);
            }
            _ => panic!("expected ShardSplit"),
        }
        // Missing id → error
        assert!(parse(&["shard", "split"]).is_err());
        // Unknown flag
        assert!(parse(&["shard", "split", "abc-uuid", "--bogus"]).is_err());
    }

    #[test]
    fn shard_merge_requires_two_ids() {
        let cmd = parse(&["shard", "merge", "left-uuid", "right-uuid"]).expect("merge");
        match cmd {
            Command::ShardMerge {
                left_shard_id,
                right_shard_id,
            } => {
                assert_eq!(left_shard_id, "left-uuid");
                assert_eq!(right_shard_id, "right-uuid");
            }
            _ => panic!("expected ShardMerge"),
        }
        // Missing both
        assert!(parse(&["shard", "merge"]).is_err());
        // Missing right
        assert!(parse(&["shard", "merge", "left-uuid"]).is_err());
        // Extra args
        assert!(parse(&["shard", "merge", "left-uuid", "right-uuid", "extra"]).is_err());
        // Unknown shard subcommand
        assert!(parse(&["shard", "rebalance", "x"]).is_err());
    }

    /// I-K9, I-CS2: tags at creation, and the read-staleness preference.
    #[test]
    fn parses_compliance_tags_and_read_staleness() {
        let words = "topology namespace-create n --tenant t --compliance hipaa --compliance gdpr";
        let words: Vec<&str> = words.split(' ').collect();
        match parse(&words).expect("tags") {
            Command::TopologyCreateNamespace { compliance, .. } => {
                assert_eq!(compliance, ["hipaa", "gdpr"]);
            }
            _ => panic!("expected TopologyCreateNamespace"),
        }
        let set = |max_age| parse(&["topology", "namespace-set-read-staleness", "n", max_age]);
        for (max_age, want) in [("3000", Some(3000)), ("default", None)] {
            match set(max_age).expect("a preference") {
                Command::TopologyNamespaceSetReadStaleness { max_age_ms, .. } => {
                    assert_eq!(max_age_ms, want);
                }
                _ => panic!("expected TopologyNamespaceSetReadStaleness"),
            }
        }
        assert!(set("soon").is_err());
    }

    /// ADR-059 D8: `rights`, for a tenant's admin.
    #[test]
    fn parses_the_calls_for_rights() {
        use rights::{Of, Step};
        let tls = ["--control", "h:1", "--ca", "a", "--cert", "c", "--key", "k"];
        let ask = |words: &[&str]| parse(&[&["rights"], words, &tls].concat());
        let bucket = || Of::Bucket("b".into());
        let set = |file: &str| Step::Set { file: file.into() };
        for (words, want) in [
            (&["show", "b"][..], (Step::Show, bucket())),
            (&["show", "--tenant"], (Step::Show, Of::Tenant)),
            (&["set", "b", "-"], (set("-"), bucket())),
            (&["set", "--tenant", "f"], (set("f"), Of::Tenant)),
            (
                &["show", "policy"],
                (Step::Show, Of::Bucket("policy".into())),
            ),
            (&["policy", "show", "b"], (Step::ShowPolicy, bucket())),
            (
                &["policy", "set", "b", "f"],
                (Step::SetPolicy { file: "f".into() }, bucket()),
            ),
            (&["policy", "remove", "b"], (Step::RemovePolicy, bucket())),
        ] {
            match ask(words).expect("parses") {
                Command::Rights { step, of, control } => {
                    assert_eq!((step, of), want);
                    assert_eq!(control.addrs, ["h:1"]);
                }
                _ => panic!("expected Rights"),
            }
        }
        for words in [
            &[][..],
            &["show"],
            &["show", "b", "c"],
            &["show", "b", "--tenant"],
            &["set", "b"],
            &["set", "--tenant"],
            &["set", "--tenant", "b", "f"],
            &["drop", "b"],
            &["show", "b", "--force"],
            &["policy"],
            &["policy", "b"],
            &["policy", "set", "b"],
            &["policy", "show", "b", "f"],
            &["policy", "remove", "--tenant"],
            &["remove", "b"],
        ] {
            assert!(ask(words).is_err(), "{words:?}");
        }
    }

    /// ADR-059 D1: `unnamed`, for a tenant's admin.
    #[test]
    fn parses_the_calls_for_objects_without_a_name() {
        let tls = ["--control", "h:1", "--ca", "a", "--cert", "c", "--key", "k"];
        let ask = |words: &[&str]| parse(&[&["unnamed"], words, &tls].concat());
        let (id, name) = ("7".to_owned(), "a b".to_owned());
        let wants = [
            (&["list", "b"][..], UnnamedStep::List),
            (&["name", "b", "7", "a b"], UnnamedStep::Name { id, name }),
            (
                &["remove", "b", "7"],
                UnnamedStep::Remove { id: "7".into() },
            ),
        ];
        for (words, want) in wants {
            match ask(words).expect("parses") {
                Command::Unnamed {
                    step,
                    bucket,
                    control,
                } => {
                    assert_eq!((step, bucket.as_str()), (want, "b"));
                    assert_eq!(control.addrs, ["h:1"]);
                }
                _ => panic!("expected Unnamed"),
            }
        }
        for words in [
            &[][..],
            &["list"],
            &["list", "b", "c"],
            &["name", "b", "7"],
            &["remove", "b"],
            &["remove", "b", "7", "--all"],
        ] {
            assert!(ask(words).is_err(), "{words:?}");
        }
    }

    /// A bucket is the namespace that the S3 listener makes of its name, and
    /// an id is the namespace itself.
    #[test]
    fn a_bucket_is_its_name_or_its_id() {
        let of_name = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"b").to_string();
        assert_eq!(namespace_of("b").value, of_name);
        assert_eq!(namespace_of(&of_name).value, of_name);
    }

    /// #68 — `topology namespace-create <id> --tenant <uuid> [--shards N]`
    #[test]
    fn topology_namespace_create_parses_required_and_optional_flags() {
        // Required-only: namespace-id + --tenant. shards omitted →
        // server-side computes from active_node_count.
        let cmd = parse(&[
            "topology",
            "namespace-create",
            "bench-ns-0",
            "--tenant",
            "00000000-0000-0000-0000-000000000001",
        ])
        .expect("namespace-create bench-ns-0 --tenant <uuid>");
        match cmd {
            Command::TopologyCreateNamespace {
                namespace_id,
                tenant_id,
                shards,
                ..
            } => {
                assert_eq!(namespace_id, "bench-ns-0");
                assert_eq!(tenant_id, "00000000-0000-0000-0000-000000000001");
                assert!(
                    shards.is_none(),
                    "shards omitted → None so server picks the default"
                );
            }
            _ => panic!("expected TopologyCreateNamespace"),
        }

        // With explicit --shards 3
        let cmd = parse(&[
            "topology",
            "namespace-create",
            "bench-ns-0",
            "--tenant",
            "00000000-0000-0000-0000-000000000001",
            "--shards",
            "3",
        ])
        .expect("with --shards");
        match cmd {
            Command::TopologyCreateNamespace { shards, .. } => {
                assert_eq!(shards, Some(3));
            }
            _ => panic!("expected TopologyCreateNamespace"),
        }

        // Missing --tenant
        assert!(parse(&["topology", "namespace-create", "bench-ns-0"]).is_err());
        // Missing namespace-id
        assert!(parse(&["topology", "namespace-create"]).is_err());
        // --shards 0
        assert!(parse(&[
            "topology",
            "namespace-create",
            "bench-ns-0",
            "--tenant",
            "00000000-0000-0000-0000-000000000001",
            "--shards",
            "0"
        ])
        .is_err());
        // Unknown topology subcommand
        assert!(parse(&["topology", "shard-merge", "x"]).is_err());
    }

    #[test]
    fn format_topology_create_namespace_renders_success_and_conflict() {
        // Success body
        let body = r#"{"namespace_id":"bench-ns-0","tenant_id":"00000000-0000-0000-0000-000000000001","shard_count":3}"#;
        let out = format_topology_create_namespace(body);
        assert!(out.contains("Namespace created"), "headline missing");
        assert!(out.contains("bench-ns-0"), "namespace_id missing");
        assert!(out.contains("shard_count:  3"), "shard count missing");

        // Idempotent re-invocation body (409)
        let body = r#"{"error":"namespace already exists","namespace_id":"bench-ns-0","existing_shard_count":3}"#;
        let out = format_topology_create_namespace(body);
        assert!(out.contains("already exists"), "echo error message");
        assert!(
            out.contains("existing_shard_count=3"),
            "include existing count so caller can no-op without re-parsing"
        );

        // Generic error
        let body = r#"{"error":"forward request to: NodeId(2)"}"#;
        let out = format_topology_create_namespace(body);
        assert!(out.contains("Namespace create failed"));
        assert!(out.contains("forward request to"));
    }

    #[test]
    fn tenant_create_project_requires_org_and_name() {
        let cmd = parse(&["tenant", "create-project", "ORG-1", "myproj"]).unwrap();
        match cmd {
            Command::TenantCreateProject { org_id, name } => {
                assert_eq!(org_id, "ORG-1");
                assert_eq!(name, "myproj");
            }
            _ => panic!("expected TenantCreateProject"),
        }
        assert!(parse(&["tenant", "create-project", "ORG-1"]).is_err());
        assert!(parse(&["tenant", "create-project"]).is_err());
    }

    #[test]
    fn tenant_create_workload_requires_project_and_name() {
        let cmd = parse(&["tenant", "create-workload", "PROJ-1", "trainer"]).unwrap();
        match cmd {
            Command::TenantCreateWorkload { project_id, name } => {
                assert_eq!(project_id, "PROJ-1");
                assert_eq!(name, "trainer");
            }
            _ => panic!("expected TenantCreateWorkload"),
        }
        assert!(parse(&["tenant", "create-workload"]).is_err());
    }

    #[test]
    fn tenant_create_namespace_requires_workload_and_name() {
        let cmd = parse(&["tenant", "create-namespace", "WL-1", "ns-a"]).unwrap();
        match cmd {
            Command::TenantCreateNamespace { workload_id, name } => {
                assert_eq!(workload_id, "WL-1");
                assert_eq!(name, "ns-a");
            }
            _ => panic!("expected TenantCreateNamespace"),
        }
    }

    #[test]
    fn tenant_describe_takes_one_id() {
        let cmd = parse(&["tenant", "describe", "ORG-1"]).unwrap();
        match cmd {
            Command::TenantDescribe { id, .. } => assert_eq!(id, "ORG-1"),
            _ => panic!("expected TenantDescribe"),
        }
        assert!(parse(&["tenant", "describe"]).is_err());
    }

    #[test]
    fn tenant_reads_name_their_access_request() {
        let cmd = parse(&[
            "tenant",
            "list",
            "--access-request",
            "r 1",
            "--type",
            "project",
        ]);
        let Command::TenantList { kind, access } = cmd.unwrap() else {
            panic!("expected TenantList")
        };
        assert_eq!(kind, "project");
        assert_eq!(access.on("/p"), "/p?access_request=r%201");
        let cmd = parse(&[
            "tenant",
            "describe",
            "x",
            "--access-request",
            "r",
            "--tenant",
            "t",
        ]);
        let Command::TenantDescribe { access, .. } = cmd.unwrap() else {
            panic!("expected TenantDescribe")
        };
        assert_eq!(access.on("/d?id=x"), "/d?id=x&access_request=r&tenant=t");
        assert!(parse(&["tenant", "list", "--access-request"]).is_err());
        assert!(parse(&["tenant", "describe", "x", "--nope"]).is_err());
    }

    #[test]
    fn tenant_delete_supports_yes_flag() {
        let cmd = parse(&["tenant", "delete", "ORG-1"]).unwrap();
        match cmd {
            Command::TenantDelete { id, yes } => {
                assert_eq!(id, "ORG-1");
                assert!(!yes);
            }
            _ => panic!("expected TenantDelete"),
        }
        let cmd_yes = parse(&["tenant", "delete", "ORG-1", "--yes"]).unwrap();
        match cmd_yes {
            Command::TenantDelete { id, yes } => {
                assert_eq!(id, "ORG-1");
                assert!(yes);
            }
            _ => panic!("expected TenantDelete with --yes"),
        }
        assert!(parse(&["tenant", "delete"]).is_err());
    }

    // --- D4: keys shred ------------------------------------------------

    #[test]
    fn keys_shred_names_a_tenant_and_a_keyserver() {
        let on = [
            "--keyserver",
            "ks",
            "--ca",
            "a",
            "--cert",
            "c",
            "--key",
            "k",
        ];
        let with = |head: &[&str]| parse(&[head, &on].concat());
        for (args, confirmed) in [
            (&["keys", "shred", "TENANT-1"][..], false),
            (&["keys", "shred", "TENANT-1", "--yes"], true),
        ] {
            let Command::KeysShred { tenant_id, yes, .. } = with(args).unwrap() else {
                panic!("expected KeysShred");
            };
            assert_eq!((tenant_id.as_str(), yes), ("TENANT-1", confirmed));
        }
        for bad in [
            &["keys", "shred"][..],
            &["keys", "shred", "T", "--now"],
            &["keys", "shred", "T", "--without-hold-check"],
            &[
                "keys",
                "shred",
                "T",
                "--without-hold-check",
                "--reason",
                " ",
            ],
            &["keys", "shred", "T", "--reason", "closed"],
        ] {
            assert!(with(bad).is_err(), "{bad:?}");
        }
        let forced = [
            "keys",
            "shred",
            "T",
            "--without-hold-check",
            "--reason",
            "x",
        ];
        let Command::KeysShred { unchecked, .. } = with(&forced).unwrap() else {
            panic!("expected KeysShred");
        };
        assert_eq!(unchecked.as_deref(), Some("x"));
        if std::env::var_os("KISEKI_KEYSERVER").is_none() {
            assert!(parse(&["keys", "shred", "TENANT-1", "--yes"]).is_err());
        }
    }

    #[test]
    fn keys_destroy_names_the_retirement_and_a_reason() {
        let on = [
            "--keyserver",
            "ks",
            "--ca",
            "a",
            "--cert",
            "c",
            "--key",
            "k",
        ];
        let with = |args: &[&str]| parse(&[&["keys", "destroy"], args, &on].concat());
        let id = "00000000-0000-0000-0000-000000000007";
        let whole = ["--retirement", id, "--reason", "old"];
        for (more, confirmed) in [(&[][..], false), (&["--yes"], true)] {
            let Command::KeysDestroy {
                retirement,
                reason,
                yes,
                ..
            } = with(&[&whole[..], more].concat()).unwrap()
            else {
                panic!("expected KeysDestroy");
            };
            assert_eq!(retirement, uuid::Uuid::from_u128(7));
            assert_eq!((reason.as_str(), yes), ("old", confirmed));
        }
        for (bad, why) in [
            (&["--reason", "old"][..], "--retirement ID"),
            (&["--retirement", id], "--reason"),
            (&["--retirement", id, "--reason", " "], "--reason"),
            (
                &["--retirement", "3", "--reason", "old"],
                "a retirement's id",
            ),
            (&["--up-to", "3", "--reason", "old"], "unknown"),
        ] {
            let refused = with(bad).err().unwrap_or_else(|| panic!("{bad:?}"));
            assert!(refused.contains(why), "{bad:?}: {refused}");
        }
    }

    #[test]
    fn keys_retire_names_an_epoch_or_a_retirement() {
        let on = [
            "--keyserver",
            "ks",
            "--ca",
            "a",
            "--cert",
            "c",
            "--key",
            "k",
        ];
        let with = |args: &[&str]| parse(&[&["keys", "retire"], args, &on].concat());
        let id = "00000000-0000-0000-0000-000000000007";
        for (args, wanted) in [
            (["--up-to", "3"], RetireStep::UpTo(3)),
            (
                ["--cancel", id],
                RetireStep::Cancel(uuid::Uuid::from_u128(7)),
            ),
        ] {
            let args = [&args[..], &["--reason", "old"]].concat();
            let Command::KeysRetire { step, reason, .. } = with(&args).unwrap() else {
                panic!("expected KeysRetire");
            };
            assert_eq!((step, reason.as_str()), (wanted, "old"));
        }
        for (bad, why) in [
            (&["--reason", "old"][..], "--up-to EPOCH or --cancel"),
            (&["--up-to", "3"], "--reason"),
            (&["--up-to", "3", "--reason", " "], "--reason"),
            (&["--up-to", "x", "--reason", "old"], "an epoch's number"),
            (&["--cancel", "3", "--reason", "old"], "a retirement's id"),
            (
                &["--up-to", "3", "--cancel", id, "--reason", "old"],
                "one of",
            ),
            (
                &["--up-to", "3", "--up-to", "4", "--reason", "old"],
                "one of",
            ),
            (&["--now", "--reason", "old"], "unknown"),
        ] {
            let refused = with(bad).err().unwrap_or_else(|| panic!("{bad:?}"));
            assert!(refused.contains(why), "{bad:?}: {refused}");
        }
    }

    /// D26a: each break-glass step parses with the keyserver flags; the
    /// required pieces (reason, answer, numeric id, mTLS material) refuse
    /// when missing. The environment fallbacks are not set in this test.
    #[test]
    fn keys_break_glass_parses_each_step() {
        let tls = [
            "--keyserver",
            "127.0.0.1:7443, ks-2:7443",
            "--ca",
            "ca.pem",
            "--cert",
            "c.pem",
            "--key",
            "k.pem",
        ];
        let with = |head: &[&str]| {
            let mut v = head.to_vec();
            v.extend_from_slice(&tls);
            parse(&v)
        };
        let target = ServerTarget {
            addrs: vec!["127.0.0.1:7443".into(), "ks-2:7443".into()],
            ca: "ca.pem".into(),
            cert: "c.pem".into(),
            key: "k.pem".into(),
        };
        let step_of = |c: Command| match c {
            Command::KeysBreakGlass {
                step,
                keyserver,
                yes,
            } => {
                assert_eq!(keyserver, target);
                (step, yes)
            }
            _ => panic!("expected KeysBreakGlass"),
        };
        assert_eq!(
            step_of(
                with(&[
                    "keys",
                    "break-glass",
                    "propose",
                    "T",
                    "--reason",
                    "court order"
                ])
                .unwrap()
            ),
            (
                BreakGlassStep::Propose {
                    tenant_id: "T".into(),
                    reason: "court order".into(),
                    without_hold_check: false,
                },
                false
            )
        );
        assert_eq!(
            step_of(with(&["keys", "break-glass", "approve", "7"]).unwrap()).0,
            BreakGlassStep::Approve {
                request_id: 7,
                without_hold_check: false,
            }
        );
        let too = [
            "keys",
            "break-glass",
            "approve",
            "7",
            "--without-hold-check",
        ];
        assert_eq!(
            step_of(with(&too).unwrap()).0,
            BreakGlassStep::Approve {
                request_id: 7,
                without_hold_check: true,
            }
        );
        assert_eq!(
            step_of(with(&["keys", "break-glass", "respond", "7", "--object"]).unwrap()).0,
            BreakGlassStep::Respond {
                request_id: 7,
                acknowledge: false,
                without_hold_check: false,
            }
        );
        assert_eq!(
            step_of(with(&["keys", "break-glass", "execute", "7", "--yes"]).unwrap()),
            (BreakGlassStep::Execute { request_id: 7 }, true)
        );
        for bad in [
            &["keys", "break-glass", "propose", "T"][..],
            &["keys", "break-glass", "propose", "T", "--reason", " "],
            &["keys", "break-glass", "respond", "7"],
            &["keys", "break-glass", "approve", "seven"],
            &["keys", "break-glass", "destroy", "7"],
            &[
                "keys",
                "break-glass",
                "execute",
                "7",
                "--without-hold-check",
            ],
        ] {
            assert!(with(bad).is_err(), "{bad:?} must refuse");
        }
        if std::env::var_os("KISEKI_KEYSERVER").is_none() {
            assert!(
                parse(&["keys", "break-glass", "approve", "7"]).is_err(),
                "no keyserver named: must refuse"
            );
        }
    }

    // --- D5: audit query supports --local-only -------------------------

    #[test]
    fn audit_query_defaults_to_cluster_aggregation() {
        let cmd = parse(&["audit", "query"]).unwrap();
        match cmd {
            Command::AuditQuery { local_only, .. } => assert!(!local_only),
            _ => panic!("expected AuditQuery"),
        }
    }

    #[test]
    fn audit_query_local_only_opts_out_of_aggregation() {
        let cmd = parse(&["audit", "query", "--local-only"]).unwrap();
        match cmd {
            Command::AuditQuery { local_only, .. } => assert!(local_only),
            _ => panic!("expected AuditQuery"),
        }
    }

    #[test]
    fn audit_query_local_only_works_with_filters() {
        let cmd = parse(&[
            "audit",
            "query",
            "--tenant",
            "00000000-0000-0000-0000-000000000001",
            "--limit",
            "10",
            "--local-only",
        ])
        .unwrap();
        match cmd {
            Command::AuditQuery {
                tenant,
                limit,
                local_only,
                ..
            } => {
                assert_eq!(
                    tenant.as_deref(),
                    Some("00000000-0000-0000-0000-000000000001")
                );
                assert_eq!(limit, Some(10));
                assert!(local_only);
            }
            _ => panic!("expected AuditQuery"),
        }
    }

    /// How far it is with old keys, for each node that is not through.
    #[test]
    fn the_status_of_the_keys_names_what_is_left() {
        let body = r#"{"available":true,"current_epoch":4,"epochs":[{"epoch":4,"is_current":true}],
            "retirement":{"id":"an-id","up_to":3,"by":"carol","reason":"each quarter",
            "asked_at_ms":0,"quiet_since_ms":0,"quiet_last_ms":0,"quiet_ms":0,"heard_at_ms":86400000,"keep_ms":604800000,"through":false,
            "waits_for_words_only":false,"nodes":[{"node_id":1,"state":"nothing left"},
            {"node_id":2,"state":"has some","chunk_parts":7,"slab_parts":0,"logs":1},
            {"node_id":3,"state":"not known"}]}}"#;
        let text = format_keys_status(body);
        for part in [
            "all epochs up to 3",
            "asked by carol at 1970-01-01T00:00:00.000Z: each quarter",
            "not so yet",
            "the keyservers said at 1970-01-02T00:00:00.000Z",
            "node 1: nothing left\n",
            "node 2: has some: 7 parts of chunks, 1 logs of shards\n",
            "node 3: not known\n",
        ] {
            assert!(text.contains(part), "{part:?} is not in {text}");
        }

        let quiet = body
            .replace(
                r#""quiet_since_ms":0,"quiet_last_ms":0,"quiet_ms":0"#,
                r#""quiet_since_ms":86400000,"quiet_last_ms":864000000,"quiet_ms":691200000"#,
            )
            .replace(r#""through":false"#, r#""through":true"#);
        let text = format_keys_status(&quiet);
        assert!(
            text.contains(
                "since 1970-01-02T00:00:00.000Z: 8 of 7 days. That is enough: `keys destroy`"
            ),
            "{text}"
        );
        assert!(
            text.contains("said so last at 1970-01-11T00:00:00.000Z"),
            "{text}"
        );
        assert!(!text.contains("not all have told"), "{text}");
        let open = body.replace(
            r#""waits_for_words_only":false"#,
            r#""waits_for_words_only":true"#,
        );
        assert!(format_keys_status(&open).contains("not all have told"));

        let idle = r#"{"available":true,"current_epoch":4,"epochs":[],"retirement":null}"#;
        assert!(!format_keys_status(idle).contains("Retiring"));
    }
}
