# ── the continuous copy of the database (Litestream on the server) ─────────

data "aws_caller_identity" "me" {}

locals {
  lock_mode     = local.live ? "COMPLIANCE" : "GOVERNANCE"
  copies_locked = coalesce(var.copies_locked_days, local.live ? 30 : 1)
  ledger_locked = coalesce(var.ledger_locked_days, local.live ? 400 : 1)
  # Refused to everyone but the deploy role, whatever their own rights: an administrator has to take that role, by name.
  forgetting = ["s3:DeleteObject", "s3:DeleteObjectVersion", "s3:BypassGovernanceRetention", "s3:PutObjectRetention", "s3:PutBucketObjectLockConfiguration", "s3:PutBucketVersioning", "s3:PutLifecycleConfiguration", "s3:PutBucketPolicy", "s3:DeleteBucketPolicy", "s3:DeleteBucket"]
}

resource "aws_s3_bucket" "backups" {
  bucket              = "${local.build}-backups"
  force_destroy       = !local.live
  object_lock_enabled = true
}

# A copy can't be deleted or overwritten in place until its days are up. On a live server that holds for everyone (compliance
# mode). In a rehearsal the deploy role can still lift it, or the bucket could not be deleted the same day (governance mode).
# After that the lifecycle below removes it.
resource "aws_s3_bucket_object_lock_configuration" "backups" {
  bucket = aws_s3_bucket.backups.id
  rule {
    default_retention {
      mode = local.lock_mode
      days = local.copies_locked
    }
  }
  depends_on = [aws_s3_bucket_versioning.all]
}

resource "aws_s3_bucket_server_side_encryption_configuration" "backups" {
  bucket = aws_s3_bucket.backups.id
  rule {
    bucket_key_enabled = true
    apply_server_side_encryption_by_default {
      sse_algorithm     = "aws:kms"
      kms_master_key_id = aws_kms_key.main.arn
    }
  }
}

resource "aws_s3_bucket_lifecycle_configuration" "backups" {
  bucket = aws_s3_bucket.backups.id
  # Going back to a minute 30 days ago needs the daily snapshot from before it, so a file lives 31 days. A version that was
  # overwritten or deleted lives 7 more: that is the time to notice a server that started writing rubbish.
  rule {
    id     = "database-30-days"
    status = "Enabled"
    filter { prefix = "db/" }
    expiration { days = 31 }
    noncurrent_version_expiration { noncurrent_days = 7 }
    abort_incomplete_multipart_upload { days_after_initiation = 1 }
  }
  rule {
    id     = "staff-sessions-400-days"
    status = "Enabled"
    filter { prefix = "sessions/" }
    expiration { days = 400 }
    noncurrent_version_expiration { noncurrent_days = 7 }
  }
  rule {
    id     = "exports-30-days"
    status = "Enabled"
    filter { prefix = "export/" }
    expiration { days = 30 }
    noncurrent_version_expiration { noncurrent_days = 1 }
    abort_incomplete_multipart_upload { days_after_initiation = 1 }
  }
  depends_on = [aws_s3_bucket_versioning.all]
}

resource "aws_s3_bucket_policy" "backups" {
  bucket = aws_s3_bucket.backups.id
  policy = jsonencode({ Version = "2012-10-17", Statement = [
    { Sid = "TlsOnly", Effect = "Deny", Principal = "*", Action = "s3:*", Resource = [aws_s3_bucket.backups.arn, "${aws_s3_bucket.backups.arn}/*"], Condition = { Bool = { "aws:SecureTransport" = "false" } } },
    { Sid = "OnlyDeployMayForget", Effect = "Deny", Principal = "*", Action = local.forgetting, Resource = [aws_s3_bucket.backups.arn, "${aws_s3_bucket.backups.arn}/*"], Condition = { ArnNotEquals = { "aws:PrincipalArn" = var.deploy_role_arn } } },
  ] })
  depends_on = [aws_s3_bucket_public_access_block.all, aws_s3_bucket_lifecycle_configuration.backups, aws_s3_bucket_object_lock_configuration.backups]
  lifecycle {
    precondition {
      condition     = strcontains(data.aws_caller_identity.me.arn, ":assumed-role/${reverse(split("/", var.deploy_role_arn))[0]}/")
      error_message = "Run this as the deploy role: once this policy is in place nobody else can change the bucket."
    }
  }
}

