locals {
  live    = var.environment == "live"
  root    = "arn:aws:iam::${var.account_id}:root"
  in_acct = { StringEquals = { "aws:SourceAccount" = var.account_id } }
  zones   = slice(data.aws_availability_zones.here.names, 0, 2)
}

data "aws_availability_zones" "here" {
  state = "available"
  filter {
    name   = "opt-in-status"
    values = ["opt-in-not-required"]
  }
}

resource "aws_vpc" "main" {
  cidr_block           = var.vpc_cidr
  enable_dns_support   = true
  enable_dns_hostnames = true
  tags                 = { Name = var.name }
}

resource "aws_default_security_group" "empty" {
  vpc_id = aws_vpc.main.id
}

resource "aws_internet_gateway" "main" {
  vpc_id = aws_vpc.main.id
  tags   = { Name = var.name }
}

# The load balancer has to stand in two zones. Nothing else is public.
resource "aws_subnet" "public" {
  count                   = 2
  vpc_id                  = aws_vpc.main.id
  availability_zone       = local.zones[count.index]
  cidr_block              = cidrsubnet(var.vpc_cidr, 4, count.index)
  map_public_ip_on_launch = false
  tags                    = { Name = "${var.name}-public-${count.index}" }
}

resource "aws_subnet" "private" {
  vpc_id                  = aws_vpc.main.id
  availability_zone       = local.zones[0]
  cidr_block              = cidrsubnet(var.vpc_cidr, 4, 8)
  map_public_ip_on_launch = false
  tags                    = { Name = "${var.name}-private" }
}

resource "aws_eip" "nat" {
  domain     = "vpc"
  tags       = { Name = "${var.name}-nat" }
  depends_on = [aws_internet_gateway.main]
}

resource "aws_nat_gateway" "main" {
  allocation_id = aws_eip.nat.id
  subnet_id     = aws_subnet.public[0].id
  tags          = { Name = var.name }
}

resource "aws_route_table" "public" {
  vpc_id = aws_vpc.main.id
  route {
    cidr_block = "0.0.0.0/0"
    gateway_id = aws_internet_gateway.main.id
  }
  # GuardDuty adds routes of its own here for its agent, any day after the build (seen 12-26). Without this the next
  # update takes them out again. verify.py S1 reads the routes that are really there.
  lifecycle { ignore_changes = [route] }
  tags = { Name = "${var.name}-public" }
}

resource "aws_route_table_association" "public" {
  count          = 2
  subnet_id      = aws_subnet.public[count.index].id
  route_table_id = aws_route_table.public.id
}

resource "aws_route_table" "private" {
  vpc_id = aws_vpc.main.id
  route {
    cidr_block     = "0.0.0.0/0"
    nat_gateway_id = aws_nat_gateway.main.id
  }
  lifecycle { ignore_changes = [route] }
  tags = { Name = "${var.name}-private" }
}

resource "aws_route_table_association" "private" {
  subnet_id      = aws_subnet.private.id
  route_table_id = aws_route_table.private.id
}

# Backups go to S3 inside AWS's network. Reading any bucket is allowed (packages live in some); writing is this account's
# buckets only.
resource "aws_vpc_endpoint" "s3" {
  vpc_id            = aws_vpc.main.id
  service_name      = "com.amazonaws.${var.region}.s3"
  vpc_endpoint_type = "Gateway"
  route_table_ids   = [aws_route_table.private.id]
  policy = jsonencode({ Version = "2012-10-17", Statement = [
    { Sid = "ReadAnywhere", Effect = "Allow", Principal = "*", Action = ["s3:GetObject", "s3:GetObjectVersion"], Resource = "*" },
    { Sid = "WriteHereOnly", Effect = "Allow", Principal = "*", Action = "s3:*", Resource = "*", Condition = { StringEquals = { "aws:ResourceAccount" = var.account_id } } },
  ] })
  tags = { Name = "${var.name}-s3" }
}

# ── who talks to whom ──────────────────────────────────────────────────────

resource "aws_security_group" "door" {
  name        = "${var.name}-door"
  description = "The load balancer"
  vpc_id      = aws_vpc.main.id
  tags        = { Name = "${var.name}-door" }
}

resource "aws_security_group" "server" {
  name        = "${var.name}-server"
  description = "The amux server: in from the load balancer only"
  vpc_id      = aws_vpc.main.id
  tags        = { Name = "${var.name}-server" }
}

resource "aws_vpc_security_group_ingress_rule" "door" {
  for_each          = { for p in setproduct(["80", "443", "8443"], var.allowed_cidrs) : join(" ", p) => p }
  security_group_id = aws_security_group.door.id
  description       = each.value[0] == "80" ? "Sent on to HTTPS" : each.value[0] == "443" ? "amux" : "Apps, on their own origin"
  ip_protocol       = "tcp"
  from_port         = tonumber(each.value[0])
  to_port           = tonumber(each.value[0])
  cidr_ipv4         = each.value[1]
}

resource "aws_vpc_security_group_egress_rule" "door_to_server" {
  for_each                     = toset(["443", "8443"])
  security_group_id            = aws_security_group.door.id
  description                  = "To the server"
  ip_protocol                  = "tcp"
  from_port                    = tonumber(each.value)
  to_port                      = tonumber(each.value)
  referenced_security_group_id = aws_security_group.server.id
}

