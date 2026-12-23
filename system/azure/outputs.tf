output "api_url" {
  value = "https://${azurerm_container_app.api.ingress[0].fqdn}"
}

output "api_key" {
  value     = random_password.database["api_key"].result
  sensitive = true
}

output "database" {
  value = azurerm_postgresql_flexible_server.this.name
}

output "setup" {
  description = "What was measured, for the results."
  value = {
    location         = var.location
    image_tag        = var.image_tag
    workers          = var.stand_in ? "stand-ins of half a second per answer" : var.model
    worker_cpus      = local.setup.cpu
    api_copies       = azurerm_container_app.api.template[0].max_replicas
    api_cpus         = azurerm_container_app.api.template[0].container[0].cpu
    database_size    = var.database_size
    database_standby = var.database_standby
  }
}