# Counts writes to the copy, which is how watch.tf knows it stopped. It is S3's own count, so a server that is wrong about
# itself can't hide it.
resource "aws_s3_bucket_metric" "copies" {
  bucket = aws_s3_bucket.backups.id
  name   = "database-copies"
  filter { prefix = "db/" }
}

# ── the ledger's signed checkpoints, in a bucket of their own ──────────────
# Compliance mode: until its days are up nobody can delete one. Not the deploy role, not root, not AWS. They hold signatures and
# hashes, no customer content. A rehearsal's bucket therefore goes the next day: stack.py delete ... --finish.

resource "aws_s3_bucket" "ledger" {
  bucket              = "${local.build}-ledger"
  object_lock_enabled = true
}

resource "aws_s3_bucket_object_lock_configuration" "ledger" {
  bucket = aws_s3_bucket.ledger.id
  rule {
    default_retention {
      mode = "COMPLIANCE"
      days = local.ledger_locked
    }
  }
  depends_on = [aws_s3_bucket_versioning.all]
}

resource "aws_s3_bucket_server_side_encryption_configuration" "ledger" {
  bucket = aws_s3_bucket.ledger.id
  rule {
    bucket_key_enabled = true
    apply_server_side_encryption_by_default {
      sse_algorithm     = "aws:kms"
      kms_master_key_id = aws_kms_key.main.arn
    }
  }
}

resource "aws_s3_bucket_lifecycle_configuration" "ledger" {
  bucket = aws_s3_bucket.ledger.id
  rule {
    id     = "after-the-lock"
    status = "Enabled"
    filter {}
    expiration { days = local.ledger_locked + 1 }
    noncurrent_version_expiration { noncurrent_days = 1 }
  }
  depends_on = [aws_s3_bucket_versioning.all]
}

resource "aws_s3_bucket_policy" "ledger" {
  bucket = aws_s3_bucket.ledger.id
  policy = jsonencode({ Version = "2012-10-17", Statement = [
    { Sid = "TlsOnly", Effect = "Deny", Principal = "*", Action = "s3:*", Resource = [aws_s3_bucket.ledger.arn, "${aws_s3_bucket.ledger.arn}/*"], Condition = { Bool = { "aws:SecureTransport" = "false" } } },
    { Sid = "OnlyDeployMayForget", Effect = "Deny", Principal = "*", Action = local.forgetting, Resource = [aws_s3_bucket.ledger.arn, "${aws_s3_bucket.ledger.arn}/*"], Condition = { ArnNotEquals = { "aws:PrincipalArn" = var.deploy_role_arn } } },
  ] })
  depends_on = [aws_s3_bucket_public_access_block.all, aws_s3_bucket_lifecycle_configuration.ledger, aws_s3_bucket_object_lock_configuration.ledger]
}

# ── the daily copy of the whole server (AWS Backup) ────────────────────────

resource "aws_backup_vault" "daily" {
  name          = local.build
  kms_key_arn   = aws_kms_key.main.arn
  force_destroy = !local.live
}

# Compliance mode. For three days after it is made, the shortest AWS allows, the lock can still be taken off, and that is how a
# rehearsal is deleted. After that nobody can remove it or delete a copy before its 7 days, AWS included.
resource "aws_backup_vault_lock_configuration" "daily" {
  backup_vault_name   = aws_backup_vault.daily.name
  min_retention_days  = 7
  max_retention_days  = 35 # room for the 30-day final copy when an agreement ends
  changeable_for_days = 3
}

resource "aws_backup_vault_policy" "daily" {
  backup_vault_name = aws_backup_vault.daily.name
  policy = jsonencode({ Version = "2012-10-17", Statement = [
    { Sid = "OnlyDeployMayForget", Effect = "Deny", Principal = "*", Action = ["backup:DeleteRecoveryPoint", "backup:UpdateRecoveryPointLifecycle", "backup:DeleteBackupVault", "backup:PutBackupVaultAccessPolicy", "backup:DeleteBackupVaultAccessPolicy", "backup:PutBackupVaultLockConfiguration", "backup:DeleteBackupVaultLockConfiguration"], Resource = "*", Condition = { ArnNotEquals = { "aws:PrincipalArn" = var.deploy_role_arn } } },
  ] })
}

