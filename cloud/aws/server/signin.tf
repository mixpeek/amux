# ── Cognito: AWS checks who someone is before anything reaches the server ──

locals {
  site = "https://${var.domain}"
  # How long a password somebody else made works. The pool, its email and amux's own page all say this one.
  password_days = 3
  issuer        = "https://cognito-idp.${var.region}.amazonaws.com/${aws_cognito_user_pool.people.id}"
  callback      = ["${local.site}/oauth2/idpresponse", "${local.site}:8443/oauth2/idpresponse"]
}

resource "aws_cognito_user_pool" "people" {
  name                     = var.name
  user_pool_tier           = "PLUS" # refusing passwords known from breaches is a Plus feature
  deletion_protection      = local.live ? "ACTIVE" : "INACTIVE"
  username_attributes      = ["email"]
  auto_verified_attributes = ["email"]
  mfa_configuration        = "ON"

  username_configuration { case_sensitive = false }
  software_token_mfa_configuration { enabled = true } # the only second factor: no SMS, no email code
  sign_in_policy { allowed_first_auth_factors = ["PASSWORD"] }
  admin_create_user_config {
    allow_admin_create_user_only = true
    # Sent when a person is added and when their sign-in is made anew (people.py). Cognito puts the two in the braces in.
    invite_message_template {
      email_subject = "Your sign-in for ${var.domain}"
      email_message = replace(templatefile("${path.module}/invite.html.tftpl", { domain = var.domain, days = local.password_days }), "\n", "")
      sms_message   = "Your username is {username} and your password is {####}"
    }
  }
  # Sent for "Forgot your password".
  verification_message_template {
    default_email_option = "CONFIRM_WITH_CODE"
    email_subject        = "Your code for ${var.domain}"
    email_message        = replace(templatefile("${path.module}/reset.html.tftpl", { domain = var.domain }), "\n", "")
  }
  user_pool_add_ons { advanced_security_mode = "ENFORCED" }
  # An address changes only once its new owner has confirmed it: the email is who amux takes the person to be.
  user_attribute_update_settings { attributes_require_verification_before_update = ["email"] }

  password_policy {
    minimum_length                   = 14
    require_lowercase                = true
    require_uppercase                = true
    require_numbers                  = true
    require_symbols                  = true
    password_history_size            = 5
    temporary_password_validity_days = local.password_days
  }

  account_recovery_setting {
    recovery_mechanism {
      name     = "verified_email" # a reset still asks for the authenticator code
      priority = 1
    }
  }

  schema {
    name                = "email"
    attribute_data_type = "String"
    required            = true
    mutable             = true
    string_attribute_constraints {
      min_length = 3
      max_length = 254
    }
  }
}

resource "aws_cognito_risk_configuration" "people" {
  user_pool_id = aws_cognito_user_pool.people.id
  compromised_credentials_risk_configuration {
    event_filter = ["SIGN_IN", "PASSWORD_CHANGE", "SIGN_UP"]
    actions { event_action = "BLOCK" }
  }
}

resource "aws_cognito_log_delivery_configuration" "people" {
  user_pool_id = aws_cognito_user_pool.people.id
  log_configurations {
    event_source = "userAuthEvents"
    log_level    = "INFO"
    cloud_watch_logs_configuration { log_group_arn = aws_cloudwatch_log_group.logs["sign-in"].arn }
  }
  depends_on = [aws_cloudwatch_log_resource_policy.delivery]
}

resource "aws_cognito_user_pool_domain" "people" {
  domain                = local.build # every customer of AWS shares these names
  user_pool_id          = aws_cognito_user_pool.people.id
  managed_login_version = 2
}

locals {
  # With OIDC the provider's secret has to be in Secrets Manager before Cognito can be told of the provider, and the first
  # apply is what makes the place for it. Until client_secret_stored says it is there, people sign in as before.
  company = try(var.company_sign_in.type, "") == "OIDC" && !try(var.company_sign_in.client_secret_stored, false) ? null : var.company_sign_in
}

