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
    clock-off = {
      says    = "The server's clock is more than a second from AWS's, or it stopped reporting. The door refuses every sign-in once a statement looks expired."
      space   = "${var.name}/server", metric = "ClockOffset", stat = "Maximum"
      dims    = { InstanceId = aws_instance.server.id }
      compare = "GreaterThanThreshold", limit = 1, seconds = 300, times = 3, missing = "breaching"
    }
    session-not-recorded = {
      says    = "A staff session ended more than 10 minutes ago and its record is not in the bucket, or the check itself stopped."
      space   = "${var.name}/sessions", metric = "SessionsWithoutARecord", stat = "Maximum"
      dims    = { Server = var.name }
      compare = "GreaterThanThreshold", limit = 0, seconds = 900, times = 2, missing = "breaching"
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

# ── does every staff session have its record? ──────────────────────────────
# AWS refuses a session whose log has nowhere to go, but looks only when the session starts. So every five minutes something
# that is not the server compares the sessions that ended with what is in the bucket.

data "archive_file" "session_check" {
  type        = "zip"
  source_file = "${path.module}/session_check.py"
  output_path = "${path.module}/.terraform/session_check.zip"
}

resource "aws_iam_role" "session_check" {
  permissions_boundary = local.bounds
  name                 = "${local.svc}-session-check"
  assume_role_policy   = jsonencode({ Version = "2012-10-17", Statement = [{ Effect = "Allow", Principal = { Service = "lambda.amazonaws.com" }, Action = "sts:AssumeRole" }] })
}

resource "aws_iam_role_policy" "session_check" {
  name = "session-check"
  role = aws_iam_role.session_check.id
  policy = jsonencode({ Version = "2012-10-17", Statement = [
    { Sid = "ReadWhichSessionsEnded", Effect = "Allow", Action = "ssm:DescribeSessions", Resource = "*" },
    { Sid = "SeeTheRecordsNames", Effect = "Allow", Action = "s3:ListBucket", Resource = aws_s3_bucket.backups.arn, Condition = { StringLike = { "s3:prefix" = "sessions/*" } } },
    { Sid = "Report", Effect = "Allow", Action = "cloudwatch:PutMetricData", Resource = "*", Condition = { StringEquals = { "cloudwatch:namespace" = "${var.name}/sessions" } } },
    { Sid = "ItsOwnLog", Effect = "Allow", Action = ["logs:CreateLogStream", "logs:PutLogEvents"], Resource = "${aws_cloudwatch_log_group.logs["session-check"].arn}:*" },
  ] })
}

resource "aws_lambda_function" "session_check" {
  function_name    = "${var.name}-session-check"
  description      = "Every staff session that ended has its record in S3"
  role             = aws_iam_role.session_check.arn
  runtime          = "python3.13"
  architectures    = ["arm64"]
  handler          = "session_check.handler"
  filename         = data.archive_file.session_check.output_path
  source_code_hash = data.archive_file.session_check.output_base64sha256
  timeout          = 60
  logging_config {
    log_format = "Text"
    log_group  = aws_cloudwatch_log_group.logs["session-check"].name
  }
  environment { variables = { BUCKET = aws_s3_bucket.backups.id, INSTANCE = aws_instance.server.id, SERVER = var.name } }
  depends_on = [aws_iam_role_policy.session_check]
}

resource "aws_cloudwatch_event_rule" "session_check" {
  name                = "${var.name}-session-check"
  description         = "Compare the staff sessions that ended with their records"
  schedule_expression = "rate(5 minutes)"
}

resource "aws_cloudwatch_event_target" "session_check" {
  rule = aws_cloudwatch_event_rule.session_check.name
  arn  = aws_lambda_function.session_check.arn
}

resource "aws_lambda_permission" "session_check" {
  function_name = aws_lambda_function.session_check.function_name
  action        = "lambda:InvokeFunction"
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.session_check.arn
}
