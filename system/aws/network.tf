# Two zones with two networks each: a public one for the load balancer and a private one
# for everything else.

data "aws_availability_zones" "this" {
  state = "available"
  filter {
    name   = "opt-in-status"
    values = ["opt-in-not-required"]
  }
}

locals {
  zones = { for number in [0, 1] : tostring(number) => data.aws_availability_zones.this.names[number] }

  # Who may connect to whom, and on which port. Everything else is refused.
  connections = {
    "load-balancer to api" = 8000
    "api to gateway"       = 8080
    "gateway to worker"    = 11434
    "api to database"      = 5432
    "api to documents"     = 2049
    "api to aws"           = 443
    "gateway to aws"       = 443
    "worker to aws"        = 443
  }
}

resource "aws_vpc" "this" {
  cidr_block           = "10.0.0.0/16"
  enable_dns_hostnames = true
}

resource "aws_subnet" "public" {
  for_each          = local.zones
  vpc_id            = aws_vpc.this.id
  availability_zone = each.value
  cidr_block        = "10.0.${each.key}.0/24"
}

resource "aws_subnet" "private" {
  for_each          = local.zones
  vpc_id            = aws_vpc.this.id
  availability_zone = each.value
  cidr_block        = "10.0.1${each.key}.0/24"
}

resource "aws_internet_gateway" "this" {
  vpc_id = aws_vpc.this.id
}

resource "aws_route_table" "public" {
  vpc_id = aws_vpc.this.id
  route {
    cidr_block = "0.0.0.0/0"
    gateway_id = aws_internet_gateway.this.id
  }
}

resource "aws_route_table_association" "public" {
  for_each       = aws_subnet.public
  subnet_id      = each.value.id
  route_table_id = aws_route_table.public.id
}

# What the private networks can reach outside: the images, the secrets and the logs.
resource "aws_vpc_endpoint" "aws" {
  for_each            = toset(["ecr.api", "ecr.dkr", "logs", "ssm"])
  vpc_id              = aws_vpc.this.id
  service_name        = "com.amazonaws.${data.aws_region.this.region}.${each.key}"
  vpc_endpoint_type   = "Interface"
  private_dns_enabled = true
  subnet_ids          = values(aws_subnet.private)[*].id
  security_group_ids  = [aws_security_group.this["aws"].id]
}

# The registry keeps the layers of the images in S3.
resource "aws_vpc_endpoint" "s3" {
  vpc_id          = aws_vpc.this.id
  service_name    = "com.amazonaws.${data.aws_region.this.region}.s3"
  route_table_ids = [aws_vpc.this.main_route_table_id]
}

resource "aws_security_group" "this" {
  for_each    = toset(flatten([for connection in keys(local.connections) : split(" to ", connection)]))
  name        = "stratum-${each.key}"
  description = "stratum ${each.key}"
  vpc_id      = aws_vpc.this.id
}

resource "aws_vpc_security_group_egress_rule" "this" {
  for_each                     = local.connections
  security_group_id            = aws_security_group.this[split(" to ", each.key)[0]].id
  referenced_security_group_id = aws_security_group.this[split(" to ", each.key)[1]].id
  ip_protocol                  = "tcp"
  from_port                    = each.value
  to_port                      = each.value
}

resource "aws_vpc_security_group_ingress_rule" "this" {
  for_each                     = local.connections
  security_group_id            = aws_security_group.this[split(" to ", each.key)[1]].id
  referenced_security_group_id = aws_security_group.this[split(" to ", each.key)[0]].id
  ip_protocol                  = "tcp"
  from_port                    = each.value
  to_port                      = each.value
}

resource "aws_vpc_security_group_egress_rule" "s3" {
  for_each          = toset(["api", "gateway", "worker"])
  security_group_id = aws_security_group.this[each.key].id
  prefix_list_id    = aws_vpc_endpoint.s3.prefix_list_id
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
}

resource "aws_vpc_security_group_ingress_rule" "internet" {
  security_group_id = aws_security_group.this["load-balancer"].id
  cidr_ipv4         = "0.0.0.0/0"
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
}

# Lets nothing through. faults.py puts it on both networks of a zone to cut the zone off.
resource "aws_network_acl" "closed" {
  vpc_id = aws_vpc.this.id
}
