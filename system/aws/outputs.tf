output "api_url" {
  value = "https://${aws_lb.this.dns_name}"
}

output "api_key" {
  value     = random_password.this["api_key"].result
  sensitive = true
}

output "certificate" {
  value = tls_self_signed_cert.this.cert_pem
}

output "networks" {
  description = "What faults.py needs to cut one zone off and to connect it again."
  value = {
    closed  = aws_network_acl.closed.id
    open    = aws_vpc.this.default_network_acl_id
    subnets = { for number, zone in local.zones : zone => [aws_subnet.public[number].id, aws_subnet.private[number].id] }
  }
}

output "setup" {
  description = "What was measured, for the results."
  value = {
    region           = data.aws_region.this.region
    zones            = values(local.zones)
    image_tag        = var.image_tag
    workers          = var.stand_in ? "stand-ins of half a second per answer" : var.model
    worker_cpus      = local.setup.worker_cpu / 1024
    api_copies       = aws_ecs_service.api.desired_count
    api_cpus         = local.setup.api_cpu / 1024
    database_size    = var.database_size
    database_standby = var.database_standby
  }
}
