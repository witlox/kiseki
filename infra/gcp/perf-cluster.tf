terraform {
  required_providers {
    google = {
      source  = "hashicorp/google"
      version = "~> 5.0"
    }
  }
}

provider "google" {
  project = var.project_id
  region  = var.region
  zone    = var.zone
}

# ============================================================================
# Variables
# ============================================================================

variable "project_id" {
  description = "GCP project ID"
  type        = string
}

variable "region" {
  type    = string
  default = "europe-west6"
}

variable "zone" {
  type    = string
  default = "europe-west6-a"
}

variable "release_tag" {
  description = "GitHub release tag for kiseki binaries (e.g. 'v2026.39.501' or 'latest')"
  type        = string
  default     = "latest"
}

variable "binary_url_base" {
  description = <<-EOT
    Base URL for kiseki tarballs. When empty, defaults to
    `https://github.com/witlox/kiseki/releases/download/<release_tag>`.
    Override with a GCS bucket URL (e.g.
    `https://storage.googleapis.com/my-bucket/path`) to deploy a
    locally-built binary without waiting for the release pipeline.
    The setup scripts append `/kiseki-server-<arch>.tar.gz` and
    `/kiseki-client-<arch>.tar.gz` to whatever you set here.
  EOT
  type        = string
  default     = ""
}

locals {
  binary_url_base = var.binary_url_base != "" ? var.binary_url_base : "https://github.com/witlox/kiseki/releases/download/${var.release_tag}"
}