# The load balancer itself trades the sign-in code with Cognito, whose addresses are public and not published as a list.
resource "aws_vpc_security_group_egress_rule" "door_to_cognito" {
  security_group_id = aws_security_group.door.id
  description       = "To Cognito, to finish a sign-in"
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
  cidr_ipv4         = "0.0.0.0/0"
}

resource "aws_vpc_security_group_ingress_rule" "server" {
  for_each                     = toset(["443", "8443"])
  security_group_id            = aws_security_group.server.id
  description                  = "From the load balancer"
  ip_protocol                  = "tcp"
  from_port                    = tonumber(each.value)
  to_port                      = tonumber(each.value)
  referenced_security_group_id = aws_security_group.door.id
}

# Out: HTTPS only. AWS's DNS, time and metadata addresses are not filtered by security groups, so they need no rule and
# can't be closed here: DNS is filtered below, metadata by the server's own firewall.
resource "aws_vpc_security_group_egress_rule" "server" {
  security_group_id = aws_security_group.server.id
  description       = "HTTPS out"
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
  cidr_ipv4         = "0.0.0.0/0"
}

# ── the network's record ───────────────────────────────────────────────────

resource "aws_iam_role" "flow" {
  permissions_boundary = local.bounds
  name                 = "${local.svc}-flow-logs"
  assume_role_policy   = jsonencode({ Version = "2012-10-17", Statement = [{ Effect = "Allow", Principal = { Service = "vpc-flow-logs.amazonaws.com" }, Action = "sts:AssumeRole", Condition = local.in_acct }] })
}

resource "aws_iam_role_policy" "flow" {
  name   = "write"
  role   = aws_iam_role.flow.id
  policy = jsonencode({ Version = "2012-10-17", Statement = [{ Effect = "Allow", Action = ["logs:CreateLogStream", "logs:PutLogEvents", "logs:DescribeLogStreams"], Resource = "${aws_cloudwatch_log_group.logs["flow"].arn}:*" }] })
}

resource "aws_flow_log" "main" {
  vpc_id                   = aws_vpc.main.id
  traffic_type             = "ALL"
  log_destination          = aws_cloudwatch_log_group.logs["flow"].arn
  iam_role_arn             = aws_iam_role.flow.arn
  max_aggregation_interval = 60
}

resource "aws_route53_resolver_query_log_config" "main" {
  name            = var.name
  destination_arn = aws_cloudwatch_log_group.logs["dns"].arn
  depends_on      = [aws_cloudwatch_log_resource_policy.delivery]
}

resource "aws_route53_resolver_query_log_config_association" "main" {
  resolver_query_log_config_id = aws_route53_resolver_query_log_config.main.id
  resource_id                  = aws_vpc.main.id
}

resource "aws_route53_resolver_firewall_rule_group" "main" {
  name = var.name
}

resource "aws_route53_resolver_firewall_rule" "block" {
  for_each                = var.dns_block_lists
  name                    = each.key
  action                  = "BLOCK"
  block_response          = "NXDOMAIN"
  firewall_domain_list_id = each.value
  firewall_rule_group_id  = aws_route53_resolver_firewall_rule_group.main.id
  priority                = 100 + index(sort(keys(var.dns_block_lists)), each.key)
}

locals {
  # The Microsoft 365 connector's three names: signing in, Graph, and the customer's own SharePoint.
  microsoft = var.sharepoint_host == "" ? [] : ["login.microsoftonline.com", "graph.microsoft.com", var.sharepoint_host]
}

# A name that is not on the list does not resolve. This stops lookups, not a connection to a bare address: the proxy on the
# server (cloud/desktop) holds the same list and is what stops that.
resource "aws_route53_resolver_firewall_domain_list" "allowed" {
  name    = "${var.name}-allowed"
  domains = distinct(concat(var.egress_domains, var.worker_domains, local.microsoft))
}

resource "aws_route53_resolver_firewall_domain_list" "everything" {
  name    = "${var.name}-everything"
  domains = ["*"]
}

resource "aws_route53_resolver_firewall_rule" "allow" {
  name                               = "allowed"
  action                             = "ALLOW"
  firewall_domain_list_id            = aws_route53_resolver_firewall_domain_list.allowed.id
  firewall_domain_redirection_action = "TRUST_REDIRECTION_DOMAIN" # an allowed name may be an alias: most of these are
  firewall_rule_group_id             = aws_route53_resolver_firewall_rule_group.main.id
  priority                           = 200
}

resource "aws_route53_resolver_firewall_rule" "block_the_rest" {
  name                    = "everything-else"
  action                  = "BLOCK"
  block_response          = "NXDOMAIN"
  firewall_domain_list_id = aws_route53_resolver_firewall_domain_list.everything.id
  firewall_rule_group_id  = aws_route53_resolver_firewall_rule_group.main.id
  priority                = 300
}

resource "aws_route53_resolver_firewall_rule_group_association" "main" {
  name                   = var.name
  firewall_rule_group_id = aws_route53_resolver_firewall_rule_group.main.id
  vpc_id                 = aws_vpc.main.id
  priority               = 101
  mutation_protection    = local.live ? "ENABLED" : "DISABLED"
  depends_on             = [aws_route53_resolver_firewall_rule.allow, aws_route53_resolver_firewall_rule.block, aws_route53_resolver_firewall_rule.block_the_rest]
}

# If the firewall can't answer, the lookup fails. It never passes unread.
resource "aws_route53_resolver_firewall_config" "main" {
  resource_id        = aws_vpc.main.id
  firewall_fail_open = "DISABLED"
}
