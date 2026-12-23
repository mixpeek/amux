# Rich answers in every chat

Owner, 2026-12-23: "in chat (home chat, worker chat, etc.) we should have the same kind of rich output
as chatgpt use craft anything to reverse engineer it and do that for any sort of chat ux in amux".

What ChatGPT's app builds an answer from was read with Craft Anything (its file inventory and the
labels its interface shows) and from the owner's screenshot. amux draws the same kinds of block with
its own code, tokens and icons; none of the app's code or art is used.

| Block | ChatGPT | amux |
|---|---|---|
| Link to a service | the source's icon before the words | `_richSource`: Gmail, Drive and Docs, Calendar, Slack, Telegram, GitHub. No request goes out for any other site's icon. |
| Table | ruled rows, Copy and Expand on hover | `.rich-table`: Copy (a table into a document, tabs into text), Expand to full screen with Copy and Download CSV |
| Code | language, Copy, Download | `.chat-code`: the same, highlighted in the theme's colours |
| Diagram | Mermaid, expand | `_mermaidHydrate`, which Markdown already had |
| File at the end | a card: icon, name, Open, "Choose where to open" | `.rich-files`: up to four files the answer names, Open and the file link's menu. More than four is already a list, so no cards. |
| Under the answer | icons for copy and read aloud, then the time | the same, with their words for a screen reader |

## One layer

`_richHtml(html, {files, live})` in app.js takes sanitized, linked HTML. Every chat calls it: a chat and
a worker's Chat tab (`_chatMarkdown`), Messages posts (`_cvBodyHtml`), Home's worker chats and answers
(`_cvEnrichHtml`), Ask (`_askFormat`) and a factory's talk. A new chat surface calls it too.
`live` is the streaming tail: it skips highlighting, which the settled block gets once.
`files` is off for a person's own post and for a post whose pictures already show as thumbnails.

Models write plain Markdown. `RICH_ANSWERS` (chat_threads.rs) tells a chat how it is drawn, so it links
what it cites and names files by full path.

## Not done

Math, source hover cards with several citations, and running or previewing code in place.
