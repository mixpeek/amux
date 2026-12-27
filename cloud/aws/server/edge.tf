# ── the address ────────────────────────────────────────────────────────────
# The domain has a DNS zone of its own, in this account. The parent domain hands it over with one NS record, made by hand,
# and everything under it is made here: who may issue its certificates, the proof AWS renews them by, and the address.
# A CNAME at the parent can't do this. It allows no CAA record beside it, so AWS would follow the parent's own list of
# issuers, and refuse when Amazon is not on it.

resource "aws_route53_zone" "site" {
  name          = var.domain
  comment       = "amux ${var.name}"
  force_destroy = !local.live
}

resource "aws_route53_record" "issuers" {
  zone_id = aws_route53_zone.site.zone_id
  name    = var.domain
  type    = "CAA"
  ttl     = 300
  records = ["0 issue \"amazon.com\"", "0 issuewild \";\""]
}

locals {
  proof = one(aws_acm_certificate.site.domain_validation_options) # one name, one record
}

resource "aws_route53_record" "certificate" {
  zone_id         = aws_route53_zone.site.zone_id
  name            = local.proof.resource_record_name
  type            = local.proof.resource_record_type
  ttl             = 300
  records         = [local.proof.resource_record_value]
  allow_overwrite = true
}

resource "aws_route53_record" "site" {
  zone_id = aws_route53_zone.site.zone_id
  name    = var.domain
  type    = "A"
  alias {
    name                   = aws_lb.door.dns_name
    zone_id                = aws_lb.door.zone_id
    evaluate_target_health = false
  }
}

# ── the certificate ────────────────────────────────────────────────────────

resource "aws_acm_certificate" "site" {
  domain_name       = var.domain
  validation_method = "DNS"
  lifecycle { create_before_destroy = true }
}

resource "aws_acm_certificate_validation" "site" {
  certificate_arn         = aws_acm_certificate.site.arn
  validation_record_fqdns = [aws_route53_record.certificate.fqdn]
  depends_on              = [aws_route53_record.issuers]
  timeouts { create = "30m" }
}

# ── the load balancer ──────────────────────────────────────────────────────

resource "aws_lb" "door" {
  name                                        = var.name
  load_balancer_type                          = "application"
  internal                                    = false
  subnets                                     = aws_subnet.public[*].id
  security_groups                             = [aws_security_group.door.id]
  enable_deletion_protection                  = local.live
  drop_invalid_header_fields                  = true
  desync_mitigation_mode                      = "strictest"
  preserve_host_header                        = true # the apps' origin is host:8443, and amux builds its links from Host
  enable_waf_fail_open                        = false
  enable_tls_version_and_cipher_suite_headers = false
  idle_timeout                                = 300 # amux's live streams say something every 10 seconds
  access_logs {
    bucket  = aws_s3_bucket.door_logs.id
    prefix  = "requests"
    enabled = true
  }
  connection_logs {
    bucket  = aws_s3_bucket.door_logs.id
    prefix  = "connections"
    enabled = true
  }
  depends_on = [aws_s3_bucket_policy.door_logs, aws_internet_gateway.main]
}

resource "aws_lb_target_group" "server" {
  for_each             = { site = 443, apps = 8443 }
  name                 = "${var.name}-${each.key}"
  port                 = each.value
  protocol             = "HTTPS" # encrypted again on this last hop; a load balancer never checks the certificate it finds there
  vpc_id               = aws_vpc.main.id
  target_type          = "instance"
  deregistration_delay = 30
  health_check {
    protocol            = "HTTPS"
    port                = "443" # both ports are one Caddy, and only this one has a health page
    path                = "/_door/health"
    matcher             = "200"
    interval            = 15
    timeout             = 10
    healthy_threshold   = 2
    unhealthy_threshold = 3
  }
}

resource "aws_lb_target_group_attachment" "server" {
  for_each         = aws_lb_target_group.server
  target_group_arn = each.value.arn
  target_id        = aws_instance.server.id
}

resource "aws_lb_listener" "http" {
  load_balancer_arn = aws_lb.door.arn
  port              = 80
  protocol          = "HTTP"
  default_action {
    type = "redirect"
    redirect {
      port        = "443"
      protocol    = "HTTPS"
      status_code = "HTTP_301"
    }
  }
}