# The load balancer's client, and the customer's own sign-in when there is one. CloudFormation makes them because
# Terraform's resources would write both secrets into the state file. Its outputs name only the client's id, and the
# provider's secret is read from Secrets Manager by reference.
resource "aws_cloudformation_stack" "sign_in" {
  name = "${var.name}-sign-in"
  template_body = jsonencode({
    AWSTemplateFormatVersion = "2010-09-09"
    Description              = "The load balancer's Cognito client. Managed by Terraform (cloud/aws/server/signin.tf)."
    Resources = merge(
      {
        Client = merge({
          Type = "AWS::Cognito::UserPoolClient"
          Properties = {
            UserPoolId                      = aws_cognito_user_pool.people.id
            ClientName                      = "load-balancer"
            GenerateSecret                  = true
            AllowedOAuthFlows               = ["code"]
            AllowedOAuthFlowsUserPoolClient = true
            # Never aws.cognito.signin.user.admin: with it a person could change their own email, which is their identity here.
            AllowedOAuthScopes                       = ["openid", "email"]
            CallbackURLs                             = local.callback
            LogoutURLs                               = ["${local.site}/"]
            SupportedIdentityProviders               = concat(["COGNITO"], local.company == null ? [] : [local.company.name])
            ExplicitAuthFlows                        = ["ALLOW_REFRESH_TOKEN_AUTH"] # no password sign-in except on Cognito's own page
            PreventUserExistenceErrors               = "ENABLED"
            EnableTokenRevocation                    = true
            AccessTokenValidity                      = 15 # how long a signed-out or removed person can still be let through
            IdTokenValidity                          = 15
            RefreshTokenValidity                     = var.session_hours
            TokenValidityUnits                       = { AccessToken = "minutes", IdToken = "minutes", RefreshToken = "hours" }
            ReadAttributes                           = ["email", "email_verified"]
            WriteAttributes                          = ["email"] # Cognito insists, because the pool requires it
            EnablePropagateAdditionalUserContextData = false
          }
        }, local.company == null ? {} : { DependsOn = "Company" })
      },
      local.company == null ? {} : {
        Company = {
          Type = "AWS::Cognito::UserPoolIdentityProvider"
          Properties = {
            UserPoolId     = aws_cognito_user_pool.people.id
            ProviderName   = local.company.name
            ProviderType   = local.company.type
            IdpIdentifiers = local.company.email_domains
            # The door admits a verified address only, and Cognito calls a mapped one unverified unless the provider says so.
            AttributeMapping = { email = local.company.email_claim, email_verified = local.company.email_verified_claim }
            ProviderDetails = local.company.type == "SAML" ? {
              MetadataURL = local.company.metadata_url
              IDPSignout  = "true"
              } : {
              oidc_issuer               = local.company.issuer
              client_id                 = local.company.client_id
              client_secret             = "{{resolve:secretsmanager:${aws_secretsmanager_secret.company_sign_in[0].arn}:SecretString}}"
              authorize_scopes          = "openid email profile"
              attributes_request_method = "GET"
            }
          }
        }
      },
    )
    Outputs = { ClientId = { Value = { Ref = "Client" } } }
  })
}

locals {
  client_id  = aws_cloudformation_stack.sign_in.outputs["ClientId"]
  sign_in    = "https://${aws_cognito_user_pool_domain.people.domain}.auth.${var.region}.amazoncognito.com"
  logout_url = "${local.sign_in}/logout?client_id=${local.client_id}&logout_uri=${urlencode("${local.site}/")}"
}

resource "aws_cognito_managed_login_branding" "people" {
  user_pool_id = aws_cognito_user_pool.people.id
  client_id    = local.client_id
  # amux's own sign-in page (cloud/desktop/door.py draws the same one): made by signin-look/make.py.
  settings = file("${path.module}/signin-look/look.json")
  dynamic "asset" {
    for_each = { LIGHT = "logo-light.svg", DARK = "logo-dark.svg" }
    content {
      category   = "FORM_LOGO"
      color_mode = asset.key
      extension  = "SVG"
      bytes      = filebase64("${path.module}/signin-look/${asset.value}")
    }
  }
  asset {
    category   = "FAVICON_SVG"
    color_mode = "DYNAMIC"
    extension  = "SVG"
    bytes      = filebase64("${path.module}/signin-look/favicon.svg")
  }
}
