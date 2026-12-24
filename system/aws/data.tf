# The database, and the files that people uploaded.

resource "aws_db_subnet_group" "this" {
  name       = "stratum"
  subnet_ids = values(aws_subnet.private)[*].id
}

resource "aws_db_instance" "this" {
  identifier             = "stratum"
  engine                 = "postgres"
  engine_version         = "17"
  instance_class         = var.database_size
  allocated_storage      = 20
  storage_type           = "gp3"
  storage_encrypted      = true
  multi_az               = var.database_standby
  db_name                = "docmind"
  username               = "docmind_admin"
  password               = random_password.this["admin"].result
  db_subnet_group_name   = aws_db_subnet_group.this.name
  vpc_security_group_ids = [aws_security_group.this["database"].id]
  publicly_accessible    = false

  # It lives for one test and holds nothing that is not in the repository.
  backup_retention_period = 0
  skip_final_snapshot     = true
  apply_immediately       = true
}

# Either copy of the API may be asked for a document that the other one received.
resource "aws_efs_file_system" "documents" {
  encrypted = true
}

resource "aws_efs_mount_target" "documents" {
  for_each        = aws_subnet.private
  file_system_id  = aws_efs_file_system.documents.id
  subnet_id       = each.value.id
  security_groups = [aws_security_group.this["documents"].id]
}

resource "aws_efs_access_point" "documents" {
  file_system_id = aws_efs_file_system.documents.id
  posix_user { # as in DocMind's image
    uid = 10001
    gid = 10001
  }
  root_directory {
    path = "/docmind"
    creation_info {
      owner_uid   = 10001
      owner_gid   = 10001
      permissions = "0700"
    }
  }
}
