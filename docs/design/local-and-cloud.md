# amux local, amux cloud, and one switch for strict security

Status: proposed 2026-12-25. Section 4 says what is built.

The owner, 2026-12-25: a clear line between amux local and amux cloud, local stays easy to start, and cloud extends it.

## 1. The line

**amux local is the whole product on a computer you look after. amux cloud is us looking after it for you.**

It is one program. The code never asks whether it is in the cloud (A7). A difference comes from a setting or from something we run beside it.

| | amux local | amux cloud | Your own cloud account |
|---|---|---|---|
| Who runs the server | You | We do | We build it there, you own it |
| First start | One command, no account | Sign up, and it is ready | We run the build with you |
| Workers, board, schedules, apps, connectors, the Vault | All of it | All of it | All of it |
| People | Invite links, company sign-in (OIDC) | The same, plus our hosted accounts | Cognito, company sign-in (OIDC, SAML), added from Settings |
| Second factor | Authenticator app, optional until you require it | The same | Always required |
| Sealed workers | A setting, on Linux | A setting | Always on |
| Always on, a public address, backups, signed updates, rollback | Yours to arrange | Included | Included, in your account |
| Boxes (a machine for one job) | With your own cloud keys | Included, billed by use | In your account |
| Where the data is | Your computer | A server of your own that we run | Your account. We hold no copy |

What we charge for is the last six rows: running it, keeping it safe and being answerable for it. No security feature that lives in the program is held back from local. Holding one back would make local the unsafe one.

## 2. Starting stays easy

- Install, one command, open the page. No account, no sign-in to set up, no question about security.
- The first time a second person is invited, or the server is given an address others can reach, Settings suggests a second factor and strict mode. It suggests once and does not insist.
- Moving from local to cloud, and back, should be one command that carries the files and the history. There is no such command today.

## 3. Strict mode

A regulated customer needs every one of the protections below, and today each is a setting of its own that only reports by default. One setting, `AMUX_SECURITY=strict`, turns on all of them. An owner can set it in Settings > Security.

| What a regulated customer asks for | Setting it turns on | Exists today |
|---|---|---|
| Company sign-in for every person | `AMUX_SSO_REQUIRED=enforce` | yes, members only |
| A second factor for everyone, and again for risky actions | `AMUX_MFA_POLICY=required`, `AMUX_MFA_ENFORCE=enforce`, `AMUX_MFA_STEP_UP=enforce` | yes |
| No trust because a program is on the same machine | `AMUX_LOOPBACK_TRUST=enforce` | yes |
| A worker proves which worker it is | `AMUX_WORKER_IDENTITY=enforce` | yes |
| Every session ends, and is renewed while it is used | `AMUX_SESSION_HOURS` for invites (336 unused hours), `AMUX_SSO_SESSION_HOURS` for company sign-in | yes |
| A worker's credential ends by itself | a lifetime on the launch token, renewed while the worker runs | **no** |
| The owner signs in like everyone else, and the long-lived owner token is off | `AMUX_OWNER_TOKEN=off` | **no** |
| Someone turned off at the company is out at once | SCIM, and ending their open sessions with it | SCIM yes, through the sign-in door no |

**Nobody is locked out by turning it on.** Before anything changes, amux checks each line and says what would stop working: which people have no second factor, which programs still rely on being local, whether company sign-in has worked at least once for an owner. It refuses while an owner would lose their way in.

**The way back in.** With the owner token off, recovery is a command run on the machine itself, as the user amux runs as. It makes one sign-in link that works once within ten minutes, and every owner is told that it was used. There is no standing key.

**A setting made by hand wins.** Strict sets what is unset. If a line has been set weaker by hand, Settings shows strict as "on, with exceptions" and names each one.

## 4. Order of work

1. The switch, the check before it and the Settings panel, over the protections that exist.
2. Sessions from invite links end and renew.
3. The worker token's lifetime.
4. The owner by company sign-in, the recovery command, then the owner token off. This changes the file that decides who the owner is, so the owner approves the exact diff.
5. SCIM and company sign-in through the sign-in door and the load balancer.
6. The move between local and cloud.

Built: step 1 (`AMUX_SECURITY`, `api/security_posture.rs`, Settings > Workspace access > Security) and step 2 (`AMUX_SESSION_HOURS`, `api/org_sessions.rs`). The rest is not.

## 5. How it is proved

- On a fresh Mac, from the install command to a first working worker, with no security question asked. Timed before and after.
- With strict on: an old invite cookie, a request from the same machine with no credential, a worker using another worker's name, an expired worker token and the old owner token are each refused.
- An owner with no second factor can't turn it on, and is told why.
- A person turned off at a real identity provider is refused on the next request.
- The AWS deployment passes with strict on and nothing else set for these lines, so both are one path.