variable "profile" {
  description = <<-EOT
    Cluster profile — selects the shape *and* which benchmark suite the ctrl runs:

      "default"   — broad coverage. 6 × c3-standard-22 storage with 4 × local NVMe each:
                    2 NVMe as raw chunk pool (0.75 TB), 1 NVMe → LVM `kiseki_small`/data
                    LV → /mnt/fast-small (SmallObjectStore), 1 NVMe → LVM `kiseki_meta`/
                    data LV → /mnt/fast-meta (3 metadata fjall keyspaces). 3 × c3-
                    standard-22 client. 6 nodes ≥ EC-4+2 minimum, Tier_1 50 Gbps. Runs
                    perf-suite.sh. Capacity expansion is online OS LVM (ADR-049 §D8.2).
      "transport" — protocol/NIC ceiling. 3 × c3-standard-88 storage with 8 × local NVMe
                    each (3 TB / node), 3 × c3-standard-44 client. Tier_1 100 Gbps, disks
                    deliberately faster than the wire so any cap is gateway/grpc, not I/O.
                    Runs perf-suite-transport.sh.
      "gpu"       — ML training scenario. 3 × c3-standard-44 storage (4 × local NVMe,
                    Tier_1 50 Gbps), 2 × a2-highgpu-1g GPU clients (1 × A100 each).
                    Runs perf-suite-gpu.sh against the cuFile/GDS path.
      "compact"   — short manual matrix. 3 × c3-standard-44-lssd storage
                    (8 × local NVMe partitions / node, ~12 TB combined) +
                    2 × c3-standard-44 plain CPU clients. No GPU, no
                    cuFile path. Cheaper than `transport` (~$15/hr vs
                    ~$25/hr) for ad-hoc 3+2 perf runs. Same client
                    image + setup script as `transport`. Runs the full
                    `perf-suite.sh` matrix (S3 + NFSv4 + pNFS + FUSE);
                    on 2 clients (vs `default`'s 3) the pNFS aggregate
                    falls back to a 2-client fan-out.
  EOT
  type        = string
  default     = "default"
  validation {
    condition     = contains(["default", "transport", "gpu", "compact"], var.profile)
    error_message = "profile must be one of: default, transport, gpu, compact"
  }
}

# ============================================================================
# Profile shapes — every per-profile choice lives in this map
# ============================================================================

locals {
  profiles = {
    default = {
      label              = "default"
      storage_count      = 6
      storage_machine    = "c3-standard-22-lssd" # bundled NVMe (no scratch_disk blocks)
      storage_scratch    = 0                     # lssd: SSDs are bundled, not scratch
      storage_nvme_count = 4                     # device path count for raw_devices
      storage_tier_1     = false                 # c3-standard-22-lssd (22 vCPU) is below Tier_1 floor; 6×23 Gbps aggregate
      # ADR-049 §D8.2: peel N + M trailing NVMe off `raw_devices` to back
      # /mnt/fast-small (N) and /mnt/fast-meta (M). Remaining NVMe → chunks.
      # Total: 4 = 2 chunk + 1 small + 1 meta. Capacity-expansion is online
      # `vgextend + lvextend + resize2fs`, no kiseki migrate.
      fast_small_disks = 1
      fast_meta_disks  = 1
      client_count     = 3
      client_machine   = "c3-standard-22"
      client_cache_gb  = 200
      client_tier_1    = false # c3-standard-22 (22 vCPU) is below the Tier_1 floor
      client_gpu       = false
      client_image     = "rocky-linux-cloud/rocky-linux-9"
      client_setup     = "setup-perf-client.sh"
      bench_suite      = "perf-suite.sh"
    }
    transport = {
      label              = "transport"
      storage_count      = 3
      storage_machine    = "c3-standard-88-lssd" # bundled NVMe
      storage_scratch    = 0
      storage_nvme_count = 16 # c3-standard-88-lssd bundles 16 partitions
      storage_tier_1     = true
      # 16 NVMe → 10 chunk + 4 small + 2 meta (more small-files headroom
      # for the protocol-ceiling bench; metadata is small KV, 2 PVs is plenty).
      fast_small_disks = 4
      fast_meta_disks  = 2
      client_count     = 3
      client_machine   = "c3-standard-44"
      client_cache_gb  = 100
      client_tier_1    = true
      client_gpu       = false
      client_image     = "rocky-linux-cloud/rocky-linux-9"
      client_setup     = "setup-perf-client.sh"
      bench_suite      = "perf-suite-transport.sh"
    }
    gpu = {
      label              = "gpu"
      storage_count      = 3
      storage_machine    = "c3-standard-44-lssd" # bundled NVMe
      storage_scratch    = 0
      storage_nvme_count = 8 # c3-standard-44-lssd bundles 8 partitions
      storage_tier_1     = true
      # 8 NVMe → 5 chunk + 2 small + 1 meta.
      fast_small_disks = 2
      fast_meta_disks  = 1
      client_count     = 2
      client_machine   = "a2-highgpu-1g"
      client_cache_gb  = 1000
      client_tier_1    = false # a2-highgpu-1g (12 vCPU) is below the Tier_1 floor
      client_gpu       = true
      # Google's Deep Learning VM image: Debian 11 + CUDA 12.3 + nvidia drivers preinstalled.
      client_image = "deeplearning-platform-release/common-cu123-debian-11"
      client_setup = "setup-gpu-client.sh"
      bench_suite  = "perf-suite-gpu.sh"
    }
    compact = {
      label              = "compact"
      storage_count      = 3
      storage_machine    = "c3-standard-44-lssd" # bundled NVMe (same as `gpu`)
      storage_scratch    = 0
      storage_nvme_count = 8 # c3-standard-44-lssd bundles 8 partitions
      storage_tier_1     = true
      # 8 NVMe → 5 chunk + 2 small + 1 meta.
      fast_small_disks = 2
      fast_meta_disks  = 1
      client_count     = 2
      client_machine   = "c3-standard-44"
      client_cache_gb  = 100
      client_tier_1    = true
      client_gpu       = false
      client_image     = "rocky-linux-cloud/rocky-linux-9"
      client_setup     = "setup-perf-client.sh"
      bench_suite      = "perf-suite.sh" # full protocol matrix (S3 + NFSv4 + pNFS + FUSE)
    }
  }

  p = local.profiles[var.profile]

  # Local SSDs appear under stable by-id symlinks regardless of NVMe namespace ordering.
  # lssd machines use "google-local-nvme-ssd-N"; scratch-disk machines use "google-local-ssd-N".
  ssd_prefix  = local.p.storage_scratch > 0 ? "google-local-ssd" : "google-local-nvme-ssd"
  raw_devices = join(",", [for i in range(local.p.storage_nvme_count) : "/dev/disk/by-id/${local.ssd_prefix}-${i}"])

  storage_ips = [for i in range(local.p.storage_count) : "10.0.0.${10 + i}"]
  client_ips  = [for i in range(local.p.client_count) : "10.0.0.${30 + i}"]

  raft_port = 9300
  # D32a, D39c: a node's identity is its FQDN, so the voter list names the
  # instances by their GCE internal DNS names, not their IPs. Unset
  # KISEKI_PROFILE is production, which refuses an IP-listed voter.
  storage_fqdns = [for i in range(local.p.storage_count) : "kiseki-storage-${i + 1}.${var.zone}.c.${var.project_id}.internal"]
  all_peers     = join(",", [for i, fqdn in local.storage_fqdns : "${i + 1}=${fqdn}:${local.raft_port}"])
}

# ============================================================================
# Network
# ============================================================================

resource "google_compute_network" "net" {
  name                    = "kiseki-perf-${local.p.label}"
  auto_create_subnetworks = false
}

resource "google_compute_subnetwork" "sub" {
  name          = "kiseki-perf-${local.p.label}-sub"
  ip_cidr_range = "10.0.0.0/24"
  network       = google_compute_network.net.id
  region        = var.region
}

resource "google_compute_firewall" "internal" {
  name    = "kiseki-perf-${local.p.label}-internal"
  network = google_compute_network.net.name
  allow {
    protocol = "tcp"
    ports    = ["0-65535"]
  }
  allow {
    protocol = "udp"
    ports    = ["0-65535"]
  }
  allow {
    protocol = "icmp"
  }
  source_ranges = ["10.0.0.0/24"]
}

resource "google_compute_firewall" "ssh" {
  name    = "kiseki-perf-${local.p.label}-ssh"
  network = google_compute_network.net.name
  allow {
    protocol = "tcp"
    ports    = ["22"]
  }
  source_ranges = ["0.0.0.0/0"]
}

resource "google_compute_firewall" "services" {
  name    = "kiseki-perf-${local.p.label}-svc"
  network = google_compute_network.net.name
  allow {
    protocol = "tcp"
    # 2049 NFSv4 MDS, 2052 pNFS DS (kernel client mounts the DS over
    # this port once the MDS issues a LAYOUTGET — see ADR-038 §pNFS).
    ports = ["2049", "2052", "9000", "9090", "9100", "9101", "9102", "9103"]
  }
  source_ranges = ["0.0.0.0/0"]
  target_tags   = ["kiseki-storage"]
}

# ============================================================================
# Storage nodes
# ----------------------------------------------------------------------------
# N × <profile machine> with M × local NVMe SSD as RAW block devices.
# Disks are NOT mounted — Kiseki DeviceBackend manages them directly.
# ============================================================================

resource "google_compute_instance" "storage" {
  count        = local.p.storage_count
  name         = "kiseki-storage-${count.index + 1}"
  machine_type = local.p.storage_machine
  zone         = var.zone
  tags         = ["kiseki-storage"]

  boot_disk {
    initialize_params {
      image = "rocky-linux-cloud/rocky-linux-9"
      size  = 50
      type  = "pd-ssd"
    }
  }

  dynamic "scratch_disk" {
    for_each = range(local.p.storage_scratch)
    content {
      interface = "NVME"
    }
  }

  network_interface {
    subnetwork = google_compute_subnetwork.sub.id
    network_ip = local.storage_ips[count.index]
    nic_type   = "GVNIC"
    access_config {}
  }

  dynamic "network_performance_config" {
    for_each = local.p.storage_tier_1 ? [1] : []
    content {
      total_egress_bandwidth_tier = "TIER_1"
    }
  }

  metadata = {
    enable-oslogin = "TRUE"
  }

  metadata_startup_script = templatefile("${path.module}/scripts/setup-raw-storage.sh", {
    node_id          = count.index + 1
    node_ip          = local.storage_ips[count.index]
    all_peers        = local.all_peers
    raft_port        = local.raft_port
    raw_devices      = local.raw_devices
    device_class     = "nvme"
    meta_dir         = "/var/lib/kiseki"
    fast_small_disks = local.p.fast_small_disks
    fast_meta_disks  = local.p.fast_meta_disks
    release_tag      = var.release_tag
    binary_url_base  = local.binary_url_base
  })
}

# ============================================================================
# Client nodes
# ----------------------------------------------------------------------------
# Profile-determined: CPU clients for default/transport, GPU clients for gpu.
# ============================================================================

resource "google_compute_instance" "client" {
  count        = local.p.client_count
  name         = "kiseki-client-${count.index + 1}"
  machine_type = local.p.client_machine
  zone         = var.zone

  boot_disk {
    initialize_params {
      image = local.p.client_image
      size  = local.p.client_gpu ? 100 : 50
      type  = "pd-ssd"
    }
  }

  attached_disk {
    source      = google_compute_disk.cache[count.index].id
    device_name = "kiseki-cache"
    mode        = "READ_WRITE"
  }

  dynamic "guest_accelerator" {
    for_each = local.p.client_gpu ? [1] : []
    content {
      type  = "nvidia-tesla-a100"
      count = 1
    }
  }

  scheduling {
    on_host_maintenance = local.p.client_gpu ? "TERMINATE" : "MIGRATE"
    automatic_restart   = true
  }

  network_interface {
    subnetwork = google_compute_subnetwork.sub.id
    network_ip = local.client_ips[count.index]
    nic_type   = "GVNIC"
    access_config {}
  }

  dynamic "network_performance_config" {
    for_each = local.p.client_tier_1 ? [1] : []
    content {
      total_egress_bandwidth_tier = "TIER_1"
    }
  }

  metadata = {
    enable-oslogin        = "TRUE"
    install-nvidia-driver = local.p.client_gpu ? "True" : null
  }

  metadata_startup_script = templatefile("${path.module}/scripts/${local.p.client_setup}", {
    storage_ips     = join(",", local.storage_ips)
    cache_dev       = "/dev/disk/by-id/google-kiseki-cache"
    client_id       = count.index + 1
    release_tag     = var.release_tag
    binary_url_base = local.binary_url_base
    profile         = local.p.label
  })
}

resource "google_compute_disk" "cache" {
  count = local.p.client_count
  name  = "kiseki-cache-${count.index}"
  type  = "pd-ssd"
  size  = local.p.client_cache_gb
  zone  = var.zone
}

# ============================================================================
# Results bucket + ctrl service account
# ============================================================================

resource "google_storage_bucket" "perf_results" {
  name          = "${var.project_id}-kiseki-perf-${local.p.label}"
  location      = var.region
  force_destroy = true

  lifecycle_rule {
    condition {
      age = 30
    }
    action {
      type = "Delete"
    }
  }

  uniform_bucket_level_access = true
}

resource "google_service_account" "ctrl" {
  account_id   = "kiseki-bench-${local.p.label}"
  display_name = "Kiseki benchmark controller (${local.p.label})"
}

resource "google_project_iam_member" "ctrl_os_login" {
  project = var.project_id
  role    = "roles/compute.osAdminLogin"
  member  = "serviceAccount:${google_service_account.ctrl.email}"
}

resource "google_project_iam_member" "ctrl_sa_user" {
  project = var.project_id
  role    = "roles/iam.serviceAccountUser"
  member  = "serviceAccount:${google_service_account.ctrl.email}"
}

resource "google_storage_bucket_iam_member" "ctrl_write" {
  bucket = google_storage_bucket.perf_results.name
  role   = "roles/storage.objectCreator"
  member = "serviceAccount:${google_service_account.ctrl.email}"
}

resource "google_storage_bucket_iam_member" "ctrl_read" {
  bucket = google_storage_bucket.perf_results.name
  role   = "roles/storage.objectViewer"
  member = "serviceAccount:${google_service_account.ctrl.email}"
}

# ============================================================================
# Benchmark controller
# ============================================================================

resource "google_compute_instance" "ctrl" {
  name         = "kiseki-ctrl"
  machine_type = "e2-standard-4"
  zone         = var.zone

  boot_disk {
    initialize_params {
      image = "rocky-linux-cloud/rocky-linux-9"
      size  = 50
      type  = "pd-balanced"
    }
  }

  network_interface {
    subnetwork = google_compute_subnetwork.sub.id
    network_ip = "10.0.0.100"
    access_config {}
  }

  metadata = {
    enable-oslogin = "TRUE"
  }

  service_account {
    email  = google_service_account.ctrl.email
    scopes = ["cloud-platform"]
  }

  metadata_startup_script = templatefile("${path.module}/scripts/setup-bench-ctrl.sh", {
    storage_ips     = join(",", local.storage_ips)
    client_ips      = join(",", local.client_ips)
    perf_bucket     = "gs://${google_storage_bucket.perf_results.name}"
    release_tag     = var.release_tag
    binary_url_base = local.binary_url_base
    profile         = local.p.label
    bench_suite     = local.p.bench_suite
  })
}

# ============================================================================
# Outputs
# ============================================================================

output "profile" {
  value = local.p.label
}

output "storage_nodes" {
  value = [for i in google_compute_instance.storage : {
    name = i.name
    ip   = i.network_interface[0].access_config[0].nat_ip
    int  = i.network_interface[0].network_ip
  }]
}

output "clients" {
  value = [for i in google_compute_instance.client : {
    name = i.name
    ip   = i.network_interface[0].access_config[0].nat_ip
    int  = i.network_interface[0].network_ip
  }]
}

output "ctrl_ip" {
  value = google_compute_instance.ctrl.network_interface[0].access_config[0].nat_ip
}

output "perf_bucket" {
  value = "gs://${google_storage_bucket.perf_results.name}"
}

output "bench_suite" {
  value = local.p.bench_suite
}

output "dashboard" {
  value = "http://${google_compute_instance.storage[0].network_interface[0].access_config[0].nat_ip}:9090/ui"
}
