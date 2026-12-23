# DocMind on Stratum in Azure: two copies of the API behind one public address, two
# gateways, two model servers, and a managed PostgreSQL whose standby takes over.
#
# Only the API can be reached from the internet. The database has no public address.

terraform {
  required_version = ">= 1.11"
  required_providers {
    azurerm = { source = "hashicorp/azurerm", version = "5.16.0" }
    random  = { source = "hashicorp/random", version = "~> 3.7" }
  }
  backend "azurerm" {} # in the storage account that setup.sh made
}

provider "azurerm" {
  features {}
  # GitHub's identity has rights on one resource group. setup.sh did the rest.
  resource_provider_registrations = "none"
}

data "azurerm_resource_group" "this" {
  name = var.resource_group
}

data "azurerm_container_registry" "this" {
  name                = var.name
  resource_group_name = var.resource_group
}

data "azurerm_storage_account" "this" {
  name                = var.name
  resource_group_name = var.resource_group
}

data "azurerm_user_assigned_identity" "apps" {
  name                = "apps"
  resource_group_name = var.resource_group
}

resource "random_password" "database" {
  for_each = toset(["admin", "runtime", "api_key"])
  length   = 40
  special  = false
}

locals {
  registry = data.azurerm_container_registry.this.login_server
  host     = azurerm_postgresql_flexible_server.this.fqdn
  dsn = {
    for role, user in { admin = "docmind_admin", runtime = "docmind_runtime" } :
    role => "postgresql://${user}:${random_password.database[role].result}@${local.host}:5432/docmind?sslmode=require"
  }
  # The person who asks, with the key kept as a hash as DocMind expects it.
  credentials = jsonencode([{
    actor_id   = "demo"
    tenant_id  = "demo"
    key_sha256 = sha256(random_password.database["api_key"].result)
    roles      = ["reader", "ingestor", "reviewer", "admin"]
  }])
}

# Network

resource "azurerm_virtual_network" "this" {
  name                = "stratum"
  location            = var.location
  resource_group_name = var.resource_group
  address_space       = ["10.0.0.0/16"]
}

resource "azurerm_subnet" "apps" {
  name                 = "apps"
  resource_group_name  = var.resource_group
  virtual_network_name = azurerm_virtual_network.this.name
  address_prefixes     = ["10.0.0.0/24"]
  delegation {
    name = "apps"
    service_delegation {
      name    = "Microsoft.App/environments"
      actions = ["Microsoft.Network/virtualNetworks/subnets/join/action"]
    }
  }
}

resource "azurerm_subnet" "database" {
  name                 = "database"
  resource_group_name  = var.resource_group
  virtual_network_name = azurerm_virtual_network.this.name
  address_prefixes     = ["10.0.1.0/28"]
  delegation {
    name = "database"
    service_delegation {
      name    = "Microsoft.DBforPostgreSQL/flexibleServers"
      actions = ["Microsoft.Network/virtualNetworks/subnets/join/action"]
    }
  }
}

resource "azurerm_private_dns_zone" "database" {
  name                = "stratum.postgres.database.azure.com"
  resource_group_name = var.resource_group
}

resource "azurerm_private_dns_zone_virtual_network_link" "database" {
  name                = "stratum"
  private_dns_zone_id = azurerm_private_dns_zone.database.id
  virtual_network_id  = azurerm_virtual_network.this.id
}

# Database

resource "azurerm_postgresql_flexible_server" "this" {
  name                          = var.name
  location                      = var.location
  resource_group_name           = var.resource_group
  version                       = "17"
  sku_name                      = var.database_size
  storage_mb                    = 32768
  administrator_login           = "docmind_admin"
  administrator_password        = random_password.database["admin"].result
  delegated_subnet_id           = azurerm_subnet.database.id
  private_dns_zone_id           = azurerm_private_dns_zone.database.id
  public_network_access_enabled = false

  dynamic "high_availability" {
    for_each = var.database_standby == "none" ? [] : [var.database_standby]
    content {
      mode = high_availability.value
    }
  }

  lifecycle {
    # Azure picks the zones, and swaps them when the standby takes over.
    ignore_changes = [zone, high_availability[0].standby_availability_zone]
  }

  depends_on = [azurerm_private_dns_zone_virtual_network_link.database]
}

resource "azurerm_postgresql_flexible_server_configuration" "extensions" {
  name      = "azure.extensions"
  server_id = azurerm_postgresql_flexible_server.this.id
  value     = "VECTOR"
}

resource "azurerm_postgresql_flexible_server_database" "docmind" {
  name      = "docmind"
  server_id = azurerm_postgresql_flexible_server.this.id
}

# Apps

resource "azurerm_log_analytics_workspace" "this" {
  name                = "stratum"
  location            = var.location
  resource_group_name = var.resource_group
  retention_in_days   = 30
}

