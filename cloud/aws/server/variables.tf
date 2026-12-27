variable "account_id" {
  description = "The 12-digit id of the account. Any other account is refused."
  type        = string
  validation {
    condition     = can(regex("^[0-9]{12}$", var.account_id))
    error_message = "account_id is 12 digits."
  }
}

variable "region" {
  description = "The one region everything runs in."
  type        = string
  default     = "us-east-2"
}

variable "name" {
  description = "This server's name, at the start of every resource's name and of its Cognito sign-in address."
  type        = string
  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,18}[a-z0-9]$", var.name)) && !can(regex("aws|amazon|cognito", var.name))
    error_message = "name is 3 to 20 lowercase letters, digits and dashes, and Cognito refuses aws, amazon and cognito in it."
  }
}

variable "environment" {
  description = "live: nothing here can be deleted without first turning the protections off. rehearsal: one destroy removes it all."
  type        = string
  validation {
    condition     = contains(["rehearsal", "live"], var.environment)
    error_message = "environment is rehearsal or live."
  }
}

variable "protect_server" {
  description = "Refuse to end the server by mistake, in a rehearsal too. A live one always does."
  type        = bool
  default     = false
}

variable "domain" {
  description = "The address people open, for example team.example.com."
  type        = string
  validation {
    condition     = can(regex("^[a-z0-9-]+(\\.[a-z0-9-]+)+$", var.domain)) # Cognito refuses capitals in a callback address
    error_message = "domain is a lowercase host name."
  }
}

variable "deploy_role_arn" {
  description = "The only role that may erase a kept backup. stack.py passes it from the bootstrap stack."
  type        = string
}

variable "boundary_arn" {
  description = "The permission boundary every role here carries. stack.py passes it from the bootstrap stack."
  type        = string
}

variable "alert_topic_arn" {
  description = "../account's alert_topic_arn. stack.py passes it."
  type        = string
}

# ── what runs on it ──
variable "amux_commit" {
  description = "The full commit of the amux repository the setup scripts come from."
  type        = string
  validation {
    condition     = can(regex("^[0-9a-f]{40}$", var.amux_commit))
    error_message = "amux_commit is a full 40-character commit, never a branch."
  }
}

variable "amux_image" {
  description = "The amux image, by digest."
  type        = string
  validation {
    condition     = can(regex("^[a-z0-9./-]+@sha256:[0-9a-f]{64}$", var.amux_image))
    error_message = "amux_image ends in @sha256:<64 hex>: a tag can change under the server."
  }
}

variable "amux_repo" {
  description = "Where amux_commit is fetched from, over HTTPS."
  type        = string
  default     = "https://github.com/mixpeek/amux.git"
}

variable "owner_emails" {
  description = "People with owner rights in amux. Each also needs a Cognito account."
  type        = list(string)
}

variable "members" {
  description = "AMUX_MEMBERS for cloud/desktop/bootstrap.sh, passed through as it is."
  type        = string
  default     = ""
}

# ── the machine ──
variable "ami_id" {
  description = "The image it starts from: Ubuntu 24.04 (README.md has the lookup), or a backup's image when restoring."
  type        = string
  validation {
    condition     = can(regex("^ami-[0-9a-f]+$", var.ami_id))
    error_message = "ami_id is an ami- id."
  }
}

variable "restore_database_from" {
  description = "Restoring only: the instance id whose database copy to bring back. Empty keeps the image's own."
  type        = string
  default     = ""
}

variable "restore_database_at" {
  description = "Restoring only: the minute to restore to (2027-01-31T14:05:00Z). Empty means the newest copy."
  type        = string
  default     = ""
}

variable "instance_type" {
  type    = string
  default = "t3.xlarge"
}

variable "disk_gb" {
  type    = number
  default = 100
}

# ── network ──
variable "vpc_cidr" {
  type    = string
  default = "10.40.0.0/20"
}

variable "allowed_cidrs" {
  description = "Who may reach the front door at all. The sign-in applies either way."
  type        = list(string)
  default     = ["0.0.0.0/0"]
}

variable "dns_block_lists" {
  description = "AWS's managed DNS Firewall lists by id. The ids are per region: these are us-east-2's (aws route53resolver list-firewall-domain-lists)."
  type        = map(string)
  default = {
    malware    = "rslvr-fdl-19f9b4c730a14748"
    botnet     = "rslvr-fdl-3c30dcb4c50b4401"
    guardduty  = "rslvr-fdl-996a2e1ce1314abb"
    aggregated = "rslvr-fdl-bbc798062d594728"
  }
}

