# Connectors consolidation: audit of every third-party connection

Status: audit done 2026-12-24, consolidation in progress. Owner: `amux-frustrations`.
Parent: `docs/design/connectors.md`. Request: MSG-165372 ("audit all 3p connections in
connectors and make it consolidated: social, calls, gmail/cal all in connectors").

Vision: A8 (reuse the paradigm that exists), A5 (a status says whether it was measured).

## The rule this audit applies

Settings > Connectors (`GET /api/connectors`, `connectors.rs` `REGISTRY`) is the one place a
third-party connection is set up and read. Each row says where its credential lives, whether
it is connected (measured, never assumed), and how to connect or disconnect it. Feature
surfaces (Social, Calls, Email, Calendar, Outbound, CRM) read their connection from the
registry and link to its card. A store can stay where it is when moving it would break a
running integration; the registry describes the store rather than copying it.

## Inventory (measured against the live server on 2026-12-24)

"In registry" means the id appears in `GET /api/connectors`. Credential stores: `env` is
`~/.amux/server.env`; `google store` is `~/.amux/connectors/google/<account>.json` mirrored to
`~/.amux/gmail-tokens/`; `social store` is `<KEY>_<ACCOUNT>` in server.env written by the
browser grant (`social_oauth.rs`); `profile` is a saved amux browser profile's cookie jar.

| Third party | Credential store | Configured in | Used by | In registry | Status before |
|---|---|---|---|---|---|
| Gmail | google store, gmail-oauth-client.json | Connectors (Google card); CRM mailbox "Connect" called `/api/gmail/auth` directly | Email tab, CRM sends, Outbound | yes, `google-gmail` | measured (canary per account) |
| Google Calendar | google store | Connectors (Google card) | Calendar tab (gcal layer), `/api/gcal` | yes, `google-calendar` | measured |
| Google Drive, Admin | google store, service account | Connectors (Google card) | workers via token mint | yes | measured |
| YouTube | google store (brand channels as `<label>@youtube.brand`) | Connectors, folded INTO the Google card beside Gmail | Social (posting, analytics) | yes, `google-youtube`, category Google | measured, but shown as a Gmail-family service |
| X | env `X_ACCESS_TOKEN`, social store, profile `ethan` | Connectors | Social (API, else browser) | yes | connected; source labelled "gmail-oauth-client.json (reused)" |
| LinkedIn | env, social store, profile `ethan` | Connectors | Social (API, else browser) | yes | same wrong source label |
| Instagram | env, social store | Connectors | Social | yes | same wrong source label |
| TikTok | profile `ethan` (`AMUX_TIKTOK_PROFILE_<ACCOUNT>`) | nowhere; the connector asks for `TIKTOK_ACCESS_TOKEN`, which nothing posts with | Social (browser publisher only) | yes | "Needs credentials" while Social posts through the browser |
| Threads | profile `ethan` (`AMUX_THREADS_PROFILE_<ACCOUNT>`) | nowhere; connector asks for `THREADS_ACCESS_TOKEN` | Social (browser publisher only) | yes | "Needs credentials" while Social posts |
| Facebook Page | env | Connectors | Social API pass-through | yes | key presence |
| Bluesky, Reddit, dev.to | env | Connectors | Social verbs, publishing | yes | key presence |
| Twilio + xAI (calls) | env (`calls_bridge::KEYS`) | Connectors (`phone`) | Calls tab | yes, `phone` | key presence; Calls tab linked to the Connectors list, not the card |
| Slack (OAuth) | `~/.amux/connectors/slack/` | Connectors | workers | yes | measured |
| Slack bot, Discord, Telegram, Mattermost, WhatsApp Cloud API | env | Connectors | chat bridge | yes | key presence |
| WhatsApp (owner's own account, linked device) | `bridge/whatsapp_native` session store | Outbound only ("Link WhatsApp" prompt) | Outbound sends, CRM steps | NO | measured in `/api/whatsapp/status`, invisible in Connectors |
| Apple Health | device upload | Connectors (device row) | gainz | yes | measured (last upload) |
| Granola | env | Connectors | notes | yes | key presence |
| Vault secrets | encrypted vault | Vault tab | workers' environment | n/a | separate store, see below |
| Model providers (Anthropic, OpenAI, Gemini) | login rotator, `apikey-setup-modal` | Settings, first-run modal | every worker | n/a | out of scope: these run workers, they are not integrations a feature uses |

## Discrepancies

1. **YouTube sits inside the Google (Gmail) card.** The registry gives it category `Google`
   because it shares the Google OAuth client, and the dashboard folds every `google-*` row
   into one card, so the brand channel `mixpeek@youtube.brand` showed up as a Google account
   with a YouTube chip next to the mailboxes. YouTube is a social channel that Social posts to.
2. **TikTok and Threads read "Needs credentials" while Social posts to them.** Both publish
   through the amux browser profile `ethan`. The connector only checks an API token that no
   code path posts with, so Connectors and Social disagree about the same fact.
3. **The credential source is mislabelled for social accounts.** A connector whose key is set
   only as a named account (`X_ACCESS_TOKEN_MIXPEEK`) fell through to the label
   "gmail-oauth-client.json (reused)", a Google file that has nothing to do with X.
4. **The owner's WhatsApp link is configured only in Outbound** and is absent from Connectors,
   while the unrelated WhatsApp Cloud API bot is the only WhatsApp row there.
5. **Feature surfaces do not link to their connector.** Social shows platform "gates" as
   prose with no status or link. Calls links to the Connectors list rather than the phone card.
   Email says "Connect one in the Connectors tab" as plain text. CRM's mailbox "Connect" mints
   a Gmail-only grant through `/api/gmail/auth`, a second connect flow beside the connector
   broker's union grant.
6. **No connector says which features use it,** so a reader of Connectors cannot tell that
   `phone` is the Calls tab or that `google-youtube` is Social.
7. **Vault secrets are a second key store.** A worker secret in the Vault reaches that
   worker's environment; connectors read server.env. The two never meet, which is correct for
   worker-only secrets, so the consolidation leaves the Vault alone and names the boundary:
   a third party that a FEATURE uses belongs in Connectors; a key only one worker's own code
   uses belongs in the Vault. This audit did not read the Vault's contents.
8. The Settings "Every other server setting" editor can also write connector keys. It is a
   generic env editor and stays, since Connectors writes through the same
   `set_server_env_key` path.

## Consolidation (what changes)

- Registry: every row carries `used_by` (feature and dashboard view), so Connectors links to
  the feature and the feature links back.
- Registry: TikTok, Threads, X and LinkedIn carry a `browser` leg, measured from the publisher
  profile's cookie jar (`measured`, `signed_in`, `profile`, `site`). A row whose API token is
  missing but whose browser profile holds a live login reads `connected` with `via: browser`;
  an unreadable jar says `measured: false` rather than guessing.
- Registry: the credential source names what was actually found (server.env, the named
  accounts, the browser profile); the Google client-file label is only used for Google rows.
- Registry: `whatsapp-personal` is a device row whose status is the linked-device state, and
  Connect runs the existing Outbound link flow.
- `GET /api/social` platforms carry their `connector` id.
- Dashboard: YouTube is its own card under Social; the Google card holds Gmail, Calendar,
  Drive and Admin. The drawer lists "Used by" with links. Social, Calls, Email, Calendar and
  CRM link to the exact connector card (`_connGoto`), and CRM's mailbox connect goes through
  the connector broker.

## Left as is, on purpose

- Token files stay where they are (`~/.amux/connectors/`, `~/.amux/gmail-tokens/`): Gmail,
  Calendar and every worker mint read them today.
- `TIKTOK_ACCESS_TOKEN` and `THREADS_ACCESS_TOKEN` stay as the API route for when those apps
  pass review; the browser leg is reported beside them.
