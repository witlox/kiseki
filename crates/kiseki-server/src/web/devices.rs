//! `/admin/storage/devices`: the data devices of the node that is asked (ADR-050 rev 3).

use std::collections::HashMap;

use axum::extract::Query;
use axum::http::StatusCode;
use axum::Json;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient;
use serde_json::{json, Value};
use tonic::transport::Channel;

use super::admin_extra::{dial_local_storage_admin, grpc_status_to_http, parse_json_body};

type Answer = (StatusCode, Json<Value>);

#[allow(clippy::needless_pass_by_value)] // As `map_err` gives it.
fn refused(status: tonic::Status) -> Answer {
    let why = json!({ "error": status.message() });
    (grpc_status_to_http(&status), Json(why))
}

async fn node() -> Result<StorageAdminServiceClient<Channel>, Answer> {
    Ok(StorageAdminServiceClient::new(
        dial_local_storage_admin().await?,
    ))
}

fn either(answer: Result<Value, Answer>) -> Answer {
    answer.map_or_else(|refused| refused, |value| (StatusCode::OK, Json(value)))
}

/// The body, and the device that it names.
fn asked(body: &str) -> Result<(Value, String), Answer> {
    let body = parse_json_body(body)?;
    let id = body.get("device_id").and_then(Value::as_str);
    let Some(id) = id.filter(|id| !id.is_empty()).map(str::to_owned) else {
        let why = json!({ "error": "device_id is required" });
        return Err((StatusCode::BAD_REQUEST, Json(why)));
    };
    Ok((body, id))
}

/// How fast, or 0 if the body does not say.
fn megabytes(body: &Value) -> Result<u64, Answer> {
    let Some(asked) = body.get("throughput_mb_s").filter(|v| !v.is_null()) else {
        return Ok(0);
    };
    let why = json!({ "error": "throughput_mb_s has to be a whole number" });
    asked.as_u64().ok_or((StatusCode::BAD_REQUEST, Json(why)))
}

#[cfg(test)]
#[test]
fn a_rate_that_is_no_number_is_refused() {
    let asked = |rate: Value| megabytes(&json!({ "throughput_mb_s": rate })).ok();
    assert_eq!(asked(json!(20)), Some(20));
    assert_eq!(asked(Value::Null), Some(0));
    assert_eq!(megabytes(&json!({})).ok(), Some(0));
    for no in [json!("20"), json!(1.5), json!(-1)] {
        assert_eq!(asked(no), None);
    }
}

fn device_json(d: &pb::DeviceInfo) -> Value {
    let evacuation = d.evacuation.as_ref().map(|e| {
        json!({
            "moved_records": e.moved_records,
            "moved_bytes": e.moved_bytes,
            "waits_for_repair": e.waits_for_repair,
            "lost": e.lost,
            "held": e.held,
            "not_asked_for": e.not_asked_for,
            "problem": e.problem,
        })
    });
    json!({
        "node_id": d.node_id,
        "device_id": d.device_id,
        "state": d.state,
        "path": d.path,
        "resolved_path": d.resolved_path,
        "serial": d.serial,
        "device_class": d.device_class,
        "capacity_bytes": d.capacity_bytes,
        "used_bytes": d.used_bytes,
        "online": d.online,
        "evacuating": d.evacuating,
        "evacuation_pct": d.evacuation_pct,
        "evacuation": evacuation,
    })
}

/// `GET /admin/storage/devices[?device=<id>]`: all of them, or one with what is on it.
pub(super) async fn list(Query(q): Query<HashMap<String, String>>) -> Answer {
    let ask = async {
        let mut node = node().await?;
        if let Some(device_id) = q.get("device").cloned() {
            let ask = pb::GetDeviceRequest { device_id };
            let device = node.get_device(ask).await.map_err(refused)?.into_inner();
            let mut told = device_json(&device);
            told["records"] = json!(device.records);
            told["record_bytes"] = json!(device.record_bytes);
            return Ok(told);
        }
        let pool_name = q.get("pool").cloned().unwrap_or_default();
        let ask = pb::ListDevicesRequest { pool_name };
        let all = node.list_devices(ask).await.map_err(refused)?.into_inner();
        let all: Vec<_> = all.devices.iter().map(device_json).collect();
        Ok(json!({ "devices": all }))
    };
    either(ask.await)
}

