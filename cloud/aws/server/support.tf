# ── the one person at amux who may reach this deployment ────────────────────
#
# Agreed with the customer in writing, and theirs to end. In amux they are a member the customer sees among the people and
# turns off there. In AWS they have two roles, which they assume from their own identity with a second factor, for an hour at
# most and with no stored key: one reads how the account is set up and none of what is in it, one is for an emergency and
# has to say why. Both write to the customer's own trail and tell the customer's alert address each time.
#
# Turning them off in amux also puts AWS's own "deny everything" on both roles (people.py), which stops a session already open.

locals {
  support_roles = var.amux_support == null ? {} : {
    look      = "Reads how this deployment is set up. No data, no secrets, no sessions"
    emergency = "Changes this deployment in an emergency. The reason is in the record"
  }
  support_says_why = {
    StringLike                  = { "aws:RequestTag/reason" = "??????????*" }
    "ForAllValues:StringEquals" = { "aws:TagKeys" = ["reason"] }
  }
  support_members = var.amux_support == null ? [] : ["${lower(var.amux_support.email)}:global"]
}

resource "aws_iam_role" "support" {
  for_each             = local.support_roles
  name                 = "${local.svc}-support-${each.key}"
  description          = each.value
  permissions_boundary = local.bounds
  max_session_duration = 3600
  assume_role_policy = jsonencode({ Version = "2012-10-17", Statement = concat([{
    Effect    = "Allow"
    Principal = { AWS = var.amux_support.principal }
    Action    = "sts:AssumeRole"
    Condition = merge({
      Bool            = { "aws:MultiFactorAuthPresent" = "true" }
      NumericLessThan = { "aws:MultiFactorAuthAge" = "3600" }
      # Through this region's own address, so that the record and the alarm are here.
      StringEquals = { "aws:RequestedRegion" = var.region, "sts:RoleSessionName" = var.amux_support.session_name }
    }, { for k, v in local.support_says_why : k => v if each.key == "emergency" })
    }], [for a in ["sts:TagSession"] : { # apart, because AWS does not know the session's name when it judges the tag
    Effect    = "Allow"
    Principal = { AWS = var.amux_support.principal }
    Action    = a
    Condition = merge({ Bool = { "aws:MultiFactorAuthPresent" = "true" } }, local.support_says_why)
  } if each.key == "emergency"]) })
}

resource "aws_iam_role_policy_attachment" "support" {
  for_each = var.amux_support == null ? {} : {
    look      = "arn:aws:iam::aws:policy/job-function/ViewOnlyAccess"
    audit     = "arn:aws:iam::aws:policy/SecurityAudit"
    emergency = "arn:aws:iam::aws:policy/AdministratorAccess" # under the same boundary as everything built here
  }
  role       = aws_iam_role.support[each.key == "emergency" ? "emergency" : "look"].name
  policy_arn = each.value
}

resource "aws_iam_role_policy" "support_looks_at_no_data" {
  count = var.amux_support == null ? 0 : 1
  name  = "no-data"
  role  = aws_iam_role.support["look"].id
  policy = jsonencode({ Version = "2012-10-17", Statement = [{
    Sid    = "NoneOfWhatIsInIt"
    Effect = "Deny"
    Action = [
      "s3:GetObject*", "secretsmanager:GetSecretValue", "ssm:GetParameter*", "ssm:StartSession", "ssm:SendCommand", "ssm:GetCommandInvocation", "ssm:ListCommand*",
      "logs:GetLogEvents", "logs:FilterLogEvents", "logs:StartQuery", "logs:GetQueryResults", "logs:StartLiveTail", "logs:Unmask", "kms:Decrypt", "ec2:GetConsole*", "ebs:*", "cognito-idp:ListUsers*",
      "cognito-idp:AdminGetUser", "sts:AssumeRole",
    ]
    Resource = "*"
  }] })
}

# AssumeRole only reads, as AWS counts it, and an ordinary rule never hears of it: hence the state.
resource "aws_cloudwatch_event_rule" "support" {
  count       = var.amux_support == null ? 0 : 1
  name        = "${var.name}-amux-support"
  description = "The person at amux took one of their two roles here"
  state       = "ENABLED_WITH_ALL_CLOUDTRAIL_MANAGEMENT_EVENTS"
  event_pattern = jsonencode({
    source        = ["aws.sts"]
    "detail-type" = ["AWS API Call via CloudTrail"]
    detail        = { eventSource = ["sts.amazonaws.com"], eventName = ["AssumeRole"], requestParameters = { roleArn = [for r in aws_iam_role.support : r.arn] } }
  })
}

resource "aws_cloudwatch_event_target" "support" {
  count = var.amux_support == null ? 0 : 1
  rule  = aws_cloudwatch_event_rule.support[0].name
  arn   = var.alert_topic_arn
  input_transformer {
    input_paths    = { role = "$.detail.requestParameters.roleArn", at = "$.detail.eventTime", from = "$.detail.sourceIPAddress", refused = "$.detail.errorCode", tags = "$.detail.requestParameters.tags" }
    input_template = "\"amux support used AWS access to ${var.name}. Role: <role>. When: <at>. From: <from>. Reason given: <tags>. Refused: <refused>. To end this access, turn the person off in amux under Settings, Workspace access.\""
  }
}

# ── them as a person in amux ──
# Cognito emails them a password that works once. They choose their own and set up an authenticator, as everybody does.
resource "aws_cognito_user" "support" {
  count                    = var.amux_support == null ? 0 : 1
  user_pool_id             = aws_cognito_user_pool.people.id
  username                 = lower(var.amux_support.email)
  attributes               = { email = lower(var.amux_support.email), email_verified = "true" }
  desired_delivery_mediums = ["EMAIL"]
  lifecycle { ignore_changes = [enabled] } # turned off in amux stays off when this file is applied again
}

resource "aws_cloudwatch_log_metric_filter" "support_sign_in" {
  count          = var.amux_support == null ? 0 : 1
  name           = "${var.name}-amux-support-signed-in"
  log_group_name = aws_cloudwatch_log_group.logs["sign-in"].name
  pattern        = "{ $.message.eventType = \"SignIn\" && $.message.eventResponse = \"Pass\" && $.message.userSub = \"${aws_cognito_user.support[0].sub}\" }"
  metric_transformation {
    name      = "SupportSignedIn"
    namespace = "${var.name}/people"
    value     = "1"
  }
}

resource "aws_cloudwatch_metric_alarm" "support_sign_in" {
  count               = var.amux_support == null ? 0 : 1
  alarm_name          = "${var.name}-amux-support-signed-in"
  alarm_description   = "The person at amux signed in to this server. To end their access, turn them off in amux under Settings, Workspace access."
  namespace           = "${var.name}/people"
  metric_name         = "SupportSignedIn"
  statistic           = "Sum"
  period              = 60
  evaluation_periods  = 1
  comparison_operator = "GreaterThanThreshold"
  threshold           = 0
  treat_missing_data  = "notBreaching"
  alarm_actions       = local.tell
  depends_on          = [aws_cloudwatch_log_metric_filter.support_sign_in]
}
