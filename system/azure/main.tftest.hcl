# Checks the configuration without an Azure account: terraform test

mock_provider "azurerm" {
  mock_data "azurerm_container_registry" {
    defaults = { login_server = "example.azurecr.io" }
  }
  mock_data "azurerm_user_assigned_identity" {
    defaults = {
      id = "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/example/providers/Microsoft.ManagedIdentity/userAssignedIdentities/apps"
    }
  }
  mock_data "azurerm_storage_account" {
    defaults = {
      id = "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/example/providers/Microsoft.Storage/storageAccounts/example"
    }
  }
}

variables {
  location  = "centralindia"
  name      = "example"
  image_tag = "abc"
}

run "only_the_api_is_public" {
  command = plan

  assert {
    condition     = !anytrue([for app in azurerm_container_app.service : app.ingress[0].external_enabled])
    error_message = "A worker or gateway can be reached from the internet."
  }
  assert {
    condition     = !azurerm_postgresql_flexible_server.this.public_network_access_enabled
    error_message = "The database can be reached from the internet."
  }
}

run "every_part_has_a_second_copy" {
  command = plan

  assert {
    condition     = azurerm_container_app.api.template[0].min_replicas == 2
    error_message = "The API has one copy."
  }
  assert {
    condition     = one(azurerm_postgresql_flexible_server.this.high_availability).mode == "ZoneRedundant"
    error_message = "The database has no standby in another zone."
  }
}

run "stand_ins_and_no_standby" {
  command = plan
  variables {
    stand_in         = true
    database_standby = "none"
  }

  assert {
    condition     = azurerm_container_app.service["worker-0"].template[0].container[0].image == "example.azurecr.io/stand-in:abc"
    error_message = "The worker is not the stand-in."
  }
}