# Whatever no rule below names needs a signed-in person.
resource "aws_lb_listener" "https" {
  for_each                                                     = { site = 443, apps = 8443 }
  load_balancer_arn                                            = aws_lb.door.arn
  port                                                         = each.value
  protocol                                                     = "HTTPS"
  ssl_policy                                                   = "ELBSecurityPolicy-TLS13-1-2-Res-PQ-2025-09" # 1.3 and 1.2, forward secrecy only
  certificate_arn                                              = aws_acm_certificate_validation.site.certificate_arn
  routing_http_response_server_enabled                         = false
  routing_http_response_strict_transport_security_header_value = "max-age=31536000"

  default_action {
    type  = "authenticate-cognito"
    order = 1
    authenticate_cognito {
      user_pool_arn       = aws_cognito_user_pool.people.arn
      user_pool_client_id = local.client_id
      user_pool_domain    = aws_cognito_user_pool_domain.people.domain
      scope               = "openid email"
      session_timeout     = var.session_hours * 3600
      # A new session always asks for the password and the code. Cognito keeps a cookie of its own for an hour, which let a
      # browser straight back in after its owner had signed out everywhere (measured 2026-12-26).
      authentication_request_extra_params = { prompt = "login" }
      on_unauthenticated_request          = "authenticate"
    }
  }
  default_action {
    type             = "forward"
    order            = 2
    target_group_arn = aws_lb_target_group.server[each.key].arn
  }
  depends_on = [aws_vpc_security_group_egress_rule.door_to_cognito, aws_cognito_managed_login_branding.people]
}

# The only paths a stranger's request reaches the server on: public links, and /a/<id>, the short form amux shows and copies,
# which the server answers with a redirect to /pub/<id>. The same expression as cloud/desktop/caddy-public-links.caddy,
# which checks it again on the server. A path pattern can't say this: a rule holds five wildcards at most and an id is 32
# characters, so /pub/* would be the closest, and that is open to every name under /pub/.
resource "aws_lb_listener_rule" "public" {
  listener_arn = aws_lb_listener.https["site"].arn
  priority     = 10
  condition {
    path_pattern { regex_values = ["^/(pub/([0-9a-f]{32}|sign)|a/[0-9a-f]{32})(/.*)?$"] }
  }
  action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.server["site"].arn
  }
}

# The dashboard's own calls get a 401 it can act on, where a redirect to another site would only fail in the background.
resource "aws_lb_listener_rule" "api" {
  listener_arn = aws_lb_listener.https["site"].arn
  priority     = 20
  condition {
    path_pattern { values = ["/api/*"] }
  }
  action {
    type  = "authenticate-cognito"
    order = 1
    authenticate_cognito {
      user_pool_arn                       = aws_cognito_user_pool.people.arn
      user_pool_client_id                 = local.client_id
      user_pool_domain                    = aws_cognito_user_pool_domain.people.domain
      scope                               = "openid email"
      session_timeout                     = var.session_hours * 3600
      authentication_request_extra_params = { prompt = "login" }
      on_unauthenticated_request          = "deny"
    }
  }
  action {
    type             = "forward"
    order            = 2
    target_group_arn = aws_lb_target_group.server["site"].arn
  }
}

# ── the web firewall ───────────────────────────────────────────────────────

locals {
  managed_rules = {
    AWSManagedRulesAmazonIpReputationList = []
    AWSManagedRulesCommonRuleSet          = var.waf_count_only
    AWSManagedRulesKnownBadInputsRuleSet  = []
    AWSManagedRulesLinuxRuleSet           = []
  }
  managed_order = ["AWSManagedRulesAmazonIpReputationList", "AWSManagedRulesCommonRuleSet", "AWSManagedRulesKnownBadInputsRuleSet", "AWSManagedRulesLinuxRuleSet"]
}

