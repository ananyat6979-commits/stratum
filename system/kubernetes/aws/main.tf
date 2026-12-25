# Three machines, each in another zone, which is a data centre of its own, and Kubernetes
# on them, run by AWS. setup.sh makes the roles and the records that this uses.
#
# The load balancer and the shared drive are made here too, not by Kubernetes. Terraform
# could not delete what it does not know.
terraform {
  required_version = ">= 1.11"
  required_providers {
    aws = { source = "hashicorp/aws", version = "6.75.0" }
    tls = { source = "hashicorp/tls", version = "~> 4.4" }
  }
  backend "s3" { # in the bucket that setup.sh made
    key          = "kubernetes"
    use_lockfile = true
  }
}

provider "aws" {
  default_tags {
    tags = { Project = "stratum" }
  }
}

locals {
  machine = "m7i-flex.large" # 2 CPUs and 8 GB, the largest that the free plan has
  zones   = { for number, name in slice(sort(data.aws_ec2_instance_type_offerings.machine.locations), 0, 3) : name => number }
}

data "aws_ec2_instance_type_offerings" "machine" {
  location_type = "availability-zone"
  filter {
    name   = "instance-type"
    values = [local.machine]
  }
}

data "aws_iam_role" "of" {
  for_each = toset(["kubernetes", "machines", "drives"])
  name     = "stratum-${each.key}"
}

data "aws_region" "this" {}

# The network. No machine has a public address. They fetch the images of the database
# through one way out, and our own images through a free one inside AWS.

resource "aws_vpc" "main" {
  cidr_block           = "10.0.0.0/16"
  enable_dns_hostnames = true # the shared drive is found by its name
}

resource "aws_subnet" "public" {
  for_each          = local.zones
  vpc_id            = aws_vpc.main.id
  availability_zone = each.key
  cidr_block        = "10.0.${each.value}.0/24"
}

resource "aws_subnet" "machines" {
  for_each          = local.zones
  vpc_id            = aws_vpc.main.id
  availability_zone = each.key
  cidr_block        = "10.0.${16 * (each.value + 1)}.0/20"
}

resource "aws_internet_gateway" "main" {
  vpc_id = aws_vpc.main.id
}

resource "aws_eip" "way_out" {
  domain     = "vpc"
  depends_on = [aws_internet_gateway.main]
}

resource "aws_nat_gateway" "way_out" {
  allocation_id = aws_eip.way_out.id
  subnet_id     = values(aws_subnet.public)[0].id
}

resource "aws_vpc_endpoint" "images" {
  vpc_id          = aws_vpc.main.id
  service_name    = "com.amazonaws.${data.aws_region.this.region}.s3"
  route_table_ids = [aws_route_table.machines.id]
}

resource "aws_route_table" "public" {
  vpc_id = aws_vpc.main.id
  route {
    cidr_block = "0.0.0.0/0"
    gateway_id = aws_internet_gateway.main.id
  }
}

resource "aws_route_table" "machines" {
  vpc_id = aws_vpc.main.id
  route {
    cidr_block     = "0.0.0.0/0"
    nat_gateway_id = aws_nat_gateway.way_out.id
  }
}

resource "aws_route_table_association" "public" {
  for_each       = aws_subnet.public
  subnet_id      = each.value.id
  route_table_id = aws_route_table.public.id
}

resource "aws_route_table_association" "machines" {
  for_each       = aws_subnet.machines
  subnet_id      = each.value.id
  route_table_id = aws_route_table.machines.id
}

# Kubernetes and the machines

resource "aws_eks_cluster" "main" {
  name                          = "stratum"
  version                       = "1.36" # as in ../kind/cluster.yaml
  role_arn                      = data.aws_iam_role.of["kubernetes"].arn
  bootstrap_self_managed_addons = false # they are below, with their settings
  access_config {
    authentication_mode = "API"
  }
  vpc_config {
    subnet_ids              = values(aws_subnet.machines)[*].id
    endpoint_private_access = true
  }
}

# What every machine needs before it can run anything
resource "aws_eks_addon" "network" {
  for_each = {
    vpc-cni                = jsonencode({ enableNetworkPolicy = "true" }) # see ../base/access.yaml
    kube-proxy             = null
    eks-pod-identity-agent = null
  }
  cluster_name         = aws_eks_cluster.main.name
  addon_name           = each.key
  configuration_values = each.value
}

resource "aws_eks_node_group" "main" {
  cluster_name    = aws_eks_cluster.main.name
  node_group_name = "main"
  node_role_arn   = data.aws_iam_role.of["machines"].arn
  subnet_ids      = values(aws_subnet.machines)[*].id
  ami_type        = "AL2023_x86_64_STANDARD"
  instance_types  = [local.machine]
  disk_size       = 50
  scaling_config {
    desired_size = 3
    min_size     = 3
    max_size     = 3
  }
  depends_on = [aws_eks_addon.network, aws_route_table_association.machines]
}

# Names for the parts, drives for the database (ebs) and the shared one (efs)
resource "aws_eks_addon" "other" {
  for_each     = toset(["coredns", "aws-ebs-csi-driver", "aws-efs-csi-driver"])
  cluster_name = aws_eks_node_group.main.cluster_name
  addon_name   = each.key
  dynamic "pod_identity_association" { # only this one may make drives
    for_each = each.key == "aws-ebs-csi-driver" ? ["ebs-csi-controller-sa"] : []
    content {
      service_account = pod_identity_association.value
      role_arn        = data.aws_iam_role.of["drives"].arn
    }
  }
}

