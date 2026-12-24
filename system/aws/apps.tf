# The programs, as containers that AWS runs without a server to look after (Fargate),
# and the load balancer in front of them.

locals {
  # The same settings as in ../compose.yml and ../compose.stand-in.yml, in sizes that
  # stay within the 6 CPUs that a new account may use at a time.
  setup = var.stand_in ? {
    worker        = "stand-in", worker_cpu = 256, worker_memory = 512, api_cpu = 1024
    healthy       = "wget -qO- http://127.0.0.1:11434/api/version", slots = 4, waiting = 12
    stall_seconds = 3, timeout_seconds = 30, active_queries = 16
    } : {
    worker        = "model", worker_cpu = 2048, worker_memory = 4096, api_cpu = 512
    healthy       = "ollama ps | grep -q $MODEL", slots = 1, waiting = 2
    stall_seconds = 50, timeout_seconds = 170, active_queries = 4
  }

  # Everything but the API. One of each runs in each zone.
  parts = merge(
    {
      for zone in ["0", "1"] : "worker-${zone}" => {
        group = "worker", zone = zone, image = local.setup.worker, port = 11434
        cpu   = local.setup.worker_cpu, memory = local.setup.worker_memory
        check = ["CMD-SHELL", local.setup.healthy]
        env = {
          MODEL                 = var.model
          OLLAMA_CONTEXT_LENGTH = "8192"
          OLLAMA_NUM_PARALLEL   = "1"
          OLLAMA_KEEP_ALIVE     = "-1"
        }
      }
    },
    {
      for zone in ["0", "1"] : "gateway-${zone}" => {
        group = "gateway", zone = zone, image = "gateway", port = 8080
        cpu   = 256, memory = 512
        check = ["CMD", "/usr/local/bin/stratum-gateway", "healthcheck"]
        env = {
          STRATUM_BIND_ADDRESS         = "0.0.0.0"
          STRATUM_NODE_ID              = "gateway-${zone}"
          STRATUM_WORKER_0_URL         = "http://worker-0.${local.domain}:11434"
          STRATUM_WORKER_1_URL         = "http://worker-1.${local.domain}:11434"
          STRATUM_MAX_IN_FLIGHT        = tostring(local.setup.slots)
          STRATUM_MAX_WAITING          = tostring(local.setup.waiting)
          STRATUM_STALL_SECONDS        = tostring(local.setup.stall_seconds)
          STRATUM_EVENT_LOG_PATH       = "/data/events.redb"
          STRATUM_EVENT_LOG_MAX_EVENTS = "1000000"
        }
      }
    },
  )

  domain = "stratum.internal"
  images = data.aws_ecr_repository.this.repository_url
  logs = {
    logDriver = "awslogs"
    options = {
      awslogs-group         = aws_cloudwatch_log_group.this.name
      awslogs-region        = data.aws_region.this.region
      awslogs-stream-prefix = "stratum"
    }
  }
}

resource "aws_cloudwatch_log_group" "this" {
  name              = "stratum"
  retention_in_days = 7
}

resource "aws_ecs_cluster" "this" {
  name = "stratum"
}

# Workers and gateways. Each has a name in the private network, and the name follows it
# to the address of its next copy.

resource "aws_service_discovery_private_dns_namespace" "this" {
  name = local.domain
  vpc  = aws_vpc.this.id
}

resource "aws_service_discovery_service" "part" {
  for_each      = local.parts
  name          = each.key
  force_destroy = true
  dns_config {
    namespace_id = aws_service_discovery_private_dns_namespace.this.id
    dns_records {
      type = "A"
      ttl  = 5
    }
  }
  # The name leads only to copies that pass their health check. AWS ignores the number,
  # but without one the provider leaves the whole setting out.
  health_check_custom_config {
    failure_threshold = 1
  }
}

resource "aws_ecs_task_definition" "part" {
  for_each                 = local.parts
  family                   = "stratum-${each.key}"
  requires_compatibilities = ["FARGATE"]
  network_mode             = "awsvpc"
  cpu                      = each.value.cpu
  memory                   = each.value.memory
  execution_role_arn       = data.aws_iam_role.tasks.arn
  container_definitions = jsonencode([{
    name             = each.key
    image            = "${local.images}:${each.value.image}-${var.image_tag}"
    essential        = true
    environment      = [for name, value in each.value.env : { name = name, value = value }]
    portMappings     = [{ containerPort = each.value.port }]
    healthCheck      = { command = each.value.check, interval = 5, timeout = 5, retries = 3, startPeriod = 120 }
    stopTimeout      = 120
    logConfiguration = local.logs
  }])

  lifecycle {
    create_before_destroy = true # the old version stays until the new one runs
  }
}

