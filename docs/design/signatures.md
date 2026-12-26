# Signatures

Send a PDF to people, have them sign it, and end with a sealed copy and a record of who
did what. It lives in Craft, next to Documents and PDFs, and is part of amux: nothing to
install, no outside service. Asked for by the owner on 2026-12-24 (MSG-165854).

Code: `crates/amux-server/src/api/signatures/` (server and the signer's page),
`crates/amux-dashboard/static/signatures.{js,css}` (the sender's side).

## What a sender does

1. **People.** Drop a PDF. Add signers with a name and an email address, in order or all at
   once, and anyone who should only get the finished copy.
2. **Fields.** Pick a kind and click the page: signature, initials, date signed, full name,
   job title, company, text, checkbox. Drag, resize, or use the arrow keys.
3. **Send.** A message, how often to remind, when it expires. Everything missing is listed
   with a button that goes to it.

Afterwards: who has opened and signed, remind, copy a link, correct a signer (their old
link stops working), cancel with a reason, copy as a new draft, save as a template, and
download the signed PDF, the original or the full record as JSON.

## What a signer does

They open the link, prove who they are with a 6-digit code sent to their address (or a
passcode from the sender), read the document, fill in what is theirs, agree to sign
electronically and finish. A signature is drawn, typed or a photo of one. They can decline
and say why. No account, and it works on a phone.

## Who sees what

The owner and members of the whole workspace see every document. A member who reaches only some
workers gets Signatures when the owner allows it (`AMUX_MEMBERS_MAY=signatures`, nothing by
default), and then has the documents they started and the saved forms, sends from the address set
for everyone, and cannot open the settings. `AMUX_MEMBERS_MAY=calendar,signatures` also lets them
read the calendar.

## Who may send

A worker can prepare everything: upload, people, fields, templates. A document that goes to
anyone outside the organization is sent by a person, the same line outbound email has
(`email_approval::external_recipients`). The refusal says so and the draft is kept.
Cancelling, reminding and correcting a sent document follow the same rule.

```bash
U=$(amux url); H="X-Amux-Session: $AMUX_SESSION"
curl -sk -H "$H" -H 'Content-Type: application/json' -d '{"path":"/abs/contract.pdf"}' $U/api/signatures
curl -sk -H "$H" -H 'Content-Type: application/json' -X PATCH $U/api/signatures/<id> -d '{
  "signers":[{"id":"1","name":"Ada Lovelace","email":"ada@example.com","role":"Customer"}],
  "fields":[{"id":"f1","kind":"signature","signer":"1","page":1,"x":80,"y":600,"w":170,"h":44}]}'
curl -sk -H "$H" -X POST $U/api/signatures/<id>/send
```

Positions are points from the top-left corner of the page as it is shown.

## Any host

| Needs | How |
| --- | --- |
| A web address signers can open | `AMUX_SIGN_URL`, else the address the owner opens amux at. Only `/pub/sign` has to be open to them; amux Cloud's front door already lets it through (`cloud/desktop/caddy-public-links.caddy`). The settings and the Send step say when the address only works on your own network. |
| Email | A connected Gmail account, or any SMTP server (`AMUX_SMTP_*`). Outlook: the Microsoft 365 connector (`cloud/connectors/`) with `sign_from`. When a server refuses a message for its size, the signed PDF goes as a link. With neither, copy each link and give a passcode. |
| A key for the seal | Made on first use in `~/.amux/signatures/` (0600). Your own certificate: `AMUX_SIGN_SEAL_KEY` and `AMUX_SIGN_SEAL_CERT` (PEM, P-256 or RSA). |
| A trusted time | An RFC 3161 service (`AMUX_SIGN_TIMESTAMP_URL`, `off` to stop). It gets a checksum, never the document. If it does not answer, the document is sealed without it and says so. |

The PDF work, the seal and the mail client are Rust inside the server. The signer's page,
PDF.js and the fonts are served by amux, so nothing loads from another site.

## Why the record can be believed

- **One write path.** Only the server writes a signature, and it records the time, address
  and browser of every step itself.
- **Checksums with a key.** Every document, signature and history entry has an HMAC, and
  each history entry covers the one before it. A row changed in the database is refused and
  named (`verdict = "signature_record_changed"`); a removed entry shows as a broken history,
  and a document with one is not certified.
- **PDFs are stored by their SHA-256** and checked every time they are read.
- **The finished PDF** has every value drawn in, form fields flattened, a certificate page
  (names, addresses, times, IP, browser, trail, original checksum) and a PAdES signature
  over every byte (`ETSI.CAdES.detached`). It is read back and checked before it is sent.
- **Anyone can check a copy** at `/pub/sign/#check`. The browser computes the checksum, so
  the file stays on their device.

Its limits: the seal is self-issued unless you give it a certificate, so a PDF reader reports
"unchanged" and "issuer unknown". It records consent, intent and identity the way ESIGN and UETA
ask for; a qualified signature under eIDAS needs a certified provider. Someone who can read
`mac.key` on the host can forge rows in its database. The sealed PDF each signer was emailed is
outside their reach, and any change to it shows.

## Keeping strangers out

A link carries a checksum over the document, signer, version and address. It sits after the
`#`, which browsers do not send to servers, and the page removes it from the address bar.
A link alone shows the title and who sent it, never the document. Codes are stored as keyed
hashes, live 10 minutes, take 5 tries and work once; 15 wrong tries lock the link for a day;
tries per network are limited, with an IPv6 /64 counted as one. A session lasts an hour, is
tied to one link and is spent by signing. The page runs under a policy that allows no other
site, no inline script and no framing, and puts everything on screen as text.

A signature picture is decoded and size-checked when it arrives, so a bad one is refused
then and can never block the finished document.

## Background work

The `signatures` job (every minute, `AMUX_SIGNATURES_SECS=0` stops it) finishes documents
everyone signed, sends queued email with backoff, reminds and expires. Email is queued in
the same write as the change it is about, so a mail server that is down delays a message and
never loses one; the sender sees which address failed and why. Log lines:
`signature_sent`, `signature_signed`, `signature_completed`, `signature_mail_failed`,
`signature_not_finished`, `signature_timestamp_missing`.

## Where it came from: Mixpeek's signing service

Mixpeek built this first. What happened there, and what was kept:

1. **In Studio.** A signing page with links Studio signed (ES256) and the platform trusted.
   The browser drew the final PDF.
2. **In the API.** The ceremony moved to the server, so the server and not the signer's
   browser wrote the record.
3. **A service of its own** (2026-12-22, `mixpeek/tools/sign`), by the owner's ruling that
   signing is not a platform feature. FastAPI and a small React app on Cloud Run: the
   platform's own objects as the store, PyMuPDF to draw, pyHanko and a Cloud KMS key to
   seal, Resend for email, Google IAP to sign senders in.
4. **A security review** (2026-12-23) found two serious problems. Records could be written by
   anyone holding a platform key, so they got checksums; and senders shared one password, so
   IAP was put in front. It also asked for size limits before parsing, pictures checked on
   arrival, links that can be replaced, and trusted time.

| Mixpeek | Here |
| --- | --- |
| Cloud Run, a platform namespace, KMS, Resend, IAP | One amux server: SQLite, a key on disk, Gmail or SMTP, amux sign-in |
| PyMuPDF and pyHanko (Python) | `pdf.rs` and `seal.rs` (Rust) |
| Signers only in order | In order or all at once |
| Email code | Email code or passcode |
| Snapshot per agreement, remind, void, decline, expiry | The same, plus automatic reminders, templates, copies, correcting a signer, a record export and a page to check a copy |
| Review findings fixed after launch | Built in from the start |

Kept as they were: the field kinds, points from the top-left corner, the code and session
limits, the consent step, and a certificate page behind the document.

## Not built

Bulk send from a list, payment fields, attachments from signers, single sign-on for
signers, and qualified (eIDAS QES) signatures. Word files are saved as PDF first.
