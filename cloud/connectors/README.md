# Microsoft 365

Connects one customer's amux server to their Outlook mailboxes and one SharePoint site. It runs on that server as a user of its own, `amux-m365`.

| | |
|---|---|
| Files up | New and changed files in a local folder go to a SharePoint folder. Nothing there is deleted, and a file of theirs with the same name is kept. |
| Files down | A SharePoint folder, such as the company's procedures, is copied here with its changes and deletions. |
| Mail in | Each new message in a named mailbox becomes a file the workers can read. The mailbox is not changed. |
| Mail out | Sent from their own mailbox, after a named person approves it, and only to the domains in `send_to`. |
| Signatures | amux's own signing app sends its emails from `sign_from`, one of the mailboxes, once a person has sent the document. `sign_to` is who may be asked to sign: domains, or `"*"` for anyone. |

AI workers never hold a Microsoft credential. The certificate is made on the server, only `amux-m365` can read it, and it never leaves. The app's key, which is needed to send, is out of the workers' reach too.

## Settings

```json
{
  "tenant": "<Directory (tenant) ID>", "client_id": "<Application ID>",
  "site": "https://acme.sharepoint.com/sites/Operations", "library": "Documents",
  "folders": [{"way": "up", "there": "Violations"}, {"way": "down", "there": "Procedures"}],
  "mailboxes": [{"address": "turnover@acme.com"}],
  "send_to": ["acme.com"],
  "sign_from": "turnover@acme.com", "sign_to": ["*"],
  "must_not_read": ["ceo@acme.com"]
}
```

`must_not_read` names a mailbox it must be refused. `check` tries it, so a missing mailbox rule is found on the first day.

```bash
sudo cloud/connectors/install-microsoft365.sh settings.json      # first with client_id "": prints the certificate
sudo -u amux-m365 python3 -I /etc/amux-m365/microsoft365.py /etc/amux-m365/config.json check
```

Leave `sign_from` out and Signatures sends nothing from here. A signed PDF over about 1.5 MB goes as a link, to stay well inside what Microsoft accepts in one request.

Files are in `/srv/m365/up`, `/srv/m365/down` and `/srv/m365/mail`. On AWS, set `sharepoint_host` in `server.tfvars` first: without it the server cannot look up Microsoft's names.

## For the customer's Microsoft 365 administrator

About 30 minutes, with a Global Administrator (or an Application, a SharePoint and an Exchange Administrator).

**1. Make the app.** [Entra admin center](https://entra.microsoft.com) > App registrations > New registration. Name `amux`, this organization only, no redirect address. Under Certificates & secrets > Certificates, upload the certificate we send. Make no client secret.

**2. Let it use one SharePoint site.** API permissions > Add > Microsoft Graph > Application permissions > `Sites.Selected`, then Grant admin consent. That alone gives access to no site. Name the site in [Graph Explorer](https://developer.microsoft.com/graph/graph-explorer), signed in as an administrator who has consented to `Sites.FullControl.All` there:

```http
GET  https://graph.microsoft.com/v1.0/sites/acme.sharepoint.com:/sites/Operations
POST https://graph.microsoft.com/v1.0/sites/{id from the answer}/permissions
{"roles": ["write"], "grantedToIdentities": [{"application": {"id": "<Application ID>", "displayName": "amux"}}]}
```

**3. Let it use named mailboxes.** Do **not** add a mail permission in Entra: that one covers every mailbox, and it is added to the limit below, so the limit would do nothing. In [Exchange Online PowerShell](https://learn.microsoft.com/powershell/exchange/connect-to-exchange-online-powershell), with both IDs from **Enterprise applications** > amux (App registrations shows a different Object ID):

```powershell
New-ServicePrincipal -AppId <Application ID> -ObjectId <Object ID> -DisplayName "amux"
Set-Mailbox turnover@acme.com -CustomAttribute1 "amux"
New-ManagementScope -Name "amux mailboxes" -RecipientRestrictionFilter "CustomAttribute1 -eq 'amux'"
New-ManagementRoleAssignment -App <Object ID> -Role "Application Mail.Read" -CustomResourceScope "amux mailboxes"
New-ManagementRoleAssignment -App <Object ID> -Role "Application Mail.Send" -CustomResourceScope "amux mailboxes"
Test-ServicePrincipalAuthorization -Identity <Object ID> -Resource turnover@acme.com   # InScope: True
Test-ServicePrincipalAuthorization -Identity <Object ID> -Resource ceo@acme.com        # InScope: False
```

Microsoft applies a change within 30 minutes to 2 hours. Use another attribute if `CustomAttribute1` is taken.

**4. Send us** the tenant ID, the Application ID, the site's address, and one mailbox it must not be able to read.

**To turn it off:** Enterprise applications > amux > Properties > Enabled for users to sign in: No. It stops within the hour, and nothing here can turn it back on. Every sign-in is in your Entra sign-in logs under Service principal sign-ins.

Sources: [mailbox limits](https://learn.microsoft.com/exchange/permissions-exo/application-rbac), [one site only](https://learn.microsoft.com/graph/permissions-selected-overview).