resource "aws_iam_role" "backup" {
  permissions_boundary = local.bounds
  name                 = "${local.svc}-backup"
  assume_role_policy   = jsonencode({ Version = "2012-10-17", Statement = [{ Effect = "Allow", Principal = { Service = "backup.amazonaws.com" }, Action = "sts:AssumeRole", Condition = local.in_acct }] })
}

resource "aws_iam_role_policy_attachment" "backup" {
  role       = aws_iam_role.backup.name
  policy_arn = "arn:aws:iam::aws:policy/service-role/AWSBackupServiceRolePolicyForBackup"
}

resource "aws_backup_plan" "daily" {
  name = var.name
  rule {
    rule_name                = "daily-kept-7-days"
    target_vault_name        = aws_backup_vault.daily.name
    # Every 4 hours. The database is copied by the second, but workers, published apps and an app's own files are
    # files, and a restore brings those back only from here (measured 2026-12-25). Each copy stores what changed.
    schedule                 = "cron(0 0/4 * * ? *)"
    start_window             = 60
    completion_window        = 180
    enable_continuous_backup = false
    lifecycle { delete_after = 7 }
  }
}

resource "aws_backup_selection" "daily" {
  name         = var.name
  plan_id      = aws_backup_plan.daily.id
  iam_role_arn = aws_iam_role.backup.arn
  resources    = [aws_instance.server.arn]
}

# ── a second copy the customer owns, off unless asked for ──────────────────

resource "aws_iam_role" "customer_copy" {
  count                = var.customer_copy == null ? 0 : 1
  permissions_boundary = local.bounds
  name                 = "${local.svc}-customer-copy"
  assume_role_policy   = jsonencode({ Version = "2012-10-17", Statement = [{ Effect = "Allow", Principal = { Service = "s3.amazonaws.com" }, Action = "sts:AssumeRole", Condition = local.in_acct }] })
}

resource "aws_iam_role_policy" "customer_copy" {
  count = var.customer_copy == null ? 0 : 1
  name  = "copy"
  role  = aws_iam_role.customer_copy[0].id
  policy = jsonencode({ Version = "2012-10-17", Statement = [
    { Effect = "Allow", Action = ["s3:GetReplicationConfiguration", "s3:ListBucket"], Resource = aws_s3_bucket.backups.arn },
    { Effect = "Allow", Action = ["s3:GetObjectVersionForReplication", "s3:GetObjectVersionAcl", "s3:GetObjectVersionTagging"], Resource = "${aws_s3_bucket.backups.arn}/db/*" },
    { Effect = "Allow", Action = ["s3:ReplicateObject", "s3:ReplicateTags", "s3:ObjectOwnerOverrideToBucketOwner"], Resource = "${var.customer_copy.bucket_arn}/*" },
    { Effect = "Allow", Action = "kms:Decrypt", Resource = aws_kms_key.main.arn },
    { Effect = "Allow", Action = ["kms:Encrypt", "kms:GenerateDataKey"], Resource = var.customer_copy.kms_key_arn },
  ] })
}

resource "aws_s3_bucket_replication_configuration" "customer_copy" {
  count  = var.customer_copy == null ? 0 : 1
  bucket = aws_s3_bucket.backups.id
  role   = aws_iam_role.customer_copy[0].arn
  rule {
    id     = "database"
    status = "Enabled"
    filter { prefix = "db/" }
    delete_marker_replication { status = "Disabled" } # how long theirs is kept is theirs to decide
    source_selection_criteria {
      sse_kms_encrypted_objects { status = "Enabled" }
    }
    destination {
      bucket  = var.customer_copy.bucket_arn
      account = var.customer_copy.account_id
      access_control_translation { owner = "Destination" }
      encryption_configuration { replica_kms_key_id = var.customer_copy.kms_key_arn }
    }
  }
  depends_on = [aws_s3_bucket_versioning.all]
}
