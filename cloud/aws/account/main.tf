# ── where alarms go ────────────────────────────────────────────────────────

resource "aws_sns_topic" "alerts" {
  name              = "${var.name}-alerts"
  kms_master_key_id = var.key_arn
}

resource "aws_sns_topic_policy" "alerts" {
  arn = aws_sns_topic.alerts.arn
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      { Sid = "ThisAccountsAlarms", Effect = "Allow", Principal = { Service = ["cloudwatch.amazonaws.com", "budgets.amazonaws.com"] }, Action = "sns:Publish", Resource = aws_sns_topic.alerts.arn, Condition = { StringEquals = { "aws:SourceAccount" = var.account_id } } },
      # EventBridge does not support a condition in a topic's policy (EventBridge User Guide, resource-based policies).
      { Sid = "ThisAccountsEvents", Effect = "Allow", Principal = { Service = "events.amazonaws.com" }, Action = "sns:Publish", Resource = aws_sns_topic.alerts.arn },
    ]
  })
}

resource "aws_sns_topic_subscription" "alerts" {
  for_each  = toset(var.alert_emails)
  topic_arn = aws_sns_topic.alerts.arn
  protocol  = "email"
  endpoint  = each.value
}

resource "aws_budgets_budget" "account" {
  name         = "${var.name}-monthly"
  budget_type  = "COST"
  time_unit    = "MONTHLY"
  limit_unit   = "USD"
  limit_amount = tostring(var.budget_usd)
  dynamic "notification" {
    for_each = { ACTUAL = 80, FORECASTED = 100 }
    content {
      comparison_operator       = "GREATER_THAN"
      threshold                 = notification.value
      threshold_type            = "PERCENTAGE"
      notification_type         = notification.key
      subscriber_sns_topic_arns = [aws_sns_topic.alerts.arn]
    }
  }
  depends_on = [aws_sns_topic_policy.alerts]
}

# ── the default network ────────────────────────────────────────────────────

data "aws_vpc" "default" {
  count   = var.manage_default_vpc ? 1 : 0
  default = true
}

# With no rules in it, nothing placed there by mistake can talk to anything.
resource "aws_default_security_group" "default" {
  count  = var.manage_default_vpc ? 1 : 0
  vpc_id = data.aws_vpc.default[0].id
}

# ── AWS's own detectors ────────────────────────────────────────────────────
# AWS allows one of each in a region. When one is already on, stack.py takes it over (terraform import) before it applies.

resource "aws_guardduty_detector" "account" {
  enable                       = true
  finding_publishing_frequency = "FIFTEEN_MINUTES"
}

resource "aws_guardduty_detector_feature" "account" {
  for_each    = toset(["S3_DATA_EVENTS", "EBS_MALWARE_PROTECTION"])
  detector_id = aws_guardduty_detector.account.id
  name        = each.value
  status      = "ENABLED"
}

# GuardDuty's own agent on the server, which sees what runs there: AWS installs it and keeps it current.
resource "aws_guardduty_detector_feature" "runtime" {
  detector_id = aws_guardduty_detector.account.id
  name        = "RUNTIME_MONITORING"
  status      = "ENABLED"
  dynamic "additional_configuration" {
    for_each = toset(["EC2_AGENT_MANAGEMENT", "ECS_FARGATE_AGENT_MANAGEMENT", "EKS_ADDON_MANAGEMENT"])
    content {
      name   = additional_configuration.value
      status = "ENABLED"
    }
  }
  lifecycle { ignore_changes = [additional_configuration] } # AWS answers with these in an order of its own
}

resource "aws_accessanalyzer_analyzer" "account" {
  analyzer_name = var.name
  type          = "ACCOUNT"
}

resource "aws_inspector2_enabler" "account" {
  account_ids    = [var.account_id]
  resource_types = ["EC2", "ECR", "LAMBDA", "LAMBDA_CODE"]
}

resource "aws_iam_service_linked_role" "config" {
  aws_service_name = "config.amazonaws.com"
}

resource "aws_config_configuration_recorder" "account" {
  name     = var.config_names.recorder
  role_arn = aws_iam_service_linked_role.config.arn
  recording_group {
    all_supported                 = true
    include_global_resource_types = true
  }
}

