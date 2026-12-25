# What watches the AWS account one customer's amux server lives in: AWS's detectors, the alarms and the budget. It outlives the
# server (../server). ../bootstrap.yaml comes first and holds what neither may change: the audit record, the state and the
# deploy role. `../stack.py account` runs this. ../README.md has the commands.
terraform {
  required_version = ">= 1.5.7"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.31"
    }
  }
  backend "s3" {} # stack.py passes the bucket, table and key
}

provider "aws" {
  region              = var.region
  allowed_account_ids = [var.account_id] # a wrong profile stops here
  default_tags { tags = merge(var.tags, { "amux:stack" = "account" }) }
}
