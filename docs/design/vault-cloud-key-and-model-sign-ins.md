# A cloud key for the Vault, and model sign-ins in it

Status: proposed 2026-12-25. Nothing here is built. It waits for the security audit of the Vault, which has to answer the two questions in section 1 first. Every change to the Vault's own code also needs the owner's approval of the exact diff.

Two requests from the owner:

1. The connection to a Claude account, and to any other AI model, goes through the Vault.
2. The Vault can optionally be locked with a key in AWS (KMS), including a key the customer owns.

## 1. What the audit has to answer first

- **Where does the Vault's own key live on a Linux server that has no keychain?** If it is a file the server's user can read, everything in the Vault is as safe as that user's files.
- **Can a worker that runs as the server's user read an entry, or the server's memory?** On a customer's server workers are sealed: they run in their own namespace, with the config folder, `/run` and the server's processes out of sight. On any other server they are not.

Section 2 answers the first question for servers that turn it on. The rule in section 4 answers the second.

## 2. The cloud key

**Setting:** one key ARN, `AMUX_VAULT_KMS_KEY`. Off unless set. It works on a server in AWS first.

**How it works.** The Vault's own key is stored only in a locked form that KMS alone can open. Entries stay encrypted as they are now, so turning this on or changing the key rewrites one small file and no entries.

1. At start, a helper that runs as root asks KMS to open the locked key. On these servers root alone can use the machine's AWS role.
2. It hands the opened key to amux through a pipe. It is never written to disk, to the environment or to a log.
3. amux keeps it in memory, in a process that does not allow dumps or tracing.

**Bound to one server.** Each request carries the server's name and the word `vault` as encryption context, and the key's policy requires them. The same role can't use the key for anything else, and another server's locked file does not open here.

**A key the customer owns.** It sits in the customer's AWS account. Their key policy lets this server's role decrypt with that context, and nothing more. They see each use in their own CloudTrail. When they disable it, the Vault closes: amux asks KMS again every 15 minutes, and drops the key from memory when it is refused.

| What happens | What people see |
|---|---|
| KMS can't be reached at start | amux runs. The Vault says it is locked and why, and tries again every minute |
| KMS can't be reached later | The Vault keeps working for one hour, then locks |
| The customer disables the key | The Vault locks within 15 minutes. Enabling it opens the Vault again |
| The key is deleted | The Vault's entries are gone for good, unless there is a recovery key |

**Recovery key.** Turning this on shows a recovery code once, which can open the Vault without KMS. The customer keeps it offline or chooses to have none. With none, deleting the key destroys the entries, and the screen says so before they choose.

**Restore.** A restored server uses the same role, so it opens the same locked file. The restore drill has to include it.

**Cost.** About $1 a month for the key, and well under a cent for the requests.

## 3. Model sign-ins

There are three kinds, and they can't all be treated alike.

| Kind | Today | Proposed |
|---|---|---|
| API key (Anthropic, OpenAI, Gemini, others) | In the server's settings file, given to each worker as an environment variable | Vault entry. Workers never hold it (below) |
| Long-lived subscription token | The same | Vault entry, given to the worker's process at start |
| A CLI's own login file, which the CLI refreshes and rewrites | In that CLI's folder, or a private copy for a sealed worker | Stays where the CLI keeps it. The Vault shows that it is connected, whose it is and when it was last used |

Moving the third kind would mean two copies of a token that changes by itself. The older copy stops working, and the worker is signed out. It moves when the CLIs can ask another program for their sign-in.

**Workers never hold an API key.** amux runs a small relay on the server's loopback address. A worker's CLI is pointed at it and is given a token of its own, valid for that worker and that run. The relay takes the key from the Vault and adds it to the request.

- A worker that is tricked into printing its environment gives away a token that is useless off this machine.
- Each request has a worker's name on it, so spend per worker and per person is measured where it happens.
- A limit per worker, and turning one off, take effect on the next request.
- The relay talks to a fixed list of model addresses and passes nothing else through.

The relay is new code in the path of every model call, so it streams, adds no retry of its own, and has a switch back to today's way for one worker or all of them.

**What a person sees.** Settings > Models keeps its screen. Connecting an account saves to the Vault. The Vault lists it under "AI models", with who connected it.

## 4. Rules

1. No value from the Vault is ever printed, logged, put in an environment that a person or a worker can list, or sent to a page.
2. On a customer's server the Vault opens only when workers are sealed (`AMUX_CUSTOMER_ISOLATION=enforce`) and the check that proves it passes. Otherwise it stays locked and says why.
3. Every use is recorded: which entry, for which worker, started by whom. Never the value.
4. Only an owner or an admin connects, replaces or removes a model sign-in, with a second factor from the last hour.

## 5. Order of work

1. The audit's answers, and fixes for what it finds.
2. The cloud key, on the rehearsal server: turn on, restart, restore, disable the key, recover.
3. API keys and long-lived tokens into the Vault, given to workers as they are today.
4. The relay, for one worker, then for a customer's server, then by default.

## 6. How it is proved

- With the key on: a copy of the server's disk opens nothing. Tried on a volume made from its backup.
- A worker tries to read the locked file, the pipe, the server's memory and the relay's key, and gets none of them.
- Disabling the key locks the Vault within 15 minutes, and the rest of amux carries on.
- A worker's token is refused from another worker, after its run, and from outside the machine.
- Spend per worker from the relay matches the provider's own bill for one day.
