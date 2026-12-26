# One customer's amux server in its own AWS account

These files build a private amux server in an AWS account that starts empty, check it, and delete it again. The account needs no AWS organization and nothing from any other account.

| File | What it is |
|---|---|
| `bootstrap.yaml` | Made by the account's administrator: the audit record, Terraform's state, the deploy role and what that role can never do |
| `account/` | Terraform: AWS's detectors, the alarms on the account, the budget |
| `server/` | Terraform: network, front door, sign-in, the machine, backups, alarms on the server |
| `server/setup.sh` | Runs on the server, before and after `cloud/desktop/bootstrap.sh` |
| `stack.py` | The commands below |
| `verify.py` | Measures the account against 43 controls, and compares what is there with what was planned. Reads only |
| `scp/` | The same refusals as policies for an AWS organization. Nothing here applies them |

What a visitor passes on the way in: the web firewall, then the load balancer, which sends anyone without a session to Amazon Cognito (password and authenticator app). It adds a signed statement of who they are, and `amux-door` on the server checks that signature again. The server has no public address, and only the load balancer's two networks can reach it.

What gets out: amux and its AI workers reach only the hosts in `worker_domains`, by default the model provider alone, through a proxy on the server that logs every refusal. Root, which installs, updates and backs up, can also look up the names in `egress_domains`. Any other name does not resolve and is logged. HTTPS only.

## Before the first build

**By hand, once per account.** AWS has no way to do these from an empty account without a person:

1. Create the AWS account.
2. Give the root user a second factor. Make no access key for it.
3. Create one administrator with a second factor. Sign in with `aws login --profile acme-admin` (AWS CLI 2.32 or later). It gives a session of a few hours, and no access key is stored anywhere. `stack.py` refuses a stored key.
4. If `stack.py quota` says the account is too small, ask for more vCPUs. It prints the command. New accounts often start below the 4 that a `t3.xlarge` needs.

**On your machine:** Terraform 1.5.7 or later, the AWS CLI, and Python 3.9 or later with `boto3`.

**A folder of values**, outside this repository. `bootstrap.json`:

```json
{
  "account_id": "111122223333",
  "region": "us-east-2",
  "name": "acme",
  "environment": "rehearsal",
  "deploy_principals": ["arn:aws:iam::111122223333:user/dana"],
  "deploy_session_names": ["dana"],
  "deploy_requires_mfa": true,
  "audit_principal": "arn:aws:iam::111122223333:user/lee"
}
```

In an organization, add `"organization_account": "<the management account's id>"`. `verify.py` then names the organization's own admin role in its report. Without it, that role is a fail: somebody outside the account can take it.

`account.tfvars`:

```hcl
alert_emails = ["ops@example.com"]
budget_usd   = 350
```

`server.tfvars`:

```hcl
name         = "acme-team"
domain       = "team.example.com"
ami_id       = "ami-..."                                 # command below
amux_commit  = "<40 characters>"                         # a commit on main
amux_image   = "ghcr.io/mixpeek/amux@sha256:<64 characters>" # the image CI built from it
owner_emails = ["dana@example.com"]
members      = "lee@example.com:global sam@example.com:group:ops"
staff = {                                                # who may open a session on the server
  dana = { principal = "arn:aws:iam::111122223333:user/dana", root = true }
}
```

Someone whose session is already the deploy role can run `account` and `server` with it, and no administrator is needed. `bootstrap` and the last two deletes always need one.

Everything else has a default, listed in `account/variables.tf` and `server/variables.tf`. Find the Ubuntu 24.04 image with:

```bash
aws ssm get-parameter --region us-east-2 --query Parameter.Value --output text \
  --name /aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id
```

`environment` decides one thing. A `rehearsal` can be deleted whole, with every backup, if that starts within three days. A `live` account keeps its protections, and `stack.py delete` refuses it.

`stack.py` writes `account.built.json` and `server.built.json` into the folder: what was planned and what was made. `verify.py` needs them, and they hold names only.

## Create

```bash
V=~/acme-values; A="--profile acme-admin"; M="--mfa-serial arn:aws:iam::111122223333:mfa/dana"
cloud/aws/stack.py quota     $V $A
cloud/aws/stack.py bootstrap $V $A
cloud/aws/stack.py account   $V $A $M
cloud/aws/stack.py server    $V $A $M      # stops for the domain
cloud/aws/stack.py server    $V $A $M      # the rest
```

Every command may be run again and goes on from where things stand. `account` and `server` show their plan and ask first; `--yes` skips that. An authenticator code works once, so wait for a new one between commands.

**By hand, during the build.** Each command prints its own when it gets there:

