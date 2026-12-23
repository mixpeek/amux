# Messages as the team's chat

Owner, 2026-12-23 (MSG-164268): "reverse engineer Slack ... Incorporate it in the global messages
capability where, with different users, we can do multiplayer, coordination, and threads with
workers. Without workers: tag workers, tag users ... an amux version of Slack."

Server: `api/conversations.rs` and `api/conversations/collab.rs`. Dashboard: the `_cv` code in
`app.js`. Tests: `tests/conversation_collab.rs`, `e2e/messages-team-chat.spec.ts`.

## How Slack was read

- **Seen on screen.** One capture of the Mac app (4.53) through `amux computer mac`, read-only:
  the sidebar, a thread, and the composer.
- **The app bundle.** The Mac app is an Electron shell. A scan of its archive found window,
  settings and log screens and no message features, so the features come from Slack's servers and
  the bundle does not describe them.
- **General knowledge of the product** for everything else: Activity, Later, scheduled messages,
  group messages, broad mentions, user groups, commands.

No Slack code, artwork, sound or text is used here. The behaviour is rebuilt on amux's own parts.

## What exists

| Slack | amux | Where |
|---|---|---|
| Channels, direct messages, threads, reactions, pins, search, unfurls, typing, presence | already here | `conversations.rs` |
| Threads inbox, follow and unfollow | Threads | `GET /api/conversations/threads` |
| Activity | Activity (was Mentions): mentions, thread replies, reactions | `GET .../activity` |
| Later and reminders | Later, `/remind` for a note, "Remind me" on a post (`924cf42b4`) | `.../saved`, `reminders.rs` |
| Drafts & sent, scheduled messages | Drafts & sent, "Send later", `/schedule` | `.../drafts`, `.../{conv}/schedule` |
| Group messages | `m:<key>,<key>,...`, people and workers together | `Conv::Room` |
| `@here` `@channel` `@everyone`, user groups | the same, plus `@workers` | `expand_mentions`, `.../usergroups` |
| Also send to the channel | the same, and `amux post --thread N --broadcast` | `conversation_posts.broadcast` |
| Star, sections, mute, leave, notification level | conversation menu | `.../{conv}/prefs` |
| Topic, status, pause notifications | the same | `.../{conv}/topic`, `.../status` |
| Mark unread | already here (`924cf42b4`) | `reminders.rs` |
| Forward, emoji picker, formatting, commands | post and composer menus | `app.js` |

## Working with workers

- Mention a worker in any conversation and it answers in that post's thread, with the thread as its
  context. Later replies in the thread reach it without another mention.
- In a group message with one person, a post that names nobody reaches every worker in it. With two
  or more people, only the workers named are started, so people can talk among themselves.
- `@workers` reaches the channel's own workers. The page says how many before sending, and the
  server refuses more than 20, because each one is a full turn.
- A worker's own `@here`, `@channel`, `@everyone` and `@workers` reach nobody.
- "Give to a worker" on any post hands it over in that post's thread. "Make a task" files a card.

## Decisions

- **Broad mentions become ordinary mention keys when the post is stored.** Unread counts, delivery,
  access and notifications needed no second path.
- **A scheduled post is marked sent in the transaction that writes it.** A restart neither loses nor
  repeats it. Access is judged when it goes out.
- **A forward is filled in by the server** from a post the sender can read, so words cannot be put
  in someone's mouth.
- **Anyone who reads a channel can set its topic.** Creating, archiving and membership stay with the
  owner and admins.
- **The owner is not let into other people's group messages**, the rule direct messages follow.

## Left out

Huddles between people, canvases, lists, Workflow Builder, the app directory, shared channels with
other companies, custom emoji, and scheduling a message with attachments. Calls with a worker are
Converse. amux schedules and event subscriptions cover much of what workflows do.
