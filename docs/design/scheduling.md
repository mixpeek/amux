# Scheduling

Pages where people book time with you, in Craft > Scheduling. The owner asked on 2026-12-24 for
Calendly's job done inside amux.

## What it does

- **Event types:** length, place, color, hours, questions, buffers, notice, days ahead, a daily
  limit, seats for group events, and a page to send guests to afterwards.
- **Hours:** weekly ranges and hours for one date, in a time zone. Event types can share them.
- **The guest page** at `/pub/book/<name>`: a month, times in the guest's zone, a short form. The
  confirmation links to a page where the guest can move or cancel.
- **One-time links** book once, even while the page is off. **Polls** let a group vote on times.

- **Its own address:** Settings > Domains, or Settings here. `cal.example.com/ada/30`.

## Rules

- **One booking per time.** Google is read first. The free times are then worked out again inside
  the database write that stores the booking, and amux has one writer.
- **The page promises only what will happen.** It says an invitation is coming only
  when a calendar is chosen and invitations are on. A meeting on no calendar says so
  in Meetings, and can be put on one later.
- **A calendar that cannot be read books nothing.** The page says to try again.
- **A booking is kept even if Google refuses the event.** The meeting shows why, with a button to
  try again.
- **A worker drafts and a person publishes.** Turning a page on, changing one that is on and
  canceling on a guest are for a person (`person_only`).
- Guests never see other guests, why a time is busy, or a page that is off.

## Where things are

`api/bookings/slots.rs` works out times with no I/O. `mod.rs` is the host's side at `/api/bookings`,
`public.rs` the guest's at `/pub/book`. Tables start with `bk_`.

Log verdicts: `booking_made`, `booking_refused`, `booking_calendar_unread`,
`booking_calendar_failed`, `booking_rate_limited`.

## Not built

Routing forms, payments, round robin and shared hosts, reminder emails (Google sends its own), and
holidays as a list.
