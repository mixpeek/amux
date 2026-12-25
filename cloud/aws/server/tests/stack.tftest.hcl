# The server built against a pretend AWS: no account, no credentials. Needs Terraform 1.7 or later (the stack itself runs on 1.5.7).
#   terraform init -backend=false && terraform test
mock_provider "aws" {
  mock_resource "aws_cloudformation_stack" {
    defaults = { outputs = { ClientId = "client123" } }
  }
  mock_resource "aws_lb" {
    defaults = { arn = "arn:aws:elasticloadbalancing:us-east-2:111122223333:loadbalancer/app/team/1", dns_name = "team-1.us-east-2.elb.amazonaws.com", zone_id = "Z3AADJGX6KTTL2" }
  }
  mock_resource "aws_cognito_user_pool" {
    defaults = { id = "us-east-2_abc", arn = "arn:aws:cognito-idp:us-east-2:111122223333:userpool/us-east-2_abc" }
  }
  mock_resource "aws_kms_key" {
    defaults = { arn = "arn:aws:kms:us-east-2:111122223333:key/k" }
  }
  mock_resource "aws_cloudwatch_log_group" {
    defaults = { arn = "arn:aws:logs:us-east-2:111122223333:log-group:g" }
  }
  mock_resource "aws_lb_listener" {
    defaults = { arn = "arn:aws:elasticloadbalancing:us-east-2:111122223333:listener/app/team/1/2" }
  }
  mock_resource "aws_lb_target_group" {
    defaults = { arn = "arn:aws:elasticloadbalancing:us-east-2:111122223333:targetgroup/t/1" }
  }
  mock_resource "aws_acm_certificate" {
    defaults = {
      arn                       = "arn:aws:acm:us-east-2:111122223333:certificate/1"
      domain_validation_options = [{ domain_name = "team.example.com", resource_record_name = "_a.team.example.com.", resource_record_type = "CNAME", resource_record_value = "_b.acm-validations.aws." }]
    }
  }
  mock_resource "aws_acm_certificate_validation" {
    defaults = { certificate_arn = "arn:aws:acm:us-east-2:111122223333:certificate/1" }
  }
  mock_resource "aws_wafv2_web_acl" {
    defaults = { arn = "arn:aws:wafv2:us-east-2:111122223333:regional/webacl/team/1" }
  }
  mock_resource "aws_lambda_function" {
    defaults = { arn = "arn:aws:lambda:us-east-2:111122223333:function:f" }
  }
  mock_resource "aws_cloudwatch_event_rule" {
    defaults = { arn = "arn:aws:events:us-east-2:111122223333:rule/r" }
  }
  mock_resource "aws_iam_role" {
    defaults = { arn = "arn:aws:iam::111122223333:role/r" }
  }
  mock_resource "aws_backup_vault" {
    defaults = { arn = "arn:aws:backup:us-east-2:111122223333:backup-vault:v" }
  }
  mock_resource "aws_s3_bucket" {
    defaults = { arn = "arn:aws:s3:::b" }
  }
  mock_resource "aws_ssm_document" {
    defaults = { arn = "arn:aws:ssm:us-east-2:111122223333:document/d" }
  }
  mock_resource "aws_instance" {
    defaults = { arn = "arn:aws:ec2:us-east-2:111122223333:instance/i-1", id = "i-1" }
  }
  mock_resource "aws_secretsmanager_secret" {
    defaults = { arn = "arn:aws:secretsmanager:us-east-2:111122223333:secret:s" }
  }
  mock_data "aws_iam_policy_document" {
    defaults = { json = "{\"Version\":\"2012-10-17\",\"Statement\":[]}" }
  }
  mock_data "aws_availability_zones" {
    defaults = { names = ["us-east-2a", "us-east-2b", "us-east-2c"] }
  }
  mock_data "aws_caller_identity" {
    defaults = { arn = "arn:aws:sts::111122223333:assumed-role/acct-deploy/dana" }
  }
}
mock_provider "archive" {}
mock_provider "random" {
  mock_resource "random_id" {
    defaults = { hex = "a1b2c3" }
  }
}