resource "azurerm_container_app_environment" "this" {
  name                       = "stratum"
  location                   = var.location
  resource_group_name        = var.resource_group
  infrastructure_subnet_id   = azurerm_subnet.apps.id
  zone_redundancy_enabled    = true
  logs_destination           = "log-analytics"
  log_analytics_workspace_id = azurerm_log_analytics_workspace.this.id

  workload_profile {
    name                  = "Consumption"
    workload_profile_type = "Consumption"
  }
}

# Uploaded files. Either copy of the API may read a document that the other one received.
resource "azurerm_storage_share" "documents" {
  name               = "documents"
  storage_account_id = data.azurerm_storage_account.this.id
  quota              = 5
}

resource "azurerm_container_app_environment_storage" "documents" {
  name                         = "documents"
  container_app_environment_id = azurerm_container_app_environment.this.id
  account_name                 = data.azurerm_storage_account.this.name
  access_key                   = data.azurerm_storage_account.this.primary_access_key
  share_name                   = azurerm_storage_share.documents.name
  access_mode                  = "ReadWrite"
}

locals {
  # The same settings as in ../compose.yml and ../compose.stand-in.yml.
  setup = var.stand_in ? {
    worker        = "stand-in", cpu = 0.25, memory = "0.5Gi", slots = 4, waiting = 12
    stall_seconds = 3, timeout_seconds = 30, active_queries = 16
    } : {
    worker        = "model", cpu = 2, memory = "4Gi", slots = 1, waiting = 2
    stall_seconds = 50, timeout_seconds = 170, active_queries = 4
  }

  # Everything but the API. These listen on a plain port instead of behind Azure's
  # proxy, which answers for a stopped app with a 404 of its own. The gateway would
  # take that for the caller's mistake and not ask the other worker.
  services = merge(
    {
      for number in ["0", "1"] : "worker-${number}" => {
        image = local.setup.worker, port = 11434, cpu = local.setup.cpu, memory = local.setup.memory
        env = {
          MODEL                 = var.model
          OLLAMA_CONTEXT_LENGTH = "8192"
          OLLAMA_NUM_PARALLEL   = "1"
          OLLAMA_KEEP_ALIVE     = "-1"
        }
      }
    },
    {
      for number in ["0", "1"] : "gateway-${number}" => {
        image = "gateway", port = 8080, cpu = 0.5, memory = "1Gi"
        env = {
          STRATUM_BIND_ADDRESS         = "0.0.0.0"
          STRATUM_NODE_ID              = "gateway-${number}"
          STRATUM_WORKER_0_URL         = "http://worker-0:11434"
          STRATUM_WORKER_1_URL         = "http://worker-1:11434"
          STRATUM_MAX_IN_FLIGHT        = tostring(local.setup.slots)
          STRATUM_MAX_WAITING          = tostring(local.setup.waiting)
          STRATUM_STALL_SECONDS        = tostring(local.setup.stall_seconds)
          STRATUM_EVENT_LOG_PATH       = "/data/events.redb"
          STRATUM_EVENT_LOG_MAX_EVENTS = "1000000"
        }
      }
    },
  )
}

resource "azurerm_container_app" "service" {
  for_each = local.services

  name                         = each.key
  container_app_environment_id = azurerm_container_app_environment.this.id
  resource_group_name          = var.resource_group
  revision_mode                = "Single"
  workload_profile_name        = "Consumption"

  identity {
    type         = "UserAssigned"
    identity_ids = [data.azurerm_user_assigned_identity.apps.id]
  }
  registry {
    server   = local.registry
    identity = data.azurerm_user_assigned_identity.apps.id
  }
  ingress {
    transport    = "tcp"
    target_port  = each.value.port
    exposed_port = each.value.port
    traffic_weight {
      latest_revision = true
      percentage      = 100
    }
  }
  template {
    min_replicas                     = 1
    max_replicas                     = 1
    termination_grace_period_seconds = 120
    container {
      name   = each.value.image
      image  = "${local.registry}/${each.value.image}:${var.image_tag}"
      cpu    = each.value.cpu
      memory = each.value.memory
      dynamic "env" {
        for_each = each.value.env
        content {
          name  = env.key
          value = env.value
        }
      }
      readiness_probe {
        transport = "HTTP"
        path      = each.value.image == "gateway" ? "/health" : "/"
        port      = each.value.port
      }
    }
  }
}

