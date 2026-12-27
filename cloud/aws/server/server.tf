# ── what the server itself may do ──────────────────────────────────────────

data "aws_iam_policy_document" "server" {
  statement {
    sid       = "AddAndReadDatabaseCopies" # and nothing that deletes: the bucket's policy refuses that as well
    actions   = ["s3:GetObject", "s3:PutObject", "s3:AbortMultipartUpload"]
    resources = [for p in ["db", "export", "sessions"] : "${aws_s3_bucket.backups.arn}/${p}/*"]
  }
  statement {
    sid       = "AddLedgerCheckpoints" # and never read, change or delete one
    actions   = ["s3:PutObject"]
    resources = ["${aws_s3_bucket.ledger.arn}/*"]
  }
  statement {
    sid       = "ListDatabaseCopies"
    actions   = ["s3:ListBucket", "s3:GetBucketLocation", "s3:GetEncryptionConfiguration"] # Session Manager refuses a session whose log bucket it can't see is encrypted
    resources = [aws_s3_bucket.backups.arn]
  }
  statement {
    sid       = "ReadItsTwoSecrets"
    actions   = ["secretsmanager:GetSecretValue"]
    resources = [for s in aws_secretsmanager_secret.server : s.arn]
  }
  statement {
    sid       = "LookAfterItsPeople" # for people.py: add, turn off, reset. It can't change the pool, or make a sign-in for anyone
    actions   = ["cognito-idp:ListUsers", "cognito-idp:AdminCreateUser", "cognito-idp:AdminEnableUser", "cognito-idp:AdminDisableUser", "cognito-idp:AdminDeleteUser", "cognito-idp:AdminUserGlobalSignOut"]
    resources = [aws_cognito_user_pool.people.arn]
  }
  dynamic "statement" { # it can put AWS's "deny everything" on the two support roles and take it off again. Nothing else, on nothing else
    for_each = var.amux_support == null ? [] : [1]
    content {
      sid       = "EndTheSupportRoles"
      actions   = ["iam:AttachRolePolicy", "iam:DetachRolePolicy"]
      resources = [for r in aws_iam_role.support : r.arn]
      condition {
        test     = "ArnEquals"
        variable = "iam:PolicyARN"
        values   = ["arn:aws:iam::aws:policy/AWSDenyAll"]
      }
    }
  }
  statement {
    sid       = "ReadItsSettings"
    actions   = ["ssm:GetParameter"]
    resources = [aws_ssm_parameter.settings.arn]
  }
  statement {
    sid       = "LetInspectorScan" # AWS's own list of folders to look in. Refused it, the scan stops and says nothing
    actions   = ["ssm:GetParameter", "ssm:GetParameters"]
    resources = ["arn:aws:ssm:${var.region}:${var.account_id}:parameter/inspector-aws/*"]
  }
  statement {
    sid       = "UseItsKey"
    actions   = ["kms:Decrypt", "kms:GenerateDataKey"]
    resources = [aws_kms_key.main.arn]
  }
  statement {
    sid       = "WriteItsLogs"
    actions   = ["logs:CreateLogStream", "logs:PutLogEvents", "logs:DescribeLogStreams"]
    resources = [for k in ["server", "sessions"] : "${aws_cloudwatch_log_group.logs[k].arn}:*"]
  }
  statement {
    sid       = "FindItsLogs"
    actions   = ["logs:DescribeLogGroups"]
    resources = ["*"]
  }
  statement {
    sid       = "ReportItsNumbers"
    actions   = ["cloudwatch:PutMetricData"]
    resources = ["*"]
    condition {
      test     = "StringEquals"
      variable = "cloudwatch:namespace"
      values   = ["${var.name}/server"]
    }
  }
  statement {
    # AmazonSSMManagedInstanceCore less its right to read every parameter in the account.
    sid = "BeLookedAfter"
    actions = [
      "ssm:DescribeAssociation", "ssm:DescribeDocument", "ssm:GetDeployablePatchSnapshotForInstance", "ssm:GetDocument", "ssm:GetManifest",
      "ssm:ListAssociations", "ssm:ListInstanceAssociations", "ssm:PutComplianceItems", "ssm:PutConfigurePackageResult", "ssm:PutInventory",
      "ssm:UpdateAssociationStatus", "ssm:UpdateInstanceAssociationStatus", "ssm:UpdateInstanceInformation",
      "ssmmessages:CreateControlChannel", "ssmmessages:CreateDataChannel", "ssmmessages:OpenControlChannel", "ssmmessages:OpenDataChannel",
      "ec2messages:AcknowledgeMessage", "ec2messages:DeleteMessage", "ec2messages:FailMessage", "ec2messages:GetEndpoint", "ec2messages:GetMessages", "ec2messages:SendReply",
    ]
    resources = ["*"]
  }
}