variables {
  account_id      = "111122223333"
  name            = "team"
  environment     = "rehearsal"
  domain          = "team.example.com"
  deploy_role_arn = "arn:aws:iam::111122223333:role/acct-deploy"
  boundary_arn    = "arn:aws:iam::111122223333:policy/acct-boundary"
  alert_topic_arn = "arn:aws:sns:us-east-2:111122223333:acct-alerts"
  amux_commit     = "0123456789abcdef0123456789abcdef01234567"
  amux_image      = "ghcr.io/mixpeek/amux@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
  ami_id          = "ami-0123456789abcdef0"
  owner_emails    = ["owner@example.com", "second@example.com"]
  members         = "dana@example.com:global"
}

run "rehearsal" {
  assert {
    condition     = alltrue([for r in [aws_iam_role.server, aws_iam_role.backup, aws_iam_role.flow, aws_iam_role.session_check] : startswith(r.name, "acct-svc-team-") && r.permissions_boundary == var.boundary_arn])
    error_message = "The deploy role may only touch roles under this name, so every role has to have it."
  }
  assert {
    condition     = strcontains(aws_s3_bucket_policy.door_logs.policy, "OnlyDeployMayForget") && strcontains(aws_s3_bucket_policy.door_logs.policy, "elasticloadbalancing:us-east-2:111122223333:loadbalancer/*")
    error_message = "Only the deploy role deletes the front door's logs, and only this account's load balancer adds to them."
  }
  assert {
    condition     = aws_route53_zone.site.name == "team.example.com" && aws_route53_zone.site.force_destroy && contains(aws_route53_record.issuers.records, "0 issue \"amazon.com\"") && one(aws_route53_record.site.alias).name == aws_lb.door.dns_name && aws_route53_record.certificate.name == "_a.team.example.com."
    error_message = "The domain's own zone names Amazon as its only issuer, proves the certificate and holds the address."
  }
  assert {
    condition     = !aws_instance.server.disable_api_termination && aws_instance.server.root_block_device[0].delete_on_termination && !aws_lb.door.enable_deletion_protection && aws_s3_bucket.backups.force_destroy && aws_backup_vault.daily.force_destroy && aws_cognito_user_pool.people.deletion_protection == "INACTIVE"
    error_message = "One destroy has to remove a rehearsal."
  }
  assert {
    condition     = alltrue([for s in aws_secretsmanager_secret.server : s.recovery_window_in_days == 0])
    error_message = "A rehearsal's secrets go at once."
  }
  assert {
    condition     = alltrue([for n in concat([aws_s3_bucket.backups.bucket, aws_s3_bucket.ledger.bucket, aws_s3_bucket.door_logs.bucket, aws_cognito_user_pool_domain.people.domain, aws_backup_vault.daily.name], [for s in aws_secretsmanager_secret.server : s.name], [for g in aws_cloudwatch_log_group.logs : g.name]) : strcontains(n, "a1b2c3")])
    error_message = "A name AWS holds on to has to change with each build."
  }
  assert {
    condition     = jsondecode(aws_ssm_parameter.settings.value).env.AMUX_OWNER_EMAILS == "owner@example.com,second@example.com" && jsondecode(aws_ssm_parameter.settings.value).env.AMUX_ALB_ISSUER == "https://cognito-idp.us-east-2.amazonaws.com/us-east-2_abc" && jsondecode(aws_ssm_parameter.settings.value).env.AMUX_UPDATES == "pinned"
    error_message = "bootstrap.sh reads these by name and form."
  }
  assert {
    condition     = length(aws_ssm_parameter.settings.value) < 4096
    error_message = "A standard parameter holds 4 KB."
  }
  assert {
    condition     = !strcontains(base64decode(aws_instance.server.user_data_base64), "example.com") && length(base64decode(aws_instance.server.user_data_base64)) < 16384
    error_message = "user_data can be read by anyone who can describe the instance."
  }
  assert {
    condition     = one(aws_s3_bucket_object_lock_configuration.ledger.rule).default_retention[0].mode == "COMPLIANCE" && one(aws_s3_bucket_object_lock_configuration.ledger.rule).default_retention[0].days == 1 && one(aws_s3_bucket_object_lock_configuration.backups.rule).default_retention[0].mode == "GOVERNANCE" && aws_backup_vault_lock_configuration.daily.changeable_for_days == 3
    error_message = "A rehearsal has every lock, at the shortest time AWS allows."
  }
  assert {
    condition     = jsondecode(aws_ssm_parameter.settings.value).env.AMUX_ALB_CIDRS == "10.40.0.0/24,10.40.1.0/24" && jsondecode(aws_ssm_parameter.settings.value).env.AMUX_EGRESS_DOMAINS == "api.anthropic.com" && contains(aws_route53_resolver_firewall_domain_list.allowed.domains, "ghcr.io") && !contains(aws_route53_resolver_firewall_domain_list.allowed.domains, "graph.microsoft.com")
    error_message = "bootstrap.sh takes the load balancer's two networks and the workers' short outbound list. Only root's names include the package hosts."
  }
  assert {
    condition     = length([for r in aws_wafv2_web_acl.door.rule : r if r.name == "rate-sign"]) == 1 && length([for r in aws_wafv2_web_acl.door.rule : r if r.name == "rate-work-orders"]) == 0
    error_message = "Signing has a limit of its own. Work orders get one when their path is known."
  }
  assert {
    condition     = length(aws_iam_role.staff) == 0 && length(aws_s3_bucket_replication_configuration.customer_copy) == 0
    error_message = "Staff access and the customer's own copy are off until asked for."
  }
}