variable "egress_domains" {
  description = "The only names the server can look up. The AI workers get a much shorter list, worker_domains: these are for root, which installs, updates, backs up and reports. *. in front covers every name below, not the name itself."
  type        = list(string)
  default = [
    "api.anthropic.com",
    # amux's source, its signed image, and the pinned tools the setup scripts download
    "github.com", "api.github.com", "codeload.github.com", "raw.githubusercontent.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com", "ghcr.io", "pkg-containers.githubusercontent.com",
    "tuf-repo-cdn.sigstore.dev", "rekor.sigstore.dev", "fulcio.sigstore.dev",
    # Ubuntu's packages, and the snap AWS's own agent updates through
    "us-east-2.ec2.archive.ubuntu.com", "archive.ubuntu.com", "security.ubuntu.com", "api.snapcraft.io", "*.snapcraftcontent.com",
    # what cloud/desktop/bootstrap.sh installs: Caddy, Node, the coding agents, Chrome, and Cloudflare's address list
    "dl.cloudsmith.io", "deb.nodesource.com", "registry.npmjs.org", "dl.google.com", "www.cloudflare.com",
    # the AWS services this server uses. S3 is open by name; the network's S3 endpoint is what refuses other accounts' buckets
    "ssm.us-east-2.amazonaws.com", "ssmmessages.us-east-2.amazonaws.com", "ec2messages.us-east-2.amazonaws.com", "secretsmanager.us-east-2.amazonaws.com", "kms.us-east-2.amazonaws.com",
    "logs.us-east-2.amazonaws.com", "monitoring.us-east-2.amazonaws.com", "s3.us-east-2.amazonaws.com", "*.s3.us-east-2.amazonaws.com", "amazoncloudwatch-agent.s3.amazonaws.com",
    "cognito-idp.us-east-2.amazonaws.com", "iam.amazonaws.com", "guardduty-data.us-east-2.amazonaws.com", "inspector2-telemetry.us-east-2.api.aws", "public-keys.auth.elb.us-east-2.amazonaws.com", "*.us-east-2.compute.internal",
  ]
}

variable "worker_domains" {
  description = "The only hosts amux and its AI workers can reach, through the server's outbound proxy (AMUX_EGRESS_DOMAINS): the model provider, and what this customer's work needs, such as a mail provider. A host where anyone can post, a code host for one, is a way out for the customer's data."
  type        = list(string)
  default     = ["api.anthropic.com"]
}

variable "sharepoint_host" {
  description = "The customer's SharePoint, such as acme.sharepoint.com, when the Microsoft 365 connector is used (cloud/connectors). Empty without it."
  type        = string
  default     = ""
  validation {
    condition     = var.sharepoint_host == "" || can(regex("^[a-z0-9-]+\\.sharepoint\\.com$", var.sharepoint_host))
    error_message = "One SharePoint host in lowercase: acme.sharepoint.com."
  }
}

variable "sign_rate_limit" {
  description = "Requests from one address in five minutes on /pub/sign. Signing one document takes about 30."
  type        = number
  default     = 300
}

variable "work_order_path" {
  description = "Where another system pushes work orders, starting with /pub/. Empty until the app has one."
  type        = string
  default     = ""
  validation {
    condition     = var.work_order_path == "" || can(regex("^/pub/[0-9a-f]{32}/[a-z0-9/_-]+$", var.work_order_path))
    error_message = "work_order_path is /pub/<32 hex>/ and a path in lowercase."
  }
}

variable "work_order_rate_limit" {
  description = "Requests from one address in five minutes on work_order_path."
  type        = number
  default     = 100
}

variable "rate_limit" {
  description = "Requests from one address in five minutes before the WAF refuses it. One page load is about 100, and an office shares an address."
  type        = number
  default     = 10000
}

variable "public_rate_limit" {
  description = "The same for the pages that need no sign-in."
  type        = number
  default     = 1000
}

variable "waf_count_only" {
  description = "Rules in the AWS common set that record and do not block. Each reads a request in a way that refuses normal amux use: uploads, and messages that hold code."
  type        = list(string)
  default     = ["SizeRestrictions_BODY", "SizeRestrictions_Cookie_HEADER", "CrossSiteScripting_BODY", "GenericLFI_BODY", "GenericRFI_BODY", "EC2MetaDataSSRF_BODY"]
}

# ── sign-in ──
variable "session_hours" {
  type    = number
  default = 8
}