| After | Do | Why it isn't automatic |
|---|---|---|
| `account` | Confirm AWS's email at each alert address | AWS wants the reader's consent |
| first `server` | Hand the domain over: one NS record in the parent domain's DNS, with the four names it prints. Remove any other record of that name first | The parent domain is outside this account |
| second `server` | Put in the two secrets. The server waits an hour for them | So no secret passes through Terraform |
| second `server` | Create each person in Cognito. The email must match `owner_emails` or `members`. Every owner needs an account here, also where the company has its own sign-in: the door never takes an owner from the company's provider | People are added on purpose, one at a time |

Follow the first boot in CloudWatch. It ends with `verdict=aws_setup_done`:

```bash
aws logs tail --region us-east-2 --follow <the log group ending in /server> --log-stream-name-prefix <instance id>/amux-aws
```

The log starts once the CloudWatch agent is on, near the end. Before that, or if it never appears, `aws ec2 get-console-output --latest --instance-id <instance id>` shows why.

Then measure it:

```bash
cloud/aws/verify.py $V $A --md controls.md --json controls.json
```

A control it could not read says `not measured` and is never counted as a pass. On the first day three controls can fail honestly: the daily copy has not run yet, Security Hub is still reading the account, and Inspector may name Ubuntu packages waiting for an update.

## Look after the server

There is no SSH. Each person in `staff` takes their own role, with a second factor, and gets a session as a Linux user of their own. It has no password and no sudo. AWS records what is typed and printed to CloudWatch and to the encrypted backup bucket, and refuses to start a session when either is missing or not encrypted. Tunnels and every other kind of session are refused.

```bash
aws ssm start-session --region us-east-2 --target <instance id> --profile <your staff role>
```

Work that needs root goes through one named command, for people with `root = true`. The script and the reason are written to CloudWatch before it runs. If they can't be, it does not run.

```bash
aws ssm send-command --region us-east-2 --document-name acme-team-root --instance-ids <instance id> --profile <your staff role> \
  --parameters "reason=Check why the disk filled up,script=$(base64 < check.sh | tr -d '\n')"
aws ssm get-command-invocation --region us-east-2 --command-id <id> --instance-id <instance id> --query StandardOutputContent --output text
```

## Change people, the address or a setting

An owner adds people in amux: Settings > Workspace access > + Person. The person gets a password that works once, chooses their own at the first sign-in and sets up an authenticator app. Someone at the company's domain gets no password. The same list changes what a person may reach, gives a new password when a phone is lost, and turns a person off, which signs them out everywhere at once. The server may do only that in Cognito (`LookAfterItsPeople` in `server.tf`), through a helper that runs as root and that no AI worker can reach. After a restore, add again whoever was added since the copy was made.

Owners, the address and the rest are in `server.tfvars`. `members` there names the people a new server starts with. Edit it, run `stack.py server`, then tell the server to read it:

```bash
aws ssm send-command --region us-east-2 --document-name acme-team-apply --instance-ids <instance id>
```

A name taken out of `members` is out after that command, unless they were added or changed in amux since: turn those off there.

`ami_id` is different. Changing it **replaces the server**, so only change it to restore one.

## Let people sign in with their company's account

Someone who types an address at the company's domain is sent to the company's own sign-in and comes back signed in. Their company keeps its own passwords and second factor. `members` still says who may come in: a colleague who is not listed is refused.

Cognito asks these people for no second factor of its own. So `second_factor_confirmed = true` is a statement: the customer has told you their provider requires one for this app.