resource "azurerm_container_app" "api" {
  name                         = "api"
  container_app_environment_id = azurerm_container_app_environment.this.id
  resource_group_name          = var.resource_group
  revision_mode                = "Single"
  workload_profile_name        = "Consumption"

  identity {
    type         = "UserAssigned"
    identity_ids = [data.azurerm_user_assigned_identity.apps.id]
  }
  registry {
    server   = local.registry
    identity = data.azurerm_user_assigned_identity.apps.id
  }
  secret {
    name  = "database"
    value = local.dsn.runtime
  }
  secret {
    name  = "credentials"
    value = local.credentials
  }
  ingress {
    external_enabled = true
    target_port      = 8000
    traffic_weight {
      latest_revision = true
      percentage      = 100
    }
  }
  template {
    min_replicas                     = 2
    max_replicas                     = 2
    termination_grace_period_seconds = 180 # longer than one question may take
    volume {
      name         = "documents"
      storage_type = "AzureFile"
      storage_name = azurerm_container_app_environment_storage.documents.name
      # The container does not run as root.
      mount_options = "uid=10001,gid=10001,dir_mode=0700,file_mode=0600"
    }
    volume {
      name         = "secrets"
      storage_type = "Secret"
    }
    container {
      name    = "api"
      image   = "${local.registry}/docmind:${var.image_tag}"
      command = ["python", "-m", "docmind.api.server", "--host", "0.0.0.0", "--port", "8000"]
      cpu     = 1
      memory  = "2Gi"
      env {
        name        = "DOCMIND_DATABASE_URL"
        secret_name = "database"
      }
      dynamic "env" {
        for_each = {
          DOCMIND_CREDENTIALS_FILE           = "/secrets/credentials"
          DOCMIND_LLM_PROVIDER               = "gateway"
          DOCMIND_GATEWAY_URL                = "http://gateway-0:8080,http://gateway-1:8080"
          DOCMIND_GATEWAY_TOKEN              = "ia-docmind"
          DOCMIND_LLM_MODEL                  = var.model
          DOCMIND_QUERY_TIMEOUT_SECONDS      = tostring(local.setup.timeout_seconds)
          DOCMIND_MAX_ACTIVE_QUERIES         = tostring(local.setup.active_queries)
          DOCMIND_REQUESTS_PER_MINUTE        = "1000000"
          DOCMIND_REQUESTS_PER_IP_PER_MINUTE = "1000000"
          DOCMIND_USE_RERANKER               = "0"
        }
        content {
          name  = env.key
          value = env.value
        }
      }
      volume_mounts {
        name = "documents"
        path = "/data"
      }
      volume_mounts {
        name = "secrets"
        path = "/secrets"
      }
      startup_probe {
        transport               = "HTTP"
        path                    = "/health"
        port                    = 8000
        interval_seconds        = 5
        failure_count_threshold = 30
      }
      readiness_probe {
        transport = "HTTP"
        path      = "/health"
        port      = 8000
      }
    }
  }

  depends_on = [terraform_data.migrated]
}

# Creates the tables and the API's own database user, with the administrator's
# password, which the API never gets.
resource "azurerm_container_app_job" "migrate" {
  name                         = "migrate"
  location                     = var.location
  container_app_environment_id = azurerm_container_app_environment.this.id
  resource_group_name          = var.resource_group
  workload_profile_name        = "Consumption"
  replica_timeout_in_seconds   = 300
  replica_retry_limit          = 2
  manual_trigger_config {}

  identity {
    type         = "UserAssigned"
    identity_ids = [data.azurerm_user_assigned_identity.apps.id]
  }
  registry {
    server   = local.registry
    identity = data.azurerm_user_assigned_identity.apps.id
  }
  secret {
    name  = "admin"
    value = local.dsn.admin
  }
  secret {
    name  = "runtime-password"
    value = random_password.database["runtime"].result
  }
  template {
    container {
      name    = "migrate"
      image   = "${local.registry}/docmind:${var.image_tag}"
      command = ["python", "scripts/migrate_postgres.py", "--tenant", "demo"]
      cpu     = 0.5
      memory  = "1Gi"
      env {
        name        = "DOCMIND_MIGRATION_DSN"
        secret_name = "admin"
      }
      env {
        name        = "DOCMIND_DB_PASSWORD"
        secret_name = "runtime-password"
      }
      env {
        name  = "DOCMIND_HOME"
        value = "/tmp/docmind"
      }
    }
  }
}

# Runs that job for every new version, before the API of that version starts.
resource "terraform_data" "migrated" {
  triggers_replace = [azurerm_postgresql_flexible_server_database.docmind.id, var.image_tag]
  depends_on       = [azurerm_container_app_job.migrate, azurerm_postgresql_flexible_server_configuration.extensions]

  provisioner "local-exec" {
    interpreter = ["bash", "-euc"]
    environment = { JOB = "--name migrate --resource-group ${var.resource_group}" }
    command     = <<-EOT
      execution=$(az containerapp job start $JOB --query name --output tsv)
      status=Running
      while [ "$status" = Running ]; do
        sleep 5
        status=$(az containerapp job execution show $JOB --job-execution-name "$execution" \
          --query properties.status --output tsv)
      done
      echo "the tables: $status"
      [ "$status" = Succeeded ]
    EOT
  }
}
