# The board, after Linear

The owner asked on 2026-12-23 for Linear's Mac app to be studied and its findings applied to
the amux board: the global one and each worker's.

## How it was studied

- Linear 1.32.10 on this Mac, looked at read-only through `amux computer mac`: the
  Engineering board, a card's right-click menu, and one selected card.
- After those screens the driver refused further access to Linear for this worker, and a
  Needs-you card asks the owner for it. The Display menu, a drag in progress and an open issue
  were not seen in the app.
- For those, Linear's public docs: board layout, display options, assigning issues, triage.
- No Linear code or artwork was read or copied. The status glyphs here are drawn for amux.

## What Linear does, and what amux does now

| Seen in Linear | On the amux board |
| --- | --- |
| Tabs pick the slice (Active, Backlog, All). Setup sits behind one Display button. | Tabs: Active, Needs you, My tasks, Backlog, All. Layout, order, people or workers, saved views, groups, export and nudges are behind Display. |
| Empty and hidden columns become rows in "Hidden columns" at the end, with counts. A card can be dropped on one. | Same. Each tab hides its own set, and a column you show or hide stays that way for that tab. A typed search shows every column with a hit. |
| A column header is a glyph, a name, a count, `⋯` and `+`. | Same. Entry rules, hiding and moving every card are in `⋯`. The rules still appear when a card is moved. |
| A card is its id, its assignee, a status glyph with the title, and a few quiet chips. No description. | Same. A chip appears only for something wrong or due. The description line shows only for a search that matched it. |
| Right-click lists properties with their keys (S status, A assignee). | Same, with one picker for status and worker used everywhere. |
| X selects, Shift extends, a floating bar acts on the selection. | Same, plus Cmd-click. Dragging one selected card moves them all. |
| Properties sit in a sidebar and save when set. | Same. The Edit form is still there for text, groups and gates. |
| An issue has a person responsible and an agent it is delegated to. | A card shows the worker on it. The open card also names who filed it, who asked for it and who reviews it. |
| Declining in triage offers a comment. | Approve and Decline take words, and the words are kept (below). |

## Words that teach

Text typed with Approve or Decline is sent to the worker, noted on the card, and appended to
that worker's memory through `POST /api/workers/{id}/memory`. Every launch loads that memory, so
the lesson outlives the turn that received it. The write is owner-only on the server, versioned,
and editable in the worker's Memory tab.

- A decision with no words adds nothing.
- A plain answer adds nothing, since it settles one question.
- If the memory write fails, the toast says so and the decision stands.
- Only decisions made in the dashboard are covered (the card and the needs-input queue).

## Keys

| Key | Does |
| --- | --- |
| Arrows, J, K | Move between cards; in an open card, J and K step to the next one |
| Enter, Space | Open |
| X, Shift-click, Cmd-click | Select |
| S, A | Status, worker |
| Esc | Clear the selection or close |

## Not done

- Linear's priority field. amux cards have none, and adding one is a server change.
- Selecting several cards by touch. A phone opens a card and changes it there.