resource "aws_ecs_service" "part" {
  for_each              = local.parts
  name                  = each.key
  cluster               = aws_ecs_cluster.this.id
  task_definition       = aws_ecs_task_definition.part[each.key].arn
  launch_type           = "FARGATE"
  desired_count         = 1
  wait_for_steady_state = true
  network_configuration {
    subnets         = [aws_subnet.private[each.value.zone].id]
    security_groups = [aws_security_group.this[each.value.group].id]
  }
  service_registries {
    registry_arn = aws_service_discovery_service.part[each.key].arn
  }
  deployment_circuit_breaker {
    enable   = true
    rollback = true
  }
  depends_on = [terraform_data.network]
}

# Nothing can start before it can fetch its image.
resource "terraform_data" "network" {
  depends_on = [
    aws_vpc_endpoint.aws, aws_vpc_endpoint.s3, aws_vpc_security_group_egress_rule.s3,
    aws_vpc_security_group_egress_rule.this, aws_vpc_security_group_ingress_rule.this,
  ]
}

# The API

resource "aws_ecs_task_definition" "api" {
  family                   = "stratum-api"
  requires_compatibilities = ["FARGATE"]
  network_mode             = "awsvpc"
  cpu                      = local.setup.api_cpu
  memory                   = 4096 # it takes 2 GB while it loads documents
  execution_role_arn       = data.aws_iam_role.tasks.arn
  volume {
    name = "documents"
    efs_volume_configuration {
      file_system_id     = aws_efs_file_system.documents.id
      transit_encryption = "ENABLED"
      authorization_config {
        access_point_id = aws_efs_access_point.documents.id
      }
    }
  }
  container_definitions = jsonencode([{
    name      = "api"
    image     = "${local.images}:docmind-${var.image_tag}"
    essential = true
    # DocMind reads its keys from a file, and AWS hands secrets over as variables.
    command = ["sh", "-c", "umask 077; printenv CREDENTIALS > /tmp/credentials; unset CREDENTIALS; exec python -m docmind.api.server --host 0.0.0.0 --port 8000"]
    environment = [for name, value in {
      DOCMIND_CREDENTIALS_FILE           = "/tmp/credentials"
      DOCMIND_LLM_PROVIDER               = "gateway"
      DOCMIND_GATEWAY_URL                = "http://gateway-0.${local.domain}:8080,http://gateway-1.${local.domain}:8080"
      DOCMIND_GATEWAY_TOKEN              = "ia-docmind"
      DOCMIND_LLM_MODEL                  = var.model
      DOCMIND_QUERY_TIMEOUT_SECONDS      = tostring(local.setup.timeout_seconds)
      DOCMIND_MAX_ACTIVE_QUERIES         = tostring(local.setup.active_queries)
      DOCMIND_REQUESTS_PER_MINUTE        = "1000000"
      DOCMIND_REQUESTS_PER_IP_PER_MINUTE = "1000000"
      DOCMIND_USE_RERANKER               = "0"
    } : { name = name, value = value }]
    secrets = [
      { name = "CREDENTIALS", valueFrom = aws_ssm_parameter.secret["credentials"].arn },
      { name = "DOCMIND_DATABASE_URL", valueFrom = aws_ssm_parameter.secret["runtime_dsn"].arn },
    ]
    portMappings     = [{ containerPort = 8000 }]
    mountPoints      = [{ sourceVolume = "documents", containerPath = "/data" }]
    stopTimeout      = 120
    logConfiguration = local.logs
  }])

  lifecycle {
    create_before_destroy = true # the old version stays until the new one runs
  }
}

resource "aws_ecs_service" "api" {
  name                              = "api"
  cluster                           = aws_ecs_cluster.this.id
  task_definition                   = aws_ecs_task_definition.api.arn
  launch_type                       = "FARGATE"
  desired_count                     = 2
  deployment_maximum_percent        = 150 # one new copy at a time
  health_check_grace_period_seconds = 300 # half a CPU needs a while to load the search models
  wait_for_steady_state             = true
  network_configuration {
    subnets         = values(aws_subnet.private)[*].id
    security_groups = [aws_security_group.this["api"].id]
  }
  load_balancer {
    target_group_arn = aws_lb_target_group.api.arn
    container_name   = "api"
    container_port   = 8000
  }
  deployment_circuit_breaker {
    enable   = true
    rollback = true
  }
  depends_on = [terraform_data.migrated, aws_efs_mount_target.documents, aws_lb_listener.this]
}

