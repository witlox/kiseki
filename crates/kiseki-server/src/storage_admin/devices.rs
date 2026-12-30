//! The calls about data devices (ADR-050 rev 3).

use kiseki_audit::{audit_text, Named};
use kiseki_block::{DetectedMedium, Shown, StorageTier};
use kiseki_chunk::persistent_store::DeviceError;
use kiseki_chunk::pool::{AffinityPool, DeviceClass};
use kiseki_proto::v1 as pb;
use tonic::Status;

use super::StorageAdminGrpc;
use crate::devices::{state_of, written, Devices, NotBegun};
use crate::pool_overrides::PoolThresholds;

/// As the pools name them.
fn class(medium: DetectedMedium) -> &'static str {
    match (medium, StorageTier::of(medium)) {
        (DetectedMedium::Virtual, _) => "virtual",
        (_, StorageTier::Fast) => "nvme_ssd",
        (_, StorageTier::Bulk) => "sata_ssd",
        (_, StorageTier::Cold) => "hdd",
    }
}

fn info(devices: &Devices, shown: &Shown) -> pb::DeviceInfo {
    let id = &shown.place.device_id;
    let hardware = devices.hardware(id);
    let path = devices.path(id).map(|p| p.display().to_string());
    let state = state_of(shown);
    let evacuation = (state == "evacuating").then(|| {
        let now = devices.progress();
        pb::EvacuationProgress {
            moved_records: now.moved.records,
            moved_bytes: now.moved.bytes,
            waits_for_repair: now.unreadable.waits,
            lost: now.unreadable.lost,
            held: now.unreadable.held,
            not_asked_for: now.unreadable.not_asked_for,
            problem: now.problem,
        }
    });
    let usage = shown.usage.as_ref();
    let used = usage.map_or(0, |u| u.used_bytes);
    let moved = evacuation.as_ref().map_or(0, |e| e.moved_bytes);
    // What was used when it began is what was moved and what is left.
    let part = moved
        .saturating_mul(100)
        .checked_div(moved.saturating_add(used));
    pb::DeviceInfo {
        device_id: written(id),
        pool_name: String::new(),
        device_class: usage.map_or("", |u| class(u.medium)).to_owned(),
        capacity_bytes: usage.map_or(0, |u| u.total_bytes),
        used_bytes: used,
        online: usage.is_some(),
        evacuating: evacuation.is_some(),
        evacuation_pct: u32::try_from(part.unwrap_or(0)).unwrap_or(100),
        sampled_at: StorageAdminGrpc::now_iso(),
        node_id: devices.node(),
        state: state.to_owned(),
        path: path.unwrap_or_default(),
        resolved_path: hardware
            .as_ref()
            .map(|h| h.resolved.display().to_string())
            .unwrap_or_default(),
        serial: hardware.map(|h| h.serial).unwrap_or_default(),
        records: 0,
        record_bytes: 0,
        evacuation,
    }
}

/// Reading what a device is may block.
async fn infos(
    devices: std::sync::Arc<Devices>,
    of: Vec<Shown>,
) -> Result<Vec<pb::DeviceInfo>, Status> {
    let told = move || of.iter().map(|shown| info(&devices, shown)).collect();
    let told = tokio::task::spawn_blocking(told).await;
    told.map_err(|e| Status::internal(format!("the devices cannot be looked at: {e}")))
}

fn refusal(e: &DeviceError) -> Status {
    match e {
        DeviceError::Unknown => Status::not_found(e.to_string()),
        DeviceError::Store(_) => Status::unavailable(e.to_string()),
        DeviceError::NotSynced { .. } => Status::unknown(e.to_string()),
        _ => Status::failed_precondition(e.to_string()),
    }
}

impl StorageAdminGrpc {
    /// The pool, with the number of this node's devices that its data can go to.
    pub(super) fn pool_info(
        &self,
        pool: &AffinityPool,
        overrides: Option<PoolThresholds>,
    ) -> pb::PoolInfo {
        let mut told = super::pool_to_proto_with_overrides(pool, overrides);
        if let Some(devices) = &self.devices {
            let tier = match pool.device_class {
                DeviceClass::NvmeSsd => Some(StorageTier::Fast),
                DeviceClass::Ssd => Some(StorageTier::Bulk),
                DeviceClass::Hdd => Some(StorageTier::Cold),
                DeviceClass::Mixed => None,
            };
            let all = devices.all();
            let of_it = all.iter().filter_map(|d| d.usage.as_ref()).filter(|usage| {
                let own = StorageTier::of(usage.medium);
                usage.takes_data && tier.is_none_or(|tier| tier == own)
            });
            told.device_count = u32::try_from(of_it.count()).unwrap_or(u32::MAX);
        }
        told
    }

