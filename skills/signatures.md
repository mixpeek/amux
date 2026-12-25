---
description: Send a PDF to people and have them sign it with amux's own Signatures (Craft > Signatures). Use for any contract, NDA, order form, consent or approval that needs a signature, before reaching for DocuSign, Dropbox Sign, DocuSeal or PandaDoc.
argument-hint: <the PDF, who signs it, and who sends it>
allowed-tools: Bash, Read, Write, Edit
amux-managed: true
---

# Signatures

The request: **$ARGUMENTS**

amux has its own e-signatures: a private link and a code for each signer, a sealed PDF and a
full record at the end. You prepare the document. A person sends one that goes outside the
organization.

```bash
U=$(amux url); H="X-Amux-Session: $AMUX_SESSION"; J='Content-Type: application/json'
# 1. Start from a PDF on this machine (make a Word file a PDF first), or a template.
curl -sk -H "$H" -H "$J" -d '{"path":"/abs/contract.pdf","title":"Services agreement"}' $U/api/signatures
curl -sk -H "$H" $U/api/signatures/templates          # then {"template":"<id>"} instead of path
# 2. Who signs, and where. Ids are yours to choose. Positions are points from the page's top-left corner.
curl -sk -X PATCH -H "$H" -H "$J" $U/api/signatures/<id> -d '{
  "signers":[{"id":"1","name":"Ada Lovelace","email":"ada@example.com","role":"Customer"}],
  "fields":[{"id":"f1","kind":"signature","signer":"1","page":1,"x":80,"y":600,"w":170,"h":44},
            {"id":"f2","kind":"date","signer":"1","page":1,"x":300,"y":620,"w":90,"h":20}],
  "sender":{"name":"Grace Hopper","email":"<a connected account>"},
  "message":"Here is the agreement we discussed.","in_order":true,"remind_days":3,"expire_days":30}'
# 3. Send. 403 person_sends: it goes outside, so give the owner the link below.
curl -sk -X POST -H "$H" $U/api/signatures/<id>/send
```

- Field kinds: `signature`, `initials`, `date` (filled in for them), `name`, `title`, `company`,
  `text`, `checkbox`. Each signer needs one required signature.
- Find where fields go by reading the PDF (`pdftotext -bbox contract.pdf -` gives points from the
  top left), then look at the page: open `<amux>/#view=craft&open=signatures&item=<id>`.
- That same link is what you give the owner to check and send. A refusal says what is missing in
  one sentence.
- Status: `GET /api/signatures/<id>` (`status`, `signers[].state`, `history`, `mail_problems`).
  Finished: `/finished` is the signed PDF, `/audit` the record.
- Also: `/remind`, `/void {"reason"}`, `/copy`, `/template {"name"}`, and `/signers/<n>` with a new
  name or email to correct someone (their old link stops working).

Never sign for anyone, and never read a signer's code out of a mailbox to sign as them. The one
exception is a test on the owner's own address that the owner asked for.