resource "aws_config_delivery_channel" "account" {
  name           = var.config_names.channel
  s3_bucket_name = var.record_bucket
  s3_key_prefix  = "config"
  s3_kms_key_arn = var.key_arn
  depends_on     = [aws_config_configuration_recorder.account]
}

resource "aws_config_configuration_recorder_status" "account" {
  name       = aws_config_configuration_recorder.account.name
  is_enabled = true
  depends_on = [aws_config_delivery_channel.account]
}

resource "aws_securityhub_account" "account" {
  enable_default_standards = false
  depends_on               = [aws_config_configuration_recorder_status.account] # its checks read Config
  lifecycle { ignore_changes = [enable_default_standards] }                     # only read when it is first turned on
}

resource "aws_securityhub_standards_subscription" "account" {
  for_each      = toset(var.security_standards)
  standards_arn = "arn:aws:securityhub:${var.region}::standards/${each.value}"
  depends_on    = [aws_securityhub_account.account]
}

# ── alarms on the account itself ───────────────────────────────────────────

locals {
  watched = {
    root-sign-in = {
      pattern = "{ $.userIdentity.type = \"Root\" && $.userIdentity.invokedBy NOT EXISTS && $.eventType != \"AwsServiceEvent\" }"
      says    = "The account's root user was used."
    }
    trail-changed = {
      pattern = "{ ($.eventSource = cloudtrail.amazonaws.com) && (($.eventName = StopLogging) || ($.eventName = DeleteTrail) || ($.eventName = UpdateTrail) || ($.eventName = PutEventSelectors)) }"
      says    = "Someone changed CloudTrail, the account's record."
    }
    key-changed = {
      pattern = "{ ($.eventSource = kms.amazonaws.com) && (($.eventName = DisableKey) || ($.eventName = ScheduleKeyDeletion) || ($.eventName = PutKeyPolicy) || ($.eventName = DisableKeyRotation)) }"
      says    = "Someone changed an encryption key or its policy."
    }
    backup-rules-changed = {
      pattern = "{ ($.eventName = DeleteRecoveryPoint) || ($.eventName = DeleteBackupPlan) || ($.eventName = UpdateBackupPlan) || ($.eventName = DeleteBackupVaultLockConfiguration) || ($.eventName = PutBucketVersioning) || ($.eventName = PutBucketLifecycle) || ($.eventName = PutBucketLifecycleConfiguration) }"
      says    = "Someone deleted a backup or changed how long backups are kept."
    }
  }
}

resource "aws_cloudwatch_log_metric_filter" "account" {
  for_each       = local.watched
  name           = each.key
  log_group_name = var.trail_log_group
  pattern        = each.value.pattern
  metric_transformation {
    name      = each.key
    namespace = "${var.name}/account"
    value     = "1"
  }
}

resource "aws_cloudwatch_metric_alarm" "account" {
  for_each            = local.watched
  alarm_name          = "${var.name}-${each.key}"
  alarm_description   = each.value.says
  namespace           = "${var.name}/account"
  metric_name         = each.key
  statistic           = "Sum"
  period              = 300
  evaluation_periods  = 1
  threshold           = 1
  comparison_operator = "GreaterThanOrEqualToThreshold"
  treat_missing_data  = "notBreaching"
  alarm_actions       = [aws_sns_topic.alerts.arn]
  depends_on          = [aws_cloudwatch_log_metric_filter.account]
}

resource "aws_cloudwatch_event_rule" "guardduty" {
  name        = "${var.name}-guardduty-finding"
  description = "A GuardDuty finding of medium severity or higher"
  event_pattern = jsonencode({
    source        = ["aws.guardduty"]
    "detail-type" = ["GuardDuty Finding"]
    detail        = { severity = [{ numeric = [">=", 4] }] }
  })
}

resource "aws_cloudwatch_event_target" "guardduty" {
  rule = aws_cloudwatch_event_rule.guardduty.name
  arn  = aws_sns_topic.alerts.arn
}

output "alert_topic_arn" {
  description = "Where ../server sends its alarms. stack.py passes it on."
  value       = aws_sns_topic.alerts.arn
}
