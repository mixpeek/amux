# The Email tab in Gmail's layout

Owner, 2026-12-22: "Use amux browser/computer use to reverse engineer Google
Calendar and email and bake into amux (calendar and email tabs)".

## How it was read

The amux browser profile reached Google's sign-in page (Google binds a session
to the browser that signed in), so the second rung was used: CDP into the
owner's Chrome, new tabs on `mail.google.com` and `calendar.google.com`, and
screenshots of each. The amux tabs were captured the same way through
Playwright against the live server, and the two compared side by side.

The Calendar tab already had Google's frame and write path (see
`calendar-source-of-truth.md`), so it took two visual fixes. The Email tab was
a ranked list with Keep and Reject buttons and twelve account pills, with no
way to open a conversation, file it, or write. That is where the work went.

## Email: what Gmail does, and what amux now does

| Gmail | amux Email tab |
|---|---|
| Compose button, top left | same; floating window bottom right (full screen on a phone) with From, To, Cc, Bcc, Subject, signature on |
| Folder rail: Inbox, Starred, Snoozed, Important, Sent, Drafts, All Mail, Spam, Trash, with unread counts | same, counts from Gmail's labels API |
| User labels under the folders | same, with unread counts |
| Search box searching all mail with Gmail syntax | same, passed straight to Gmail's `q` |
| Toolbar: select all, refresh, bulk actions, "1-50 of 3,613", older/newer | same |
| One row per conversation: "me, Pascal 2", subject - snippet, date, bold if unread | same (`/api/gmail/threads`) |
| Hover on a row: archive, delete, mark read/unread | same |
| Open conversation: subject and labels, each message a card, older ones folded | same; HTML bodies in a sandboxed frame with no scripts |
| Reply, Reply all, Forward | same; reply is inline and threaded (In-Reply-To, References, threadId) |
| Attachments as chips | same; images and PDF open inline, anything else downloads |
| "Conversation archived. Undo" | same |
| Keyboard: c / j k o u e # ! s x r a f, Shift+I, Shift+U, g then i s t d a | same |
| Account switcher | one picker for every connected mailbox |

amux's own folders stay in the rail under "amux": Priority (the old ranked
inbox), Approved, Rejected and Scheduled sends.

## Server

`integrations/gmail_mailbox.rs`, a child of `integrations/email.rs` so it
reuses `GmailClient::api` (token refresh, the 401 retry, `invalid_grant`):

- `GET /api/gmail/threads?account=&label=&q=&page_token=&max=`: one page of
  conversations. Metadata for the page is fetched 10 at a time; the legacy
  `/api/gmail/inbox` did one serial request per message.
- `GET /api/gmail/counts?account=`: labels plus unread and total counts.
- `POST /api/gmail/threads/modify {account, ids, add, remove}`: archive
  (remove INBOX), star, read, spam, on whole threads.
- `POST /api/gmail/threads/trash {account, ids, undo}`: delete and restore.
- `GET /api/gmail/attachment?account=&message=&id=&filename=&mime=`.
- `POST /api/gmail/send` now takes `cc`, `bcc`, `references` and `signature`;
  without them it sends exactly what it sent before.

Writes are the owner's: a worker's call is refused (403 `owner_mailbox`), as
the send already was, and the human-proof gate applies.

## Calendar

- Event chips put the title first and the time under it; a short event is one
  line, as Google draws them.
- The "now" dot sits where the red line starts in today's column, not on the
  time axis.

## Not done

- **Saving drafts.** Closing the compose window discards it. Gmail autosaves.
- **Attachments when composing or forwarding.** The forward says so in the
  window.
- **Snooze, labels from the toolbar, filters, settings.** Snoozed is listed
  (`in:snoozed`) but there is no snooze action, since Gmail's API has none.
- **Remote images** in an HTML message load as the message asks; Gmail proxies
  them. The frame sends no referrer.
