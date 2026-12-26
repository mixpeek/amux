# ── the server's key ───────────────────────────────────────────────────────

resource "aws_kms_key" "main" {
  description             = "${var.name}: disk, backups, database copies, logs and secrets"
  enable_key_rotation     = true
  deletion_window_in_days = local.live ? 30 : 7
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      { Sid = "RolesByTheirOwnPolicies", Effect = "Allow", Principal = { AWS = local.root }, Action = "kms:*", Resource = "*" },
      { Sid = "OnlyDeployEndsIt", Effect = "Deny", Principal = "*", Action = ["kms:ScheduleKeyDeletion", "kms:DisableKey"], Resource = "*", Condition = { ArnNotEquals = { "aws:PrincipalArn" = var.deploy_role_arn } } },
      { Sid = "Logs", Effect = "Allow", Principal = { Service = "logs.${var.region}.amazonaws.com" }, Action = ["kms:Encrypt", "kms:Decrypt", "kms:ReEncrypt*", "kms:GenerateDataKey*", "kms:DescribeKey"], Resource = "*", Condition = { ArnLike = { "kms:EncryptionContext:aws:logs:arn" = "arn:aws:logs:${var.region}:${var.account_id}:log-group:*" } } },
    ]
  })
}

resource "aws_kms_alias" "main" {
  name          = "alias/${var.name}"
  target_key_id = aws_kms_key.main.key_id
}

# ── logs ───────────────────────────────────────────────────────────────────

resource "aws_cloudwatch_log_group" "logs" {
  for_each = {
    flow          = "/${local.build}/network"
    dns           = "/${local.build}/dns"
    server        = "/${local.build}/server"
    sign-in       = "/${local.build}/sign-in"
    sessions      = "/${local.build}/staff-sessions"
    session-check = "/${local.build}/session-check"
    waf           = "aws-waf-logs-${local.build}" # AWS takes no other prefix
  }
  name              = each.value
  retention_in_days = contains(["sessions", "sign-in"], each.key) ? 400 : var.log_days # who came in is kept a year and a bit
  kms_key_id        = aws_kms_key.main.arn
}

resource "aws_cloudwatch_log_resource_policy" "delivery" {
  policy_name = "${var.name}-delivery"
  policy_document = jsonencode({ Version = "2012-10-17", Statement = [{
    Effect    = "Allow"
    Principal = { Service = "delivery.logs.amazonaws.com" }
    Action    = ["logs:CreateLogStream", "logs:PutLogEvents"]
    Resource  = [for k in ["dns", "waf", "sign-in"] : "${aws_cloudwatch_log_group.logs[k].arn}:*"]
    Condition = local.in_acct
  }] })
}

# ── secrets: the places, never the values ──────────────────────────────────
# `stack.py server` prints how to put the values in. Terraform never reads them, so neither the plan nor the state holds one.

resource "aws_secretsmanager_secret" "server" {
  for_each = {
    ai-key      = "The key amux's AI workers are run with. amux adds it to their requests and no worker holds it. It has its own spending limit at the provider."
    door-secret = "The sign-in door's own signing secret."
  }
  name                    = "${local.build}/${each.key}"
  description             = each.value
  kms_key_id              = aws_kms_key.main.arn
  recovery_window_in_days = local.live ? 30 : 0
}

# Read by Cognito, through CloudFormation, and by nothing else.
resource "aws_secretsmanager_secret" "company_sign_in" {
  count                   = try(var.company_sign_in.type, "") == "OIDC" ? 1 : 0
  name                    = "${local.build}/company-sign-in"
  description             = "The client secret the customer's identity provider issued"
  kms_key_id              = aws_kms_key.main.arn
  recovery_window_in_days = local.live ? 30 : 0
}

# ── the load balancer's logs ───────────────────────────────────────────────
# The one place the server's own key can't be used: a load balancer delivers only to a bucket encrypted with S3's key.

# It can't be locked either: with a retention rule on the bucket AWS refuses to turn the logs on (measured 2026-12-25). So the
# policy below refuses a delete to everyone but the deploy role instead.
resource "aws_s3_bucket" "door_logs" {
  bucket        = "${local.build}-door-logs"
  force_destroy = !local.live
}

resource "aws_s3_bucket_server_side_encryption_configuration" "door_logs" {
  bucket = aws_s3_bucket.door_logs.id
  rule {
    apply_server_side_encryption_by_default { sse_algorithm = "AES256" }
  }
}

resource "aws_s3_bucket_lifecycle_configuration" "door_logs" {
  bucket = aws_s3_bucket.door_logs.id
  rule {
    id     = "expire"
    status = "Enabled"
    filter {}
    expiration { days = 400 }
    noncurrent_version_expiration { noncurrent_days = 7 }
    abort_incomplete_multipart_upload { days_after_initiation = 7 }
  }
  depends_on = [aws_s3_bucket_versioning.all]
}

resource "aws_s3_bucket_policy" "door_logs" {
  bucket = aws_s3_bucket.door_logs.id
  policy = jsonencode({ Version = "2012-10-17", Statement = [
    { Sid = "TlsOnly", Effect = "Deny", Principal = "*", Action = "s3:*", Resource = [aws_s3_bucket.door_logs.arn, "${aws_s3_bucket.door_logs.arn}/*"], Condition = { Bool = { "aws:SecureTransport" = "false" } } },
    { Sid = "LoadBalancer", Effect = "Allow", Principal = { Service = "logdelivery.elasticloadbalancing.amazonaws.com" }, Action = "s3:PutObject", Resource = [for p in ["requests", "connections"] : "${aws_s3_bucket.door_logs.arn}/${p}/AWSLogs/${var.account_id}/*"], Condition = { ArnLike = { "aws:SourceArn" = "arn:aws:elasticloadbalancing:${var.region}:${var.account_id}:loadbalancer/*" } } }, # AWS refuses a pattern that names the load balancer (measured 2026-12-25). This account has one
    { Sid = "OnlyDeployMayForget", Effect = "Deny", Principal = "*", Action = local.forgetting, Resource = [aws_s3_bucket.door_logs.arn, "${aws_s3_bucket.door_logs.arn}/*"], Condition = { ArnNotEquals = { "aws:PrincipalArn" = var.deploy_role_arn } } },
  ] })
  depends_on = [aws_s3_bucket_public_access_block.all, aws_s3_bucket_versioning.all, aws_s3_bucket_lifecycle_configuration.door_logs]
}

# ── what every bucket here has ─────────────────────────────────────────────

locals {
  buckets = { door-logs = aws_s3_bucket.door_logs.id, backups = aws_s3_bucket.backups.id, ledger = aws_s3_bucket.ledger.id }
}

resource "aws_s3_bucket_public_access_block" "all" {
  for_each                = local.buckets
  bucket                  = each.value
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_ownership_controls" "all" {
  for_each = local.buckets
  bucket   = each.value
  rule { object_ownership = "BucketOwnerEnforced" }
}

resource "aws_s3_bucket_versioning" "all" {
  for_each = local.buckets
  bucket   = each.value
  versioning_configuration { status = "Enabled" }
}
