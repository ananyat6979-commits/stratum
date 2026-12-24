# DocMind on Stratum in AWS. Every part has two copies, each in another zone, which is a
# data centre of its own, and the managed PostgreSQL has a standby that takes over.
#
# Only the load balancer can be reached from the internet. The programs and the database
# are in a network that has no way to the internet, in or out.

terraform {
  required_version = ">= 1.11"
  required_providers {
    aws    = { source = "hashicorp/aws", version = "6.75.0" }
    random = { source = "hashicorp/random", version = "~> 3.9" }
    tls    = { source = "hashicorp/tls", version = "~> 4.4" }
  }
  backend "s3" { # in the bucket that setup.sh made
    key          = "stratum"
    use_lockfile = true
  }
}

provider "aws" {
  default_tags {
    tags = { Project = "stratum" }
  }
}

data "aws_region" "this" {}

data "aws_ecr_repository" "this" {
  name = "stratum"
}

# Fetches the images and the secrets and writes the logs. The programs themselves have
# no rights in AWS at all.
data "aws_iam_role" "tasks" {
  name = "stratum-tasks"
}

resource "random_password" "this" {
  for_each = toset(["admin", "runtime", "api_key"])
  length   = 40
  special  = false
}

locals {
  dsn = {
    for role, user in { admin = "docmind_admin", runtime = "docmind_runtime" } :
    role => "postgresql://${user}:${random_password.this[role].result}@${aws_db_instance.this.address}:5432/docmind?sslmode=require"
  }
  secrets = {
    admin_dsn        = local.dsn.admin
    runtime_dsn      = local.dsn.runtime
    runtime_password = random_password.this["runtime"].result
    # The person who asks, with the key kept as a hash as DocMind expects it.
    credentials = jsonencode([{
      actor_id   = "demo"
      tenant_id  = "demo"
      key_sha256 = sha256(random_password.this["api_key"].result)
      roles      = ["reader", "ingestor", "reviewer", "admin"]
    }])
  }
}

resource "aws_ssm_parameter" "secret" {
  for_each = toset(["admin_dsn", "runtime_dsn", "runtime_password", "credentials"])
  name     = "/stratum/${each.key}"
  type     = "SecureString"
  value    = local.secrets[each.key]
}