**Microsoft (Entra), with SAML.** No secret is exchanged. In the [Entra admin center](https://entra.microsoft.com), their administrator opens Enterprise applications > New application > Create your own application > "not in the gallery", then Single sign-on > SAML:

| Field | Value |
|---|---|
| Identifier (Entity ID) | `saml_entity_id` |
| Reply URL | `saml_acs_url` |
| Attributes & Claims, add | name `email`, source attribute `user.mail` |
| Attributes & Claims, add | name `email_verified`, constant value `true`: Entra sends none by itself |
| Users and groups | the people who may use amux |
| Security > Conditional Access | a policy that requires multifactor authentication for this app |

They send you the App Federation Metadata Url. The first two values are in the stack's `company_callback` output.

```hcl
company_sign_in = {
  type = "SAML", name = "Acme", email_domains = ["acme.com"], second_factor_confirmed = true
  metadata_url = "https://login.microsoftonline.com/<tenant>/federationmetadata/2007-06/federationmetadata.xml?appid=<app>"
}
```

**When somebody leaves.** Turning their account off at the company stops new sign-ins at once. A browser that is already signed in stays so until its session ends, up to `session_hours` (8). To end it now, sign them out here too, which takes effect within a few minutes (measured 2026-12-25), and take them out of `members`:

```bash
aws cognito-idp list-users --region us-east-2 --user-pool-id <user_pool_id> --filter 'email = "sam@acme.com"' --query 'Users[].Username'
aws cognito-idp admin-user-global-sign-out --region us-east-2 --user-pool-id <user_pool_id> --username <that name>
```

**Any provider with OpenID Connect** (Okta, Google Workspace, another). They register a web app whose redirect address is `oidc_redirect_uri` in the same output, and give you its issuer, client id and client secret. It takes two applies, because the secret needs a place first:

```hcl
company_sign_in = {
  type = "OIDC", name = "Acme", email_domains = ["acme.com"], second_factor_confirmed = true
  issuer = "https://acme.okta.com", client_id = "..."
}
```

```bash
cloud/aws/stack.py server $V $A $M
aws secretsmanager put-secret-value --region us-east-2 --secret-id <build>/company-sign-in --secret-string file://<file with the secret>
# add client_secret_stored = true, then once more:
cloud/aws/stack.py server $V $A $M
```

Then tell the server, as for any setting: `<name>-apply`, above.

## Let one person at amux in

Off unless you set it, and only after the customer has agreed to it in writing: who, what for, and that they can end it.

```hcl
amux_support = { email = "sam@vendor.example", principal = "arn:aws:iam::<their account>:user/sam", session_name = "sam" }
```

They become two things, both visible to the customer:

- **A person in amux**, marked "amux support" under Settings > Workspace access. Cognito emails them a one-time password, and they set up an authenticator like everybody else. They are a member, never an owner.
- **Two roles in this account**, taken from their own AWS identity with a second factor, for an hour at most. `<name>-svc-support-look` reads how things are set up and is refused the data, the logs' contents, secrets and sessions. `<name>-svc-support-emergency` can change what the deploy role can, and AWS refuses it without a reason.

```bash
aws sts assume-role --region us-east-2 --role-arn <role> --role-session-name sam --serial-number <their MFA device> --token-code <code> \
  --tags Key=reason,Value="Database disk full, ticket 212"        # the tag is for the emergency role alone
```

The alert address gets a message at each sign-in and each time a role is taken, and CloudTrail keeps the reason. **Turn off** in Workspace access ends all of it at once: the sign-in, what is open in amux, and both roles, sessions already open included. **Turn on** gives it back. Take the setting out when the agreement ends, and look at whether it is still needed every three months.

## Update amux

Nothing updates by itself. Copy the server, record the new version, then install it.

```bash
aws backup start-backup-job --region us-east-2 --backup-vault-name <backup_vault> --iam-role-arn <backup_role_arn> \
  --resource-arn arn:aws:ec2:us-east-2:<account>:instance/<instance id> --lifecycle DeleteAfterDays=7
aws backup describe-backup-job --region us-east-2 --backup-job-id <id>   # wait for COMPLETED
# server.tfvars: the new amux_commit and amux_image, then:
cloud/aws/stack.py server $V $A $M
aws ssm send-command --region us-east-2 --document-name acme-team-update --instance-ids <instance id> --parameters digest=sha256:<64 characters>
```

`update.sh` checks the image's signature, and puts the previous version back if the new one does not answer. To go back later, do the same with the old commit and digest.

## Restore

A new server replaces the old one. It comes from the newest full copy, and the database is then brought up to the last minute that reached S3. Workers, published apps and an app's own files are files: they come back as they were at that copy, at most 4 hours before. The account's quota has room for one server, so the old one stops first and amux is down meanwhile.

```bash
aws backup list-recovery-points-by-backup-vault --region us-east-2 --backup-vault-name <backup_vault> \
  --query 'reverse(sort_by(RecoveryPoints,&CreationDate))[].[CreationDate,Status,RecoveryPointArn]' --output table
```

In `server.tfvars`:

```hcl
ami_id                = "ami-..."            # the end of that recovery point's ARN
restore_database_from = "i-..."              # the OLD instance's id
restore_database_at   = ""                   # or a minute, 2027-01-31T14:05:00Z
```

```bash
cloud/aws/stack.py server $V $A $M
```

The server's log shows `verdict=restore_done` with the database's integrity check. If there is no usable daily copy, use the Ubuntu image as `ami_id`: the database comes back, and files in the home folder do not. Afterwards set the two `restore_` values back to `""`. On a live server the old disk is kept: delete it once you are sure.

Rehearse a restore every three months, and before a customer's first day.

## Export a customer's data

```bash
aws ssm send-command --region us-east-2 --document-name acme-team-export --instance-ids <instance id>
aws ssm get-command-invocation --region us-east-2 --command-id <id> --instance-id <instance id> --query StandardOutputContent --output text
aws s3 presign --region us-east-2 --expires-in 3600 s3://<bucket>/export/...      # as the deploy role
```

It writes two files that last 30 days: `amux.json`, which another amux can import, and the files from the server's home folder. Neither holds a password, key or sign-in.

## Delete a rehearsal

```bash
cloud/aws/stack.py delete $V server    $A $M
cloud/aws/stack.py delete $V account   $A
cloud/aws/stack.py delete $V bootstrap $A
cloud/aws/stack.py leftovers $V        $A
# a day later:
cloud/aws/stack.py delete $V server --finish $A
cloud/aws/stack.py leftovers $V        $A
```

**Start within three days of the build.** The backup vault is locked, and for three days, the shortest AWS allows, that lock can still be taken off. After that nobody can delete a copy before its 7 days, AWS included. `delete` reads the lock's date first. If it has passed, it changes nothing and says how to stop new copies and when to come back.

The ledger's bucket is locked for one day in a rehearsal, and nothing shortens that either. `delete server` leaves it, `leftovers` lists it as pending, and `--finish` removes it the next day. It does not stop a new build.

The last two deletes run as the administrator, because the deploy role is not allowed to turn a detector off or erase the record. Then remove the NS record at the parent domain.

`leftovers` reads every enabled region and lists what is still there, what is waiting out a time AWS sets, and every service it could not read. Exit status 0 means nothing is left, 1 means something is left or pending, and 2 means it could not look everywhere.

**Building again the same day works.** What AWS holds on to does not block it:

| Held by AWS | What the files do |
|---|---|
| KMS keys, destroyed after 7 days at the earliest | The alias goes at once, and the next build makes a new key |
| The domain's name servers | Every build gets four new ones, so the NS record at the parent changes each time |
| Names of buckets, secrets, log groups, the sign-in address and the backup vault | Each build puts a new random ending on them |
| Backups in the vault, and old versions in the buckets | A rehearsal deletes them first, inside the three days |
| The locked ledger bucket | Left for `--finish`, under a name the next build does not use |
| A log group that a late delivery brings back | `delete` looks again for two minutes and removes it |
| GuardDuty, Config, Security Hub and Access Analyzer allow one of each | `stack.py account` takes over one that is already on |
| Config's service role | Taken over when it is there |

The account defaults stay on after a delete: no public buckets, encrypted disks, metadata by token. They cost nothing and the next build sets them again.

## When an agreement ends (live)

1. Export the data, as above.
2. Take a final copy and keep it 30 days: the `start-backup-job` command above with `DeleteAfterDays=30`. Tag it with the date it goes.
3. Remove the domain's NS record at the parent. Remove everyone from `members`.
4. After 30 days, with the customer's agreement in writing: stop new copies by deleting the backup plan's selection, and wait until the vault is empty. Then turn off termination protection on the bootstrap stack, set `environment` to `rehearsal`, run `stack.py server` so the protections come off, and delete as above.
5. The ledger's bucket stays until its last lock ends, 400 days after the last checkpoint. It holds signatures and hashes, no customer content. The account can't be fully emptied before then.

## What the deploy role can never do

`bootstrap.yaml` puts a boundary on it, and on every role it makes: stop or change the trail, erase the record or its key, work outside the one region, turn off encryption by default or the public access block, turn off a detector, create a user, an access key or a sign-in provider, change, use or delete a role it did not make (its own are named `<name>-svc-...`), open any session but the recorded one, or make a role without the same boundary.

Only the deploy role can delete a backup, take off a lock, change how long something is kept, or end the server's key. The buckets, the vault and the key say so themselves, so that holds for an administrator too: they would have to take the deploy role, by name. An administrator can still stop the trail in an account on its own, because AWS has no other place to refuse it. That rings an alarm.

**In an organization**, attach the three files in `scp/` to the customer's account, after `stack.py bootstrap`. Then nobody in that account can do any of it, the administrator included. AWS does not apply such policies to the organization's own management account, so keep every customer in a member account. Detach them before `stack.py delete $V account`.

## Tests

```bash
python3 cloud/aws/test_people.py                                  # who may sign in, in CI
python3 -m unittest cloud/aws/test_aws.py                          # no credentials, in CI
cd cloud/aws/server && terraform init -backend=false && terraform test   # Terraform 1.7+, builds against a pretend AWS
```