resource "aws_iam_role" "server" {
  permissions_boundary = local.bounds
  name                 = "${local.svc}-server"
  assume_role_policy   = jsonencode({ Version = "2012-10-17", Statement = [{ Effect = "Allow", Principal = { Service = "ec2.amazonaws.com" }, Action = "sts:AssumeRole" }] })
}

resource "aws_iam_role_policy" "server" {
  name   = "server"
  role   = aws_iam_role.server.id
  policy = data.aws_iam_policy_document.server.json
}

resource "aws_iam_instance_profile" "server" {
  name = "${var.name}-server"
  role = aws_iam_role.server.name
}

# ── its settings, none of them secret ──────────────────────────────────────
# Kept out of user_data, so changing one never stops the server: the apply document below re-reads them.

resource "aws_ssm_parameter" "settings" {
  name = "/${var.name}/settings"
  type = "String"
  value = jsonencode({
    name    = var.name
    region  = var.region
    repo    = var.amux_repo
    commit  = var.amux_commit
    bucket  = aws_s3_bucket.backups.id
    ledger  = aws_s3_bucket.ledger.id
    logs    = aws_cloudwatch_log_group.logs["server"].name
    audit   = aws_cloudwatch_log_group.logs["sessions"].name
    secrets = { ai_key = aws_secretsmanager_secret.server["ai-key"].arn, door = aws_secretsmanager_secret.server["door-secret"].arn }
    # people.py tells whoever is given one.
    password_days = local.password_days
    restore       = { from = var.restore_database_from, at = var.restore_database_at }
    # What cloud/desktop/bootstrap.sh reads, by its own names.
    env = {
      AMUX_DOMAIN         = var.domain
      AMUX_EDGE           = "aws-alb"
      AMUX_ALB_ARN        = aws_lb.door.arn
      AMUX_ALB_CLIENT_ID  = local.client_id
      AMUX_ALB_ISSUER     = local.issuer
      AMUX_ALB_REGION     = var.region
      AMUX_ALB_LOGOUT_URL = local.logout_url
      AMUX_VPC_CIDR       = var.vpc_cidr
      AMUX_ALB_CIDRS      = join(",", aws_subnet.public[*].cidr_block)
      AMUX_EGRESS_DOMAINS = join(",", var.worker_domains)
      AMUX_OWNER_EMAILS   = join(",", var.owner_emails)
      AMUX_ALB_COMPANY    = local.company == null ? "" : "${local.company.name}:${join(",", local.company.email_domains)}"
      AMUX_MEMBERS        = join(" ", compact(concat([var.members], local.support_members)))
      AMUX_SUPPORT        = join(" ", concat([for m in local.support_members : trimsuffix(m, ":global")], [for r in aws_iam_role.support : r.name]))
      AMUX_STAFF_USERS    = join(",", keys(var.staff))
      AMUX_IMAGE          = var.amux_image
      AMUX_UPDATES        = "pinned"
      AMUX_NO_DESKTOP     = "1"
      AMUX_NO_SSH         = "1"
    }
  })
}

# ── the machine ────────────────────────────────────────────────────────────