# The load balancer

resource "aws_lb" "this" {
  name            = "stratum"
  subnets         = values(aws_subnet.public)[*].id
  security_groups = [aws_security_group.this["load-balancer"].id]
  # Longer than one question may take, and shorter than DocMind keeps idle connections.
  # Otherwise DocMind could close one just when a question is sent over it.
  idle_timeout               = 200
  drop_invalid_header_fields = true
  depends_on                 = [aws_internet_gateway.this]
}

resource "aws_lb_target_group" "api" {
  name                          = "stratum-api"
  vpc_id                        = aws_vpc.this.id
  target_type                   = "ip"
  protocol                      = "HTTP"
  port                          = 8000
  load_balancing_algorithm_type = "least_outstanding_requests"
  deregistration_delay          = 180 # a copy that leaves may finish its answers
  health_check {
    path                = "/health"
    interval            = 5
    timeout             = 4
    healthy_threshold   = 2
    unhealthy_threshold = 2
  }
}

resource "aws_lb_listener" "this" {
  load_balancer_arn = aws_lb.this.arn
  protocol          = "HTTPS"
  port              = 443
  ssl_policy        = "ELBSecurityPolicy-TLS13-1-2-2021-06"
  certificate_arn   = aws_acm_certificate.this.arn
  default_action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.api.arn
  }
}

# A certificate that every browser accepts needs a domain name. This one is made here,
# and whoever asks gets a copy to compare with.
resource "tls_private_key" "this" {
  algorithm   = "ECDSA"
  ecdsa_curve = "P256"
}

resource "tls_self_signed_cert" "this" {
  private_key_pem = tls_private_key.this.private_key_pem
  dns_names       = [aws_lb.this.dns_name]
  subject {
    common_name = "stratum"
  }
  validity_period_hours = 720
  allowed_uses          = ["digital_signature", "server_auth"]
  set_subject_key_id    = true
  set_authority_key_id  = true
}

resource "aws_acm_certificate" "this" {
  private_key      = tls_private_key.this.private_key_pem
  certificate_body = tls_self_signed_cert.this.cert_pem
}

# Creates the tables and the API's own database user, with the administrator's password,
# which the API never gets.
resource "aws_ecs_task_definition" "migrate" {
  family                   = "stratum-migrate"
  requires_compatibilities = ["FARGATE"]
  network_mode             = "awsvpc"
  cpu                      = 256
  memory                   = 1024
  execution_role_arn       = data.aws_iam_role.tasks.arn
  container_definitions = jsonencode([{
    name        = "migrate"
    image       = "${local.images}:docmind-${var.image_tag}"
    essential   = true
    command     = ["python", "scripts/migrate_postgres.py", "--tenant", "demo"]
    environment = [{ name = "DOCMIND_HOME", value = "/tmp/docmind" }]
    secrets = [
      { name = "DOCMIND_MIGRATION_DSN", valueFrom = aws_ssm_parameter.secret["admin_dsn"].arn },
      { name = "DOCMIND_DB_PASSWORD", valueFrom = aws_ssm_parameter.secret["runtime_password"].arn },
    ]
    logConfiguration = local.logs
  }])
}

# Runs that for every new version, before the API of that version starts.
resource "terraform_data" "migrated" {
  triggers_replace = [aws_db_instance.this.resource_id, var.image_tag]
  depends_on       = [terraform_data.network]

  provisioner "local-exec" {
    interpreter = ["bash", "-euc"]
    environment = {
      AWS_REGION = data.aws_region.this.region
      CLUSTER    = aws_ecs_cluster.this.name
      TASK       = aws_ecs_task_definition.migrate.arn
      NETWORK = jsonencode({ awsvpcConfiguration = {
        subnets        = values(aws_subnet.private)[*].id
        securityGroups = [aws_security_group.this["api"].id]
      } })
    }
    command = <<-EOT
      started=$(aws ecs run-task --cluster "$CLUSTER" --task-definition "$TASK" \
        --launch-type FARGATE --network-configuration "$NETWORK" --query 'tasks[0].taskArn' --output text)
      aws ecs wait tasks-stopped --cluster "$CLUSTER" --tasks "$started"
      code=$(aws ecs describe-tasks --cluster "$CLUSTER" --tasks "$started" \
        --query 'tasks[0].containers[0].exitCode' --output text)
      echo "creating the tables ended with exit code $code"
      [ "$code" = 0 ]
    EOT
  }
}