variable "company_sign_in" {
  description = <<-EOT
    The customer's own sign-in, off (null) by default. Cognito asks a federated person for no second factor, so
    second_factor_confirmed states that their identity provider requires one, and nothing is made without it.
    type OIDC needs issuer and client_id, and the client secret in the secret this stack makes for it. So it takes two
    applies: the first makes the secret, and client_secret_stored = true in the second turns the sign-in on.
    type SAML needs metadata_url.
    email_domains are the only addresses their provider may sign in. email_verified_claim is the claim in which it says the
    address is verified, and it has to be true. Microsoft Entra sends none by itself: with SAML, add a claim named
    email_verified with the constant value true.
  EOT
  type = object({
    type                    = string
    name                    = string
    second_factor_confirmed = bool
    email_domains           = optional(list(string), [])
    email_claim             = optional(string, "email")
    email_verified_claim    = optional(string, "email_verified")
    issuer                  = optional(string)
    client_id               = optional(string)
    client_secret_stored    = optional(bool, false)
    metadata_url            = optional(string)
  })
  default = null
  validation {
    condition     = var.company_sign_in == null ? true : contains(["OIDC", "SAML"], var.company_sign_in.type) && var.company_sign_in.second_factor_confirmed && can(regex("^[A-Za-z0-9]{3,32}$", var.company_sign_in.name))
    error_message = "type is OIDC or SAML, name is 3 to 32 letters and digits, and second_factor_confirmed must be true: the customer has to confirm their provider requires a second factor."
  }
  validation {
    condition     = var.company_sign_in == null ? true : length(var.company_sign_in.email_domains) > 0 && alltrue([for d in var.company_sign_in.email_domains : can(regex("^([a-z0-9-]+\\.)+[a-z]{2,}$", d))])
    error_message = "email_domains lists the domains, in lowercase, that their provider may sign people in for."
  }
  validation {
    condition     = var.company_sign_in == null ? true : (var.company_sign_in.type == "OIDC" ? var.company_sign_in.issuer != null && var.company_sign_in.client_id != null : var.company_sign_in.metadata_url != null)
    error_message = "OIDC needs issuer and client_id. SAML needs metadata_url."
  }
}

# ── people who look after it ──
variable "staff" {
  description = <<-EOT
    The people who may open a session on the server, by the Linux user each gets there. Every session is recorded under that
    name, and nobody has sudo. root = true also lets them send the <name>-root document, which logs what it runs before it
    runs it.
  EOT
  type        = map(object({ principal = string, root = optional(bool, false) }))
  default     = {}
  validation {
    condition     = alltrue([for u in keys(var.staff) : can(regex("^[a-z][a-z0-9-]{1,30}$", u)) && !contains(["amux", "amux-door", "root", "ubuntu", "caddy", "ssm-user", "proxy", "nobody"], u)])
    error_message = "A staff name is a Linux user of its own: 2 to 31 lowercase letters, digits and dashes, and not one the server already has."
  }
}

variable "amux_support" {
  description = <<-EOT
    The one person at amux who may reach this deployment, once the customer has agreed to it in writing. Null is nobody.
    They sign in to amux as a member the customer sees and can turn off, and may take one of two roles in this account from
    their own AWS identity (principal), with a second factor, under this session name. See support.tf.
  EOT
  type        = object({ email = string, principal = string, session_name = string })
  default     = null
  validation {
    condition     = var.amux_support == null ? true : can(regex("^[A-Za-z0-9._%+-]+@([a-z0-9-]+\\.)+[a-z]{2,24}$", var.amux_support.email)) && can(regex("^[A-Za-z0-9._-]{3,40}$", var.amux_support.session_name))
    error_message = "email is their address, and session_name is 3 to 40 letters, digits, dots and dashes."
  }
  validation { # one named user or role. Never an account's root, which is everybody in that account
    condition     = var.amux_support == null ? true : can(regex("^arn:aws:iam::[0-9]{12}:(user|role)/[A-Za-z0-9+=,.@_/-]+$", var.amux_support.principal))
    error_message = "principal is the ARN of one IAM user or role."
  }
  validation {
    condition     = var.amux_support == null ? true : !contains([for e in var.owner_emails : lower(e)], lower(var.amux_support.email))
    error_message = "They are never an owner here: the customer could not turn an owner off."
  }
}

variable "copies_locked_days" {
  description = "Days nobody but the deploy role can delete a database copy. Null is 30 for live and 1 for a rehearsal."
  type        = number
  default     = null
}

variable "ledger_locked_days" {
  description = "Days nobody at all, AWS included, can delete a ledger checkpoint. Null is 400 for live and 1 for a rehearsal. It can't be shortened for what is already written."
  type        = number
  default     = null
}

variable "customer_copy" {
  description = "A second copy of the database backups in a bucket the customer owns. Off (null) by default. Their bucket needs versioning and a policy that lets this stack's replication role write."
  type = object({
    account_id  = string
    bucket_arn  = string
    kms_key_arn = string
  })
  default = null
}

variable "log_days" {
  description = "How long network, DNS, firewall and server logs are kept."
  type        = number
  default     = 90
}

variable "tags" {
  type    = map(string)
  default = {}
}