resource "aws_instance" "server" {
  ami                                  = var.ami_id
  instance_type                        = var.instance_type
  subnet_id                            = aws_subnet.private.id
  vpc_security_group_ids               = [aws_security_group.server.id]
  associate_public_ip_address          = false
  iam_instance_profile                 = aws_iam_instance_profile.server.name
  disable_api_termination              = local.live || var.protect_server
  instance_initiated_shutdown_behavior = "stop"
  user_data_base64                     = base64encode(templatefile("${path.module}/first-boot.sh.tftpl", { region = var.region, settings = aws_ssm_parameter.settings.name }))
  user_data_replace_on_change          = false

  metadata_options {
    http_endpoint               = "enabled"
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
    instance_metadata_tags      = "disabled"
  }

  dynamic "credit_specification" {
    for_each = startswith(var.instance_type, "t") ? [1] : []
    content { cpu_credits = "unlimited" }
  }

  root_block_device {
    volume_type           = "gp3"
    volume_size           = var.disk_gb
    encrypted             = true
    kms_key_id            = aws_kms_key.main.arn
    delete_on_termination = !local.live # a live server's disk is deleted on purpose or not at all
    tags                  = { Name = var.name }
  }

  tags = { Name = var.name }

  # Its first boot downloads packages, reads its settings and starts the database copy.
  depends_on = [
    aws_route_table_association.private, aws_vpc_endpoint.s3, aws_vpc_security_group_egress_rule.server, aws_iam_role_policy.server,
    aws_s3_bucket_policy.backups, aws_route53_resolver_firewall_rule_group_association.main,
  ]
}

# ── how staff get in: Session Manager, recorded ────────────────────────────

# This name is the region's default: a session started without naming a document uses these settings. Each session runs as the
# Linux user named on the person's own role (the SSMSessionRunAs tag below). A role without one gets no session: there is no
# default user here on purpose. The agent refuses to start a session whose log group or bucket is missing or not encrypted.
resource "aws_ssm_document" "session" {
  name            = "SSM-SessionManagerRunShell"
  document_type   = "Session"
  document_format = "JSON"
  content = jsonencode({
    schemaVersion = "1.0"
    description   = "Recorded, encrypted sessions"
    sessionType   = "Standard_Stream"
    inputs = {
      cloudWatchLogGroupName      = aws_cloudwatch_log_group.logs["sessions"].name
      cloudWatchEncryptionEnabled = true
      cloudWatchStreamingEnabled  = true
      s3BucketName                = aws_s3_bucket.backups.id
      s3KeyPrefix                 = "sessions"
      s3EncryptionEnabled         = true
      kmsKeyId                    = aws_kms_key.main.arn
      runAsEnabled                = true
      runAsDefaultUser            = ""
      idleSessionTimeout          = "20"
      maxSessionDuration          = "240"
      shellProfile                = { linux = "", windows = "" }
    }
  })
}

resource "aws_ssm_document" "apply" {
  name            = "${var.name}-apply"
  document_type   = "Command"
  document_format = "JSON"
  content = jsonencode({
    schemaVersion = "2.2"
    description   = "Bring the server in line with its settings: people, address, setup scripts"
    mainSteps     = [{ action = "aws:runShellScript", name = "apply", inputs = { timeoutSeconds = "3600", runCommand = ["exec /usr/local/sbin/amux-aws-apply"] } }]
  })
}

resource "aws_ssm_document" "update" {
  name            = "${var.name}-update"
  document_type   = "Command"
  document_format = "JSON"
  content = jsonencode({
    schemaVersion = "2.2"
    description   = "Move amux to one signed image. The previous one is put back if the new one does not answer"
    parameters    = { digest = { type = "String", description = "sha256:<64 hex>", allowedPattern = "^sha256:[0-9a-f]{64}$" } }
    mainSteps     = [{ action = "aws:runShellScript", name = "update", inputs = { timeoutSeconds = "1800", runCommand = ["exec bash /opt/amux/src/cloud/desktop/update.sh --to '{{ digest }}'"] } }]
  })
}

