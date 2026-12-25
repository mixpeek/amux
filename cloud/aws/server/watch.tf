# ── alarms on the server. ../account watches the account itself ────────────

locals {
  tell = [var.alert_topic_arn]
  alarms = {
    server-down = {
      says    = "The server failed AWS's own check for two minutes."
      space   = "AWS/EC2", metric = "StatusCheckFailed", stat = "Maximum"
      dims    = { InstanceId = aws_instance.server.id }
      compare = "GreaterThanThreshold", limit = 0, seconds = 60, times = 2, missing = "breaching"
    }
    not-answering = {
      says    = "The load balancer has had no healthy server for three minutes: nobody can use amux."
      space   = "AWS/ApplicationELB", metric = "HealthyHostCount", stat = "Minimum"
      dims    = { LoadBalancer = aws_lb.door.arn_suffix, TargetGroup = aws_lb_target_group.server["site"].arn_suffix }
      compare = "LessThanThreshold", limit = 1, seconds = 60, times = 3, missing = "breaching"
    }
    disk-filling = {
      says    = "The disk is over 80% full, or the server stopped reporting it."
      space   = "${var.name}/server", metric = "disk_used_percent", stat = "Maximum"
      dims    = { InstanceId = aws_instance.server.id, path = "/", fstype = "ext4" }
      compare = "GreaterThanThreshold", limit = 80, seconds = 300, times = 3, missing = "breaching"
    }
    cpu-credits-low = {
      says    = "The server has used up most of its CPU credits and is running on paid surplus. A new server also shows this for its first hours."
      space   = "AWS/EC2", metric = "CPUCreditBalance", stat = "Minimum"
      dims    = { InstanceId = aws_instance.server.id }
      compare = "LessThanThreshold", limit = 50, seconds = 3600, times = 3, missing = "notBreaching"
    }
    no-database-copy = {
      says    = "No database copy has reached S3 for an hour."
      space   = "AWS/S3", metric = "PutRequests", stat = "Sum"
      dims    = { BucketName = aws_s3_bucket.backups.id, FilterId = aws_s3_bucket_metric.copies.name }
      compare = "LessThanThreshold", limit = 1, seconds = 3600, times = 1, missing = "breaching"
    }
    no-daily-copy = {
      says    = "No daily server copy has completed in 26 hours."
      space   = "AWS/Backup", metric = "NumberOfBackupJobsCompleted", stat = "Sum"
      dims    = { BackupVaultName = aws_backup_vault.daily.name, ResourceType = "EC2" }
      compare = "LessThanThreshold", limit = 1, seconds = 3600, times = 26, missing = "breaching"
    }
  }
}

resource "aws_cloudwatch_metric_alarm" "server" {
  for_each            = { for k, a in local.alarms : k => a if k != "cpu-credits-low" || startswith(var.instance_type, "t") }
  alarm_name          = "${var.name}-${each.key}"
  alarm_description   = each.value.says
  namespace           = each.value.space
  metric_name         = each.value.metric
  dimensions          = each.value.dims
  statistic           = each.value.stat
  period              = each.value.seconds
  evaluation_periods  = each.value.times
  comparison_operator = each.value.compare
  threshold           = each.value.limit
  treat_missing_data  = each.value.missing
  alarm_actions       = local.tell
  ok_actions          = local.tell
}

# Cognito counts every attempt under SignInSuccesses, 1 for a success and 0 for a refusal: refused = attempts - successes.
resource "aws_cloudwatch_metric_alarm" "refused_sign_ins" {
  alarm_name          = "${var.name}-refused-sign-ins"
  alarm_description   = "Five or more refused sign-ins in five minutes."
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 5
  evaluation_periods  = 1
  treat_missing_data  = "notBreaching"
  alarm_actions       = local.tell
  metric_query {
    id          = "refused"
    expression  = "attempts - successes"
    label       = "Refused sign-ins"
    return_data = true
  }
  dynamic "metric_query" {
    for_each = { attempts = "SampleCount", successes = "Sum" }
    content {
      id = metric_query.key
      metric {
        namespace   = "AWS/Cognito"
        metric_name = "SignInSuccesses"
        period      = 300
        stat        = metric_query.value
        dimensions  = { UserPool = aws_cognito_user_pool.people.id, UserPoolClient = local.client_id }
      }
    }
  }
}

resource "aws_cloudwatch_event_rule" "backup_failed" {
  name        = "${var.name}-backup-failed"
  description = "A server copy did not complete"
  event_pattern = jsonencode({
    source        = ["aws.backup"]
    "detail-type" = ["Backup Job State Change"]
    detail        = { state = ["FAILED", "ABORTED", "EXPIRED"], backupVaultName = [aws_backup_vault.daily.name] }
  })
}

resource "aws_cloudwatch_event_target" "backup_failed" {
  rule = aws_cloudwatch_event_rule.backup_failed.name
  arn  = var.alert_topic_arn
}
