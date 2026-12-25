# ── stack.py passes these from the bootstrap stack ──
variable "key_arn" {
  description = "The key the audit record and the alarms use."
  type        = string
}

variable "record_bucket" {
  description = "Where Config delivers."
  type        = string
}

variable "trail_log_group" {
  description = "CloudTrail's copy in CloudWatch, which the alarms read."
  type        = string
}

# ── yours, in account.tfvars ──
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
  description = "Short prefix for this account's resources: the one bootstrap was given."
  type        = string
  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,18}[a-z0-9]$", var.name))
    error_message = "name is 3 to 20 lowercase letters, digits and dashes."
  }
}

variable "alert_emails" {
  description = "Who gets the alarms. Each address has to confirm AWS's email once."
  type        = list(string)
}

variable "budget_usd" {
  description = "Monthly budget. An alert goes out at 80% spent and when the forecast passes 100%."
  type        = number
}

variable "security_standards" {
  description = "Security Hub standards, as the part of the ARN after standards/."
  type        = list(string)
  default     = ["aws-foundational-security-best-practices/v/1.0.0", "cis-aws-foundations-benchmark/v/5.0.0"]
}

variable "manage_default_vpc" {
  description = "Empty the default network's security group. stack.py sets it to whether the region has a default network."
  type        = bool
  default     = true
}

variable "config_names" {
  description = "Names of Config's recorder and delivery channel. AWS allows one of each, so stack.py passes the ones already there."
  type        = object({ recorder = string, channel = string })
  default     = { recorder = "default", channel = "default" }
}

variable "tags" {
  description = "Tags on everything."
  type        = map(string)
  default     = {}
}