run "live" {
  variables { environment = "live" }
  assert {
    condition     = !aws_route53_zone.site.force_destroy && aws_instance.server.disable_api_termination && !aws_instance.server.root_block_device[0].delete_on_termination && aws_lb.door.enable_deletion_protection && !aws_s3_bucket.backups.force_destroy && !aws_backup_vault.daily.force_destroy && aws_backup_vault_lock_configuration.daily.min_retention_days == 7 && one(aws_s3_bucket_object_lock_configuration.backups.rule).default_retention[0].days == 30 && one(aws_s3_bucket_object_lock_configuration.backups.rule).default_retention[0].mode == "COMPLIANCE" && one(aws_s3_bucket_object_lock_configuration.ledger.rule).default_retention[0].days == 400 && aws_cognito_user_pool.people.deletion_protection == "ACTIVE"
    error_message = "A live server keeps every protection."
  }
}

run "staff_and_work_orders" {
  variables {
    staff           = { dana = { principal = "arn:aws:iam::111122223333:user/dana" }, lee = { principal = "arn:aws:iam::111122223333:user/lee", root = true } }
    work_order_path = "/pub/0123456789abcdef0123456789abcdef/api/work-orders"
  }
  assert {
    condition     = aws_iam_role.staff["dana"].tags["SSMSessionRunAs"] == "dana" && !strcontains(aws_iam_role_policy.staff["dana"].policy, "ssm:SendCommand") && strcontains(aws_iam_role_policy.staff["lee"].policy, "ssm:SendCommand")
    error_message = "Each person is their own Linux user, and only the ones named may run the root document."
  }
  assert {
    condition     = jsondecode(aws_ssm_parameter.settings.value).env.AMUX_STAFF_USERS == "dana,lee"
    error_message = "bootstrap.sh makes the Linux users."
  }
  assert {
    condition     = length([for r in aws_wafv2_web_acl.door.rule : r if r.name == "rate-work-orders"]) == 1
    error_message = "The work-order route has a limit of its own."
  }
}

run "a_staff_name_the_server_already_uses" {
  command = plan
  variables { staff = { amux = { principal = "arn:aws:iam::111122223333:user/dana" } } }
  expect_failures = [var.staff]
}

run "company_sign_in" {
  variables {
    company_sign_in = { type = "OIDC", name = "Company", second_factor_confirmed = true, issuer = "https://login.example.com/v2.0", client_id = "abc", client_secret_stored = true, email_domains = ["example.com"] }
  }
  assert {
    condition     = strcontains(aws_cloudformation_stack.sign_in.template_body, "{{resolve:secretsmanager:") && jsondecode(aws_cloudformation_stack.sign_in.template_body).Resources.Client.Properties.SupportedIdentityProviders == ["COGNITO", "Company"]
    error_message = "The provider's secret is a reference, and people may sign in either way."
  }
}

