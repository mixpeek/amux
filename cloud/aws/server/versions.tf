# One customer's amux server: network, front door, sign-in, the machine, its backups and its alarms. ../bootstrap.yaml and
# ../account come first and outlive it. `../stack.py server` runs this. ../README.md has the commands.
terraform {
  required_version = ">= 1.5.7"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.31"
    }
    archive = {
      source  = "hashicorp/archive"
      version = "~> 2.7"
    }
    random = {
      source  = "hashicorp/random"
      version = "~> 3.7"
    }
  }
  backend "s3" {} # stack.py passes the bucket, table and key
}

provider "aws" {
  region              = var.region
  allowed_account_ids = [var.account_id]
  default_tags { tags = merge(var.tags, { "amux:stack" = "server", "amux:server" = var.name }) }
}

# In every name AWS holds on to after a delete, or shares with every other customer: buckets, secrets, the sign-in address, the
# backup vault, and log groups, which a late delivery brings back. A second build gets a new one and never waits for the first.
resource "random_id" "build" { byte_length = 3 }

locals {
  build = "${var.name}-${random_id.build.hex}"
  # The boundary lets the deploy role change, use and delete roles under this name only.
  svc    = "${trimsuffix(split(":policy/", var.boundary_arn)[1], "-boundary")}-svc-${var.name}"
  bounds = var.boundary_arn # on every role made here. The deploy role can't create one without it
}
