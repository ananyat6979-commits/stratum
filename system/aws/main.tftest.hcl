# Checks the configuration without an AWS account: terraform test

mock_provider "aws" {
  mock_data "aws_availability_zones" {
    defaults = { names = ["example-1a", "example-1b", "example-1c"] }
  }
  mock_data "aws_iam_role" {
    defaults = { arn = "arn:aws:iam::000000000000:role/stratum-tasks" }
  }
  mock_data "aws_ecr_repository" {
    defaults = { repository_url = "000000000000.dkr.ecr.example-1.amazonaws.com/stratum" }
  }
}

variables {
  image_tag = "abc"
}

run "only_the_load_balancer_is_public" {
  command = plan

  assert {
    condition     = [for rule in [aws_vpc_security_group_ingress_rule.internet] : rule.from_port] == [443]
    error_message = "More than HTTPS can be reached from the internet."
  }
  assert {
    condition     = length([for connection in keys(local.connections) : connection if endswith(connection, " to load-balancer")]) == 0
    error_message = "Something inside may call the load balancer."
  }
  assert {
    condition     = !aws_db_instance.this.publicly_accessible
    error_message = "The database can be reached from the internet."
  }
}

run "every_part_has_a_copy_in_each_zone" {
  command = plan

  assert {
    condition     = length(distinct(values(aws_subnet.private)[*].availability_zone)) == 2
    error_message = "Both private networks are in one zone."
  }
  assert {
    condition     = aws_ecs_service.api.desired_count == 2
    error_message = "The API has one copy."
  }
  assert {
    condition     = aws_db_instance.this.multi_az
    error_message = "The database has no standby."
  }
}

run "a_new_account_has_enough_cpus" {
  command = plan

  assert {
    condition = (
      sum([for part in aws_ecs_task_definition.part : tonumber(part.cpu)])
      + 2 * tonumber(aws_ecs_task_definition.api.cpu)
    ) <= 6 * 1024
    error_message = "With a real model, everything together needs more than 6 CPUs."
  }
}

run "also_during_an_update_with_stand_ins" {
  command = plan
  variables {
    stand_in = true
  }

  # During an update there are two of every worker and gateway, a third copy of the API
  # and the job that creates the tables.
  assert {
    condition = (
      2 * sum([for part in aws_ecs_task_definition.part : tonumber(part.cpu)])
      + 3 * tonumber(aws_ecs_task_definition.api.cpu) + tonumber(aws_ecs_task_definition.migrate.cpu)
    ) <= 6 * 1024
    error_message = "An update needs more than 6 CPUs at a time."
  }
}