run "company_sign_in_before_its_secret_is_stored" {
  command = plan
  variables {
    company_sign_in = { type = "OIDC", name = "Company", second_factor_confirmed = true, issuer = "https://login.example.com/v2.0", client_id = "abc", email_domains = ["example.com"] }
  }
  assert {
    condition     = length(aws_secretsmanager_secret.company_sign_in) == 1 && !strcontains(aws_cloudformation_stack.sign_in.template_body, "UserPoolIdentityProvider")
    error_message = "the first apply makes the place for the secret and leaves the sign-in as it was"
  }
}

run "company_sign_in_for_any_address" {
  command = plan
  variables {
    company_sign_in = { type = "SAML", name = "Company", second_factor_confirmed = true, metadata_url = "https://login.example.com/metadata" }
  }
  expect_failures = [var.company_sign_in]
}

run "company_sign_in_without_a_second_factor" {
  command = plan
  variables {
    company_sign_in = { type = "SAML", name = "Company", second_factor_confirmed = false, metadata_url = "https://login.example.com/metadata" }
  }
  expect_failures = [var.company_sign_in]
}

run "an_image_by_tag" {
  command = plan
  variables { amux_image = "ghcr.io/mixpeek/amux:latest" }
  expect_failures = [var.amux_image]
}

run "someone_other_than_the_deploy_role" {
  command = plan
  override_data {
    target = data.aws_caller_identity.me
    values = { arn = "arn:aws:iam::111122223333:user/admin" }
  }
  expect_failures = [aws_s3_bucket_policy.backups]
}
run "the_person_at_amux" {
  override_resource {
    target = aws_iam_role.support
    values = { arn = "arn:aws:iam::111122223333:role/support" }
  }
  variables {
    amux_support = { email = "Eve@vendor.example", principal = "arn:aws:iam::999999999999:user/eve", session_name = "eve" }
  }
  assert {
    condition     = alltrue([for r in aws_iam_role.support : r.max_session_duration == 3600 && r.permissions_boundary != null && strcontains(r.assume_role_policy, "\"aws:MultiFactorAuthPresent\":\"true\"") && strcontains(r.assume_role_policy, "user/eve")])
    error_message = "Both roles: one named person, a second factor, an hour, and the boundary."
  }
  assert {
    condition     = strcontains(aws_iam_role.support["emergency"].assume_role_policy, "aws:RequestTag/reason") && !strcontains(aws_iam_role.support["look"].assume_role_policy, "TagSession")
    error_message = "The emergency role asks why."
  }
  assert {
    condition     = strcontains(jsondecode(aws_ssm_parameter.settings.value).env.AMUX_MEMBERS, "eve@vendor.example:global") && startswith(jsondecode(aws_ssm_parameter.settings.value).env.AMUX_SUPPORT, "eve@vendor.example ") && !strcontains(jsondecode(aws_ssm_parameter.settings.value).env.AMUX_OWNER_EMAILS, "vendor.example")
    error_message = "The customer sees them as a member, and they are no owner."
  }
}

run "nobody_at_amux_by_default" {
  command = plan
  assert {
    condition     = length(aws_iam_role.support) == 0 && length(aws_cognito_user.support) == 0 && length(aws_cloudwatch_event_rule.support) == 0
    error_message = "Without the customer's agreement there is no such access."
  }
}

run "a_whole_account_as_the_person_at_amux" {
  command = plan
  variables { amux_support = { email = "eve@vendor.example", principal = "arn:aws:iam::999999999999:root", session_name = "eve" } }
  expect_failures = [var.amux_support]
}

run "the_person_at_amux_as_an_owner" {
  command = plan
  variables {
    owner_emails = ["eve@vendor.example"]
    amux_support = { email = "eve@vendor.example", principal = "arn:aws:iam::999999999999:user/eve", session_name = "eve" }
  }
  expect_failures = [var.amux_support]
}
