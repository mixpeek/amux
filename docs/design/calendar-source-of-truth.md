# The amux calendar as the source of truth

Owner, 2026-12-16: "open up Google Calendar UI and basically mirror everything
in Google Calendar and build it into the amux calendar. It should be the point
where the amux calendar becomes the source of truth for calendars across all
of the calendars that I have."

## What "source of truth" means here

Every calendar of every connected account (11 Google accounts today, each with
the full `auth/calendar` scope) is visible and editable in amux, and every
change made in amux is written to Google at once. Google stays the store: amux
keeps no copy of a Google event, so there is nothing to reconcile and no
second version to drift. The person never has to open Google Calendar to read,
plan, answer or change anything.

amux's own events (`/api/cal-events`, published as the iCal feed) remain for
things with no Google home. New events default to the owner's primary Google
calendar; amux's local calendar is one more choice in the picker.

## Where it stood

| | Google Calendar | amux before |
|---|---|---|
| Read every account and calendar | yes | yes, live, per visible window |
| Calendar colors, RSVP state shown | yes | yes |
| Create | yes | title, time, guests only |
| Edit, drag to move, resize | yes | no |
| Delete | yes | no |
| RSVP yes / no / maybe | yes | no |
| Repeating events (this / all) | yes | no |
| Meet link, location, reminders, busy/free, visibility, event color | yes | no |
| Move to another calendar | yes | no |
| Views: day, week, month, year, schedule, 4 days | yes | day, week, month, list |
| Mini month, calendar list with "display only this" | yes | a popover list |
| Quick create popover on click, drag to create | yes | modal on click |
| Event details card (join, guests and their answers, edit, delete) | yes | read-only modal |
| Search events | yes | no |
| Keyboard shortcuts (c, t, j/k, d/w/m/y/a/x, /, e, delete, ?) | yes | no |
| Current time line, working hours, week start, weekends, declined events | yes | partial |
| Time zone shown and changeable per event | yes | no |
| Find a time (guests' free/busy) | yes | no |
| Appointment schedules / booking pages | yes | out of scope (see below) |

## Stages

1. **Write path (server).** `PATCH`, `DELETE`, `rsvp` and `move` on
   `/api/gcal/events/{account}/{calendar}/{event}`, and a create that takes
   every editor field (all day, location, time zone, repeat rule, guests,
   reminders, color, busy/free, visibility, Meet). Repeating events take
   `scope=this|all`; editing all moves every occurrence by the same amount
   rather than re-anchoring the series on one date. Anything that emails
   guests (`notify`, invites, RSVP replies) goes through the existing owner
   gate: the owner from the dashboard may send, a worker is refused. Each
   write drops that account's cached windows so the next read shows it.
2. **Editing in the grid.** Drag to move, drag the edge to resize, drag across
   empty time to create; each writes through and rolls back with a message if
   Google refuses. A change to a repeating event asks "This event / All
   events", as Google does.
3. **Event card and editor.** Click shows Google's details card: time, repeat,
   calendar, location, join button, guests with their answers, description,
   and Yes / No / Maybe, edit, delete, duplicate. The editor has every field
   in stage 1, a calendar picker across all accounts, and guest editing.
4. **Layout and navigation.** Google's frame: Today, back and forward, the
   date title, a view switcher (Day, Week, Month, Year, Schedule, 4 days), a
   left side with Create, the mini month and the calendar list grouped by
   account with colors, show/hide and "display only this". Search across the
   visible accounts. Google's keyboard shortcuts. Phone: the same as a bottom
   sheet and swipe between days.
5. **Settings that matter.** Week start, show weekends, show declined events,
   default event length, working hours, the default calendar for new events,
   and the main time zone.

Each stage ships with an e2e spec against a fake Google (the route is stubbed
at the network layer, the dashboard and server are real) and a live check
against one of the owner's own accounts with a throwaway event that is
deleted afterwards.

## Out of scope for now, and why

- **Appointment schedules and booking pages.** Google's public booking pages
  are a separate product; the owner's booking link is mixpeek.com/demo.
- **Find a time across other people's calendars.** Needs free/busy for people
  outside the connected accounts; worth doing after stage 4.
- **Tasks inside the calendar.** amux's board is the task system; board due
  dates already show as a layer.