/// `POST /admin/storage/devices/add`: refused, with what to do instead.
pub(super) async fn add() -> Answer {
    let ask = async {
        let ask = pb::AddDeviceRequest::default();
        node().await?.add_device(ask).await.map_err(refused)?;
        Ok(json!({}))
    };
    either(ask.await)
}

/// `POST /admin/storage/devices/remove` with `{"device_id"}`.
pub(super) async fn remove(body: String) -> Answer {
    let ask = async {
        let (_, device_id) = asked(&body)?;
        let ask = pb::RemoveDeviceRequest { device_id };
        let device_id = ask.device_id.clone();
        let taken = node().await?.remove_device(ask).await.map_err(refused)?;
        let taken = taken.into_inner();
        Ok(json!({
            "node_id": taken.node_id,
            "device_id": device_id,
            "path": taken.path,
            "resolved_path": taken.resolved_path,
            "serial": taken.serial,
            "beside": taken.beside,
            "can_be_pulled": taken.can_be_pulled,
            "next": next(&taken),
        }))
    };
    either(ask.await)
}

/// What the operator has to do with a device that is given up.
fn next(taken: &pb::RemoveDeviceResponse) -> String {
    if taken.path.is_empty() {
        return "the node's configuration does not name the device".to_owned();
    }
    let path = &taken.path;
    let config = format!("take {path} out of KISEKI_RAW_DEVICES before the node starts again");
    if taken.can_be_pulled {
        return format!("{config}; the disk can be pulled");
    }
    let beside = taken.beside.join(", ");
    if beside.is_empty() {
        return format!(
            "{config}; what else is on the disk is not known, so look before you pull it"
        );
    }
    format!("{config}; do NOT pull the disk, on which is also: {beside}")
}

/// `POST /admin/storage/devices/evacuate` with `{"device_id", "throughput_mb_s"?}`.
pub(super) async fn evacuate(body: String) -> Answer {
    let ask = async {
        let (body, device_id) = asked(&body)?;
        let ask = pb::EvacuateDeviceRequest {
            device_id,
            throughput_mb_s: megabytes(&body)?,
        };
        let begun = node().await?.evacuate_device(ask).await.map_err(refused)?;
        let device_id = begun.into_inner().evacuation_id;
        Ok(json!({ "device_id": device_id, "evacuating": true }))
    };
    either(ask.await)
}

/// `POST /admin/storage/devices/cancel` with `{"device_id"}`.
pub(super) async fn cancel(body: String) -> Answer {
    let ask = async {
        let (_, device_id) = asked(&body)?;
        let ask = pb::CancelEvacuationRequest {
            evacuation_id: device_id.clone(),
        };
        node()
            .await?
            .cancel_evacuation(ask)
            .await
            .map_err(refused)?;
        Ok(json!({ "device_id": device_id, "evacuating": false }))
    };
    either(ask.await)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-050 D8: "pull it" is said of a whole disk with nothing else on it only.
    #[test]
    fn a_disk_with_something_else_on_it_is_not_to_be_pulled() {
        let mut taken = pb::RemoveDeviceResponse {
            path: "/dev/x".to_owned(),
            can_be_pulled: true,
            ..Default::default()
        };
        assert!(next(&taken).ends_with("the disk can be pulled"));
        taken.can_be_pulled = false;
        assert!(next(&taken).ends_with("look before you pull it"));
        taken.beside = vec!["the filesystem at /".to_owned()];
        assert!(
            next(&taken).ends_with("do NOT pull the disk, on which is also: the filesystem at /")
        );
        assert!(next(&taken).starts_with("take /dev/x out of KISEKI_RAW_DEVICES"));
        taken.path.clear();
        assert_eq!(
            next(&taken),
            "the node's configuration does not name the device"
        );
    }
}