resource "aws_ssm_document" "export" {
  name            = "${var.name}-export"
  document_type   = "Command"
  document_format = "JSON"
  content = jsonencode({
    schemaVersion = "2.2"
    description   = "Write the customer's data to export/ in the backup bucket"
    mainSteps     = [{ action = "aws:runShellScript", name = "export", inputs = { timeoutSeconds = "3600", runCommand = ["exec bash /opt/amux/src/cloud/aws/server/export.sh"] } }]
  })
}

# Work that needs root, by name and on the record. The command is logged to CloudWatch before it runs, and if that fails it does
# not run (root_command.py). CloudTrail names the person who sent it.
resource "aws_ssm_document" "root" {
  name            = "${var.name}-root"
  document_type   = "Command"
  document_format = "JSON"
  content = jsonencode({
    schemaVersion = "2.2"
    description   = "Run one script as root. What it is and why are logged first"
    parameters = {
      reason = { type = "String", description = "Why, in a sentence", allowedPattern = "^[A-Za-z0-9 .,:#/_-]{10,200}$" }
      script = { type = "String", description = "The script, in base64", allowedPattern = "^[A-Za-z0-9+/=]{4,}$" } # nothing in it can end the quotes below
    }
    mainSteps = [{ action = "aws:runShellScript", name = "root", inputs = { timeoutSeconds = "3600", runCommand = ["exec python3 -I /usr/local/lib/amux-aws/root_command.py \"$0\" '{{ reason }}' '{{ script }}'"] } }]
  })
}

# One role a person, so the role itself says which Linux user they are.
resource "aws_iam_role" "staff" {
  for_each             = var.staff
  permissions_boundary = local.bounds
  name                 = "${local.svc}-staff-${each.key}"
  description          = "Opens a recorded session on this server as ${each.key}"
  max_session_duration = 14400
  assume_role_policy = jsonencode({ Version = "2012-10-17", Statement = [{
    Effect    = "Allow"
    Principal = { AWS = each.value.principal }
    Action    = "sts:AssumeRole"
    Condition = { Bool = { "aws:MultiFactorAuthPresent" = "true" } }
  }] })
  tags = { SSMSessionRunAs = each.key }
}

resource "aws_iam_role_policy" "staff" {
  for_each = var.staff
  name     = "sessions"
  role     = aws_iam_role.staff[each.key].id
  policy = jsonencode({ Version = "2012-10-17", Statement = concat(
    [
      { Sid = "OneServerOneDocument", Effect = "Allow", Action = "ssm:StartSession", Resource = [aws_instance.server.arn, aws_ssm_document.session.arn] },
      # Said again as a refusal, and with the check that a session naming no document is held to the default one's settings.
      { Sid = "NoTunnelsNoOtherDocument", Effect = "Deny", Action = "ssm:StartSession", NotResource = [aws_instance.server.arn, aws_ssm_document.session.arn] },
      { Sid = "NoWayAroundTheCheck", Effect = "Deny", Action = "ssm:StartSession", Resource = aws_instance.server.arn, Condition = { BoolIfExists = { "ssm:SessionDocumentAccessCheck" = "false" } } },
      { Sid = "TheirOwnSessions", Effect = "Allow", Action = ["ssm:TerminateSession", "ssm:ResumeSession"], Resource = "arn:aws:ssm:*:*:session/$${aws:userid}-*" },
      { Sid = "FindTheServer", Effect = "Allow", Action = ["ssm:DescribeSessions", "ssm:DescribeInstanceInformation", "ssm:GetConnectionStatus"], Resource = "*" },
      { Sid = "EncryptTheSession", Effect = "Allow", Action = "kms:GenerateDataKey", Resource = aws_kms_key.main.arn },
    ],
    [for x in [
      { Sid = "RootThroughTheNamedDocument", Effect = "Allow", Action = "ssm:SendCommand", Resource = [aws_instance.server.arn, aws_ssm_document.root.arn] },
      { Sid = "AndItsAnswer", Effect = "Allow", Action = ["ssm:GetCommandInvocation", "ssm:ListCommands", "ssm:ListCommandInvocations"], Resource = "*" },
    ] : x if each.value.root],
  ) })
}
