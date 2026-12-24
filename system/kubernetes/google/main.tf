# Three machines, each in another zone, which is a data centre of its own, and Kubernetes
# on them, run by Google. setup.sh makes the accounts and the records that this uses.
terraform {
  required_version = ">= 1.10"
  backend "gcs" { prefix = "system" }
  required_providers {
    google = {
      source  = "hashicorp/google"
      version = "~> 7.0"
    }
  }
}

variable "project" { type = string }

variable "region" { type = string }

provider "google" {
  project = var.project
  region  = var.region
}

resource "google_compute_network" "main" {
  name                    = "stratum"
  auto_create_subnetworks = false
}

resource "google_compute_subnetwork" "machines" {
  name                     = "stratum"
  network                  = google_compute_network.main.id
  ip_cidr_range            = "10.0.0.0/20"
  private_ip_google_access = true # also leads to our images
}

# No machine has a public address. They fetch the images of the database through this.
resource "google_compute_router" "main" {
  name    = "stratum"
  network = google_compute_network.main.id
}

resource "google_compute_router_nat" "main" {
  name                               = "stratum"
  router                             = google_compute_router.main.name
  nat_ip_allocate_option             = "AUTO_ONLY"
  source_subnetwork_ip_ranges_to_nat = "ALL_SUBNETWORKS_ALL_IP_RANGES"
}

# The public address, kept when the load balancer changes
resource "google_compute_global_address" "main" { name = "stratum" }

output "address" { value = google_compute_global_address.main.address }

data "google_compute_zones" "all" {}

resource "google_container_cluster" "main" {
  name                = "stratum"
  location            = var.region # Kubernetes itself runs in three zones too
  node_locations      = slice(data.google_compute_zones.all.names, 0, 3)
  network             = google_compute_network.main.id
  subnetwork          = google_compute_subnetwork.machines.id
  datapath_provider   = "ADVANCED_DATAPATH" # enforces the network policies
  deletion_protection = false

  ip_allocation_policy {}
  gateway_api_config { channel = "CHANNEL_STANDARD" }
  private_cluster_config { enable_private_nodes = true }
  release_channel { channel = "REGULAR" }

  addons_config {
    gcp_filestore_csi_driver_config { enabled = true }
  }

  node_pool {
    name       = "main"
    node_count = 1 # in each zone

    node_config {
      machine_type    = "e2-standard-2"
      disk_size_gb    = 50
      service_account = "stratum-machines@${var.project}.iam.gserviceaccount.com"
      oauth_scopes    = ["https://www.googleapis.com/auth/cloud-platform"]
    }
  }

  depends_on = [google_compute_router_nat.main]
}
