output "name_servers" {
  description = "The parent domain's one record: NS for the domain, with these four names, unproxied. Nothing else about the domain is set there."
  value       = aws_route53_zone.site.name_servers
}

output "secret_arns" {
  description = "Where the values go. stack.py prints the commands."
  value       = merge({ for k, s in aws_secretsmanager_secret.server : k => s.arn }, { for s in aws_secretsmanager_secret.company_sign_in : "company-sign-in" => s.arn })
}

output "company_callback" {
  description = "What the customer registers with their identity provider."
  value = {
    oidc_redirect_uri = "${local.sign_in}/oauth2/idpresponse"
    saml_acs_url      = "${local.sign_in}/saml2/idpresponse"
    saml_entity_id    = "urn:amazon:cognito:sp:${aws_cognito_user_pool.people.id}"
  }
}

output "log_groups" {
  description = "stack.py delete looks for these again afterwards: a late delivery can bring one back."
  value       = [for g in aws_cloudwatch_log_group.logs : g.name]
}

output "user_pool_id" { value = aws_cognito_user_pool.people.id }

output "client_id" { value = local.client_id }

output "issuer" { value = local.issuer }

output "logout_url" { value = local.logout_url }

output "load_balancer_arn" { value = aws_lb.door.arn }

output "instance_id" { value = aws_instance.server.id }

output "backup_bucket" { value = aws_s3_bucket.backups.id }

output "backup_vault" { value = aws_backup_vault.daily.name }

output "backup_role_arn" { value = aws_iam_role.backup.arn }

output "staff_role_arns" { value = { for k, r in aws_iam_role.staff : k => r.arn } }

output "ledger_bucket" { value = aws_s3_bucket.ledger.id }

output "documents" { value = { apply = aws_ssm_document.apply.name, update = aws_ssm_document.update.name, export = aws_ssm_document.export.name, root = aws_ssm_document.root.name } }

output "vpc_id" { value = aws_vpc.main.id }