resource "aws_wafv2_web_acl" "door" {
  name  = var.name
  scope = "REGIONAL"
  default_action {
    allow {}
  }

  # The load balancer adds these three after it has checked a sign-in, and leaves a visitor's own copies alone on the
  # paths that need none. No browser has a reason to send one.
  rule {
    name     = "forged-identity"
    priority = 0
    action {
      block {}
    }
    statement {
      or_statement {
        dynamic "statement" {
          for_each = ["x-amzn-oidc-data", "x-amzn-oidc-identity", "x-amzn-oidc-accesstoken"]
          content {
            size_constraint_statement {
              comparison_operator = "GT"
              size                = 0
              field_to_match {
                single_header { name = statement.value }
              }
              text_transformation {
                priority = 0
                type     = "NONE"
              }
            }
          }
        }
      }
    }
    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "forged-identity"
      sampled_requests_enabled   = true
    }
  }

  rule {
    name     = "rate-public"
    priority = 1
    action {
      block {}
    }
    statement {
      rate_based_statement {
        limit                 = var.public_rate_limit
        evaluation_window_sec = 300
        aggregate_key_type    = "IP"
        scope_down_statement {
          byte_match_statement {
            positional_constraint = "STARTS_WITH"
            search_string         = "/pub/"
            field_to_match {
              uri_path {}
            }
            text_transformation {
              priority = 0
              type     = "URL_DECODE"
            }
            text_transformation {
              priority = 1
              type     = "NORMALIZE_PATH"
            }
            text_transformation {
              priority = 2
              type     = "LOWERCASE"
            }
          }
        }
      }
    }
    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "rate-public"
      sampled_requests_enabled   = true
    }
  }

  rule {
    name     = "rate-all"
    priority = 2
    action {
      block {}
    }
    statement {
      rate_based_statement {
        limit                 = var.rate_limit
        evaluation_window_sec = 300
        aggregate_key_type    = "IP"
      }
    }
    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "rate-all"
      sampled_requests_enabled   = true
    }
  }

  rule {
    name     = "rate-sign"
    priority = 3
    action {
      block {}
    }
    statement {
      rate_based_statement {
        limit                 = var.sign_rate_limit
        evaluation_window_sec = 300
        aggregate_key_type    = "IP"
        scope_down_statement {
          byte_match_statement {
            positional_constraint = "STARTS_WITH"
            search_string         = "/pub/sign"
            field_to_match {
              uri_path {}
            }
            text_transformation {
              priority = 0
              type     = "URL_DECODE"
            }
            text_transformation {
              priority = 1
              type     = "NORMALIZE_PATH"
            }
          }
        }
      }
    }
    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "rate-sign"
      sampled_requests_enabled   = true
    }
  }

  dynamic "rule" {
    for_each = var.work_order_path == "" ? [] : [1]
    content {
      name     = "rate-work-orders"
      priority = 4
      action {
        block {}
      }
      statement {
        rate_based_statement {
          limit                 = var.work_order_rate_limit
          evaluation_window_sec = 300
          aggregate_key_type    = "IP"
          scope_down_statement {
            byte_match_statement {
              positional_constraint = "STARTS_WITH"
              search_string         = var.work_order_path
              field_to_match {
                uri_path {}
              }
              text_transformation {
                priority = 0
                type     = "URL_DECODE"
              }
              text_transformation {
                priority = 1
                type     = "NORMALIZE_PATH"
              }
            }
          }
        }
      }
      visibility_config {
        cloudwatch_metrics_enabled = true
        metric_name                = "rate-work-orders"
        sampled_requests_enabled   = true
      }
    }
  }

  dynamic "rule" {
    for_each = local.managed_order
    content {
      name     = rule.value
      priority = 10 + rule.key
      override_action {
        none {}
      }
      statement {
        managed_rule_group_statement {
          vendor_name = "AWS"
          name        = rule.value
          dynamic "rule_action_override" {
            for_each = local.managed_rules[rule.value]
            content {
              name = rule_action_override.value
              action_to_use {
                count {}
              }
            }
          }
        }
      }
      visibility_config {
        cloudwatch_metrics_enabled = true
        metric_name                = rule.value
        sampled_requests_enabled   = true
      }
    }
  }

  visibility_config {
    cloudwatch_metrics_enabled = true
    metric_name                = var.name
    sampled_requests_enabled   = true
  }
}

resource "aws_wafv2_web_acl_association" "door" {
  resource_arn = aws_lb.door.arn
  web_acl_arn  = aws_wafv2_web_acl.door.arn
}

resource "aws_wafv2_web_acl_logging_configuration" "door" {
  resource_arn            = aws_wafv2_web_acl.door.arn
  log_destination_configs = [aws_cloudwatch_log_group.logs["waf"].arn]
  dynamic "redacted_fields" {
    for_each = ["cookie", "authorization", "x-amzn-oidc-data"]
    content {
      single_header { name = redacted_fields.value }
    }
  }
  depends_on = [aws_cloudwatch_log_resource_policy.delivery]
}