# The drive for uploaded files

resource "aws_efs_file_system" "uploads" {
  encrypted = true
}

resource "aws_efs_mount_target" "uploads" {
  for_each        = aws_subnet.machines
  file_system_id  = aws_efs_file_system.uploads.id
  subnet_id       = each.value.id
  security_groups = [aws_security_group.of["uploads"].id]
}

resource "aws_efs_access_point" "uploads" {
  file_system_id = aws_efs_file_system.uploads.id
  posix_user { # as in ../base/api.yaml
    uid = 10001
    gid = 10001
  }
  root_directory {
    path = "/uploads"
    creation_info {
      owner_uid   = 10001
      owner_gid   = 10001
      permissions = "0700"
    }
  }
}

output "uploads" {
  description = "The drive as Kubernetes has to know it."
  value = yamlencode({
    apiVersion = "v1"
    kind       = "PersistentVolume"
    metadata   = { name = "uploads" }
    spec = {
      storageClassName              = "uploads"
      accessModes                   = ["ReadWriteMany"]
      capacity                      = { storage = "1Gi" }
      persistentVolumeReclaimPolicy = "Retain"
      csi = {
        driver       = "efs.csi.aws.com"
        volumeHandle = "${aws_efs_file_system.uploads.id}::${aws_efs_access_point.uploads.id}"
      }
    }
  })
}

# The load balancer. It sends questions to the machines with a ready copy of the API.
# Kubernetes tells it on a second port which ones have one, see kustomization.yaml.

resource "aws_lb" "api" {
  name            = "stratum"
  subnets         = values(aws_subnet.public)[*].id
  security_groups = [aws_security_group.of["load-balancer"].id]
  # Longer than any question may take, and shorter than DocMind keeps idle connections.
  # Otherwise DocMind could close one just when a question is sent over it.
  idle_timeout               = 200
  drop_invalid_header_fields = true
  depends_on                 = [aws_internet_gateway.main]
}

resource "aws_lb_target_group" "api" {
  name                 = "stratum"
  vpc_id               = aws_vpc.main.id
  protocol             = "HTTP"
  port                 = 30080
  deregistration_delay = 200
  health_check {
    port                = 30081
    path                = "/healthz"
    interval            = 5
    timeout             = 2
    healthy_threshold   = 2
    unhealthy_threshold = 2
  }
}

resource "aws_autoscaling_attachment" "api" {
  autoscaling_group_name = aws_eks_node_group.main.resources[0].autoscaling_groups[0].name
  lb_target_group_arn    = aws_lb_target_group.api.arn
}

resource "aws_lb_listener" "api" {
  load_balancer_arn = aws_lb.api.arn
  protocol          = "HTTPS"
  port              = 443
  ssl_policy        = "ELBSecurityPolicy-TLS13-1-2-2021-06"
  certificate_arn   = aws_acm_certificate.api.arn
  default_action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.api.arn
  }
}

# A certificate that every browser accepts needs a domain name. This one is made here,
# and whoever asks gets a copy to compare with.
resource "tls_private_key" "api" {
  algorithm   = "ECDSA"
  ecdsa_curve = "P256"
}

resource "tls_self_signed_cert" "api" {
  private_key_pem = tls_private_key.api.private_key_pem
  dns_names       = [aws_lb.api.dns_name]
  subject {
    common_name = "stratum"
  }
  validity_period_hours = 168
  allowed_uses          = ["digital_signature", "server_auth"]
  set_subject_key_id    = true
  set_authority_key_id  = true
}

resource "aws_acm_certificate" "api" {
  private_key      = tls_private_key.api.private_key_pem
  certificate_body = tls_self_signed_cert.api.cert_pem
}

output "address" { value = "https://${aws_lb.api.dns_name}" }

output "certificate" { value = tls_self_signed_cert.api.cert_pem }

# Who may connect to whom outside of Kubernetes. Only the load balancer can be reached from
# the internet.

resource "aws_security_group" "of" {
  for_each    = toset(["load-balancer", "uploads"])
  name        = "stratum-${each.key}"
  description = "stratum ${each.key}"
  vpc_id      = aws_vpc.main.id
}

locals {
  machines = aws_eks_cluster.main.vpc_config[0].cluster_security_group_id
}

resource "aws_vpc_security_group_ingress_rule" "internet" {
  security_group_id = aws_security_group.of["load-balancer"].id
  cidr_ipv4         = "0.0.0.0/0"
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
}

resource "aws_vpc_security_group_egress_rule" "to_machines" {
  security_group_id            = aws_security_group.of["load-balancer"].id
  referenced_security_group_id = local.machines
  ip_protocol                  = "tcp"
  from_port                    = 30080
  to_port                      = 30081
}

resource "aws_vpc_security_group_ingress_rule" "from_load_balancer" {
  security_group_id            = local.machines
  referenced_security_group_id = aws_security_group.of["load-balancer"].id
  ip_protocol                  = "tcp"
  from_port                    = 30080
  to_port                      = 30081
}

resource "aws_vpc_security_group_ingress_rule" "uploads" {
  security_group_id            = aws_security_group.of["uploads"].id
  referenced_security_group_id = local.machines
  ip_protocol                  = "tcp"
  from_port                    = 2049
  to_port                      = 2049
}