    fn devices(&self) -> Result<&std::sync::Arc<Devices>, Status> {
        let none = "this node keeps its data in memory, and has no devices";
        self.devices
            .as_ref()
            .ok_or_else(|| Status::failed_precondition(none))
    }

    fn device(&self, id: &str) -> Result<(&std::sync::Arc<Devices>, Shown), Status> {
        if id.is_empty() {
            return Err(Status::invalid_argument("device_id is required"));
        }
        let devices = self.devices()?;
        let shown = devices.named(id).ok_or_else(|| {
            let node = devices.node();
            Status::not_found(format!(
                "node {node} has no device {id}: ask the node that has it"
            ))
        })?;
        Ok((devices, shown))
    }

    pub(super) async fn devices_of_node(&self, pool: &str) -> Result<Vec<pb::DeviceInfo>, Status> {
        if !pool.is_empty() {
            let why = "a device belongs to no pool: leave the pool's name out";
            return Err(Status::invalid_argument(why));
        }
        let Some(devices) = &self.devices else {
            return Ok(Vec::new());
        };
        infos(std::sync::Arc::clone(devices), devices.all()).await
    }

    pub(super) async fn one_device(&self, id: &str) -> Result<pb::DeviceInfo, Status> {
        let (devices, shown) = self.device(id)?;
        let device = shown.place.device_id;
        let told = infos(std::sync::Arc::clone(devices), vec![shown]).await?;
        let told = told.into_iter().next();
        let mut told = told.ok_or_else(|| Status::internal("a device is one"))?;
        // Counted after that: what an empty device waits for is not told with records on it.
        let on_it = devices.on_it(device).await.map_err(|e| refusal(&e))?;
        (told.records, told.record_bytes) = (on_it.records, on_it.bytes);
        Ok(told)
    }

    /// I-D2: in the audit log before it happens. Returns the evacuation's id.
    pub(super) async fn evacuate(
        &self,
        admin: &str,
        ask: &pb::EvacuateDeviceRequest,
    ) -> Result<String, Status> {
        let (devices, shown) = self.device(&ask.device_id)?;
        let device = shown.place.device_id;
        let id = written(&device);
        let what = audit_text!["device ", Named(&id), ": Healthy -> Evacuating"];
        self.audit_device_transition(admin, what, async {
            let begun = devices.evacuate(device, ask.throughput_mb_s).await;
            begun.map_err(|e| match &e {
                NotBegun::Segments { .. } => Status::failed_precondition(e.to_string()),
                NotBegun::Device(e) => refusal(e),
            })
        })
        .await?;
        Ok(id)
    }

    pub(super) async fn cancel_evacuation_of(&self, admin: &str, id: &str) -> Result<(), Status> {
        let (devices, shown) = self.device(id)?;
        let device = shown.place.device_id;
        let id = written(&device);
        let what = audit_text!["device ", Named(&id), ": Evacuating -> Healthy (cancelled)"];
        self.audit_device_transition(admin, what, async {
            devices.cancel(device).await.map_err(|e| refusal(&e))
        })
        .await
    }

    /// I-D5: that the device was given up, and that nothing is on it, is asked again now.
    pub(super) async fn take_out(
        &self,
        admin: &str,
        id: &str,
    ) -> Result<pb::RemoveDeviceResponse, Status> {
        let (devices, shown) = self.device(id)?;
        let device = shown.place.device_id;
        let id = written(&device);
        let what = audit_text!["device ", Named(&id), ": to be taken out of the machine"];
        self.audit_device_transition(admin, what, async {
            devices.may_be_taken_out(device).await.map_err(|e| {
                let mut why = e.to_string();
                if matches!(&e, DeviceError::NotEmpty { state, .. } if *state != kiseki_block::PlaceState::Removed)
                {
                    why.push_str(": evacuate it first, and wait until it is removed");
                }
                Status::new(refusal(&e).code(), why)
            })
        })
        .await?;
        let node = devices.node();
        let path = devices.path(&device).map(|p| p.display().to_string());
        let looked = std::sync::Arc::clone(devices);
        let hardware = tokio::task::spawn_blocking(move || looked.hardware(&device)).await;
        let hardware = hardware.ok().flatten();
        let can_be_pulled = hardware
            .as_ref()
            .is_some_and(super::super::shared_disk::Hardware::can_be_pulled);
        let (resolved_path, serial, beside) = hardware.map_or_else(Default::default, |h| {
            (h.resolved.display().to_string(), h.serial, h.beside)
        });
        Ok(pb::RemoveDeviceResponse {
            committed_at_log_index: 0,
            node_id: node,
            path: path.unwrap_or_default(),
            resolved_path,
            serial,
            beside,
            can_be_pulled,
        })
    }
}
