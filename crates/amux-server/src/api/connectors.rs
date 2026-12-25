//! Connectors (integrations): the provider registry + list/status + the secure
//! credential paste. A connector is NOT a new subsystem — scope, env, MCP and
//! browser are the primitives it composes (docs/design/connectors.md,
//! docs/design/connectors-setup.md). This module owns only what those
//! primitives do not:
//!
//!   1. the PROVIDER REGISTRY ([`REGISTRY`]) — a const table so "add another
//!      connector" is one row plus the owner supplying its client/key. This is the
//!      trivial-to-add mechanism the design promises; the tab renders whatever
//!      the registry declares, so a new provider needs no new endpoint or UI.
//!   2. `GET /api/connectors` — every provider with its connection STATUS, the
//!      env-var NAMES it needs and whether each is SET (masked, never the
//!      value), the OAuth redirect URI to register, and the human setup note.
//!   3. `POST /api/connectors/{id}/credentials` — the owner pastes a key/secret in
//!      the tab; it is written to `~/.amux/server.env` (the ONE place credential
//!      VALUES live — never the repo, never the DB, never a log) via
//!      [`crate::api::settings::set_server_env_key`], redacted from logs, and
//!      only ever echoed back masked.
//!   4. the OAUTH BROKER (AMUX-3192, the owner 2026-08-20: "I only need to do it
//!      once for each account") — `auth` starts a grant (state + PKCE +
//!      pending file), the public `callback` exchanges the code and writes the
//!      per-account token store (`~/.amux/connectors/<family>/<account>.json`,
//!      mirrored into `~/.amux/gmail-tokens/` when the grant covers Gmail),
//!      `token` hands any worker a live bearer (SA delegation or the stored
//!      user grant, refreshed by the broker), and `GET /api/connectors/accounts`
//!      is the consolidated per-account health view with the one reconnect
//!      action per broken account. See the broker section below.
//!
//! SCOPE (global / group / worker) is the existing `connectors` scope
//! capability (scope.rs); the tab drives it through `PUT /api/scope` with
//! `capability=connectors`, so this module never re-implements scoping. That is
//! the whole point of the design: a connector is a scopable capability, and the
//! precedence, write-authorization and audit row come from the scope primitive
//! for free.
//!
//! Single-codebase rule: nothing here branches on cloud vs local. A connector
//! is configured or it is not (env presence), and the gateway injects whatever
//! differs. The redirect URI follows [`crate::config::canonical_port`] so it is
//! correct in the 8824 laptop and the 8822 container without a build flag.

#[path = "declared_oauth.rs"]
mod declared_oauth;
#[path = "social_oauth.rs"]
mod social_oauth;
pub(crate) use social_oauth::{refresh_social_token, sweep_social_tokens, Refresh};

use super::AppState;
use crate::config::{amux_home, canonical_port, parse_env_file};
use crate::integrations::email::{
    DEFAULT_TOKEN_URI, HttpTransport, ReqwestTransport, base64url_nopad, connected_accounts_in,
    html_escape,
};
use crate::integrations::{google_grant, oauth_store};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Broker context: the HTTP transport (mockable in tests, like
/// [`super::gmail_auth::GmailAuthCtx`]) plus the amux home the token store
/// lives under. Broker and provider tests share this boundary; credentials
/// and the dashboard inventory use the process home.
pub struct ConnectorsCtx {
    pub http: Arc<dyn HttpTransport>,
    pub home: PathBuf,
}

fn default_ctx() -> Arc<ConnectorsCtx> {
    Arc::new(ConnectorsCtx {
        http: Arc::new(ReqwestTransport::new()),
        home: amux_home(),
    })
}

/// Auth model for a provider. OAuth needs a client id/secret plus a browser
/// grant; ApiKey needs one pasted secret. Not every connector is OAuth —
/// Granola is key-only — and the registry says so per row rather than assuming.
#[derive(Clone, Copy)]
enum Auth {
    ApiKey {
        key_env: &'static str,
    },
    /// Several keys pasted together, no browser grant (a chat bridge bot:
    /// a token plus the ids and secrets its webhook needs).
    ApiKeys {
        keys: &'static [&'static str],
    },
    OAuth2 {
        client_id_env: &'static str,
        client_secret_env: &'static str,
        /// Path this family's callback route is mounted at. Slack joins it to
        /// the canonical origin as its redirect URI. Google connectors do NOT:
        /// they hand Google the gmail redirect URI instead (the one already
        /// registered on the shared client — see [`google_redirect_uri`]), and
        /// the gmail callback delegates their states back to this module.
        callback_path: &'static str,
        scopes: &'static str,
    },
    /// Username + password exchanged server-side for a session token — no
    /// browser redirect, no client secret. Self-hosted services (Mattermost)
    /// also need a configurable server URL, since unlike Slack/Google there
    /// is no single fixed public API host.
    LoginPassword {
        username_env: &'static str,
        password_env: &'static str,
        base_url_env: &'static str,
    },
    /// A device pushes the data and nothing is pasted or granted here: Apple
    /// Health has no cloud API, so the amux iPhone app reads it and uploads
    /// (api/healthkit.rs). Status comes from what the device last sent.
    Device {
        /// Where the owner connects it, shown in the tab.
        connect: &'static str,
    },
}

#[derive(Clone, Copy)]
struct Provider {
    id: &'static str,
    label: &'static str,
    category: &'static str,
    auth: Auth,
    /// One-line note about what the owner must do out-of-band (a plan tier, admin
    /// consent, an API to enable). Shown in the tab; empty for none.
    setup_note: &'static str,
    /// A docs/console URL the tab links for setup; empty for none.
    docs: &'static str,
    /// A cheap authenticated endpoint the Test button hits to verify the
    /// credential actually WORKS, not merely that it is present (AMUX-3339).
    /// GET with `Authorization: Bearer <cred>`; 2xx means the connection is live.
    test_url: &'static str,
}

/// The registry. Add a connector by adding a row here (plus the owner supplying its
/// client id/secret or API key). The five in the design plus Slack.
const REGISTRY: &[Provider] = &[
    Provider {
        id: "apple-health",
        label: "Apple Health",
        category: "Health",
        auth: Auth::Device {
            connect: "On your iPhone, open this page in the amux app and tap Turn on Apple Health, then allow the kinds of data to share. The phone uploads to this server; Apple Health has no cloud API.",
        },
        setup_note: "Health data is sensitive: only the workers allowed in this connector's scope read it (gainz alone until you allow another). The iPhone app needs the HealthKit build (TestFlight).",
        docs: "",
        test_url: "",
    },
    Provider {
        id: "granola",
        label: "Granola",
        category: "Notes / transcripts",
        auth: Auth::ApiKey {
            key_env: "GRANOLA_API_KEY",
        },
        setup_note: "Business or Enterprise plan required to mint a key: Granola desktop -> Settings -> Connectors -> API keys (grn_...). Key-only, no OAuth.",
        docs: "https://public-api.granola.ai",
        test_url: "https://public-api.granola.ai/v1/notes?limit=1",
    },
    Provider {
        id: "google-gmail",
        label: "Gmail",
        category: "Google",
        auth: Auth::OAuth2 {
            client_id_env: "GOOGLE_OAUTH_CLIENT_ID",
            client_secret_env: "GOOGLE_OAUTH_CLIENT_SECRET",
            callback_path: "/api/connectors/google/callback",
            scopes: "https://www.googleapis.com/auth/gmail.modify",
        },
        setup_note: "Enable the Gmail API on the GCP project. All Google connectors share one OAuth client; register the redirect URI below on it.",
        docs: "https://console.cloud.google.com/apis/library/gmail.googleapis.com",
        test_url: "https://gmail.googleapis.com/gmail/v1/users/me/profile",
    },
    Provider {
        id: "google-calendar",
        label: "Google Calendar",
        category: "Google",
        auth: Auth::OAuth2 {
            client_id_env: "GOOGLE_OAUTH_CLIENT_ID",
            client_secret_env: "GOOGLE_OAUTH_CLIENT_SECRET",
            callback_path: "/api/connectors/google/callback",
            scopes: "https://www.googleapis.com/auth/calendar",
        },
        setup_note: "Enable the Google Calendar API on the GCP project (shares the one Google OAuth client).",
        docs: "https://console.cloud.google.com/apis/library/calendar-json.googleapis.com",
        test_url: "https://www.googleapis.com/calendar/v3/users/me/calendarList?maxResults=1",
    },
    Provider {
        id: "google-drive",
        label: "Google Drive",
        category: "Google",
        auth: Auth::OAuth2 {
            client_id_env: "GOOGLE_OAUTH_CLIENT_ID",
            client_secret_env: "GOOGLE_OAUTH_CLIENT_SECRET",
            callback_path: "/api/connectors/google/callback",
            // Drive + Docs: the DWD service account is granted both, and editing a
            // Doc (the common follow-on to creating a Drive file) needs the Docs
            // scope. A minted token from /token therefore works for both APIs.
            scopes: "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/documents",
        },
        setup_note: "Enable the Google Drive + Docs APIs on the GCP project (shares the one Google OAuth client).",
        docs: "https://console.cloud.google.com/apis/library/drive.googleapis.com",
        test_url: "https://www.googleapis.com/drive/v3/about?fields=user",
    },
    Provider {
        id: "google-admin",
        label: "Google Admin",
        category: "Google",
        auth: Auth::OAuth2 {
            client_id_env: "GOOGLE_OAUTH_CLIENT_ID",
            client_secret_env: "GOOGLE_OAUTH_CLIENT_SECRET",
            callback_path: "/api/connectors/google/callback",
            scopes: "https://www.googleapis.com/auth/admin.directory.user.readonly https://www.googleapis.com/auth/admin.directory.group.readonly",
        },
        setup_note: "Needs a Workspace super-admin. Enable the Admin SDK API and consent the admin.directory scopes as the super-admin, or use a service account with domain-wide delegation.",
        docs: "https://console.cloud.google.com/apis/library/admin.googleapis.com",
        test_url: "https://admin.googleapis.com/admin/directory/v1/users?maxResults=1&customer=my_customer",
    },
    Provider {
        id: "google-youtube",
        label: "YouTube",
        category: "Google",
        auth: Auth::OAuth2 {
            client_id_env: "GOOGLE_OAUTH_CLIENT_ID",
            client_secret_env: "GOOGLE_OAUTH_CLIENT_SECRET",
            callback_path: "/api/connectors/google/callback",
            scopes: "https://www.googleapis.com/auth/youtube.upload https://www.googleapis.com/auth/youtube.readonly https://www.googleapis.com/auth/yt-analytics.readonly",
        },
        setup_note: "Enable the YouTube Data API v3 and YouTube Analytics API. For a Workspace channel, delegate these scopes to the domain's service account (GOOGLE_SA_KEY_FILE_<DOMAIN>). Uploads stay private until Google's YouTube API audit passes. Posting goes through /api/social.",
        docs: "https://console.cloud.google.com/apis/library/youtube.googleapis.com",
        test_url: "https://www.googleapis.com/youtube/v3/channels?part=id&mine=true",
    },
    Provider {
        id: "slack",
        label: "Slack",
        category: "Chat",
        auth: Auth::OAuth2 {
            client_id_env: "SLACK_CLIENT_ID",
            client_secret_env: "SLACK_CLIENT_SECRET",
            callback_path: "/api/connectors/slack/callback",
            scopes: "channels:read chat:write channels:history",
        },
        setup_note: "Create the Slack app with the link below (it fills in the redirect URI and scopes), then paste its client id + secret from the app's Basic Information page.",
        docs: "https://api.slack.com/apps",
        test_url: "https://slack.com/api/auth.test",
    },
    // The chat bridge's bots (bridge/adapters.rs): conversations linked to
    // workers and groups through messages.
    Provider {
        id: "whatsapp",
        label: "WhatsApp",
        category: "Chat",
        auth: Auth::ApiKeys {
            keys: &["WHATSAPP_TOKEN", "WHATSAPP_PHONE_NUMBER_ID", "WHATSAPP_APP_SECRET", "WHATSAPP_VERIFY_TOKEN"],
        },
        setup_note: "Create a Meta app with the WhatsApp product (developers.facebook.com). Paste the access token, the phone number id, the app secret, and a verify token you choose. Set the webhook to <public amux URL>/api/bridge/hook/whatsapp with that verify token and subscribe to messages. Then message the number and send /link <worker or group>.",
        docs: "https://developers.facebook.com/docs/whatsapp/cloud-api/get-started",
        test_url: "",
    },
    Provider {
        id: "slack-bot",
        label: "Slack bot",
        category: "Chat",
        auth: Auth::ApiKeys {
            keys: &["SLACK_BOT_TOKEN", "SLACK_SIGNING_SECRET"],
        },
        setup_note: "In your Slack app, add the chat:write, im:history and channels:history bot scopes, install it, and paste the bot token and signing secret. Point Event Subscriptions at <public amux URL>/api/bridge/hook/slack (message.im, message.channels). Then /link <worker or group> in a channel or DM.",
        docs: "https://api.slack.com/apps",
        test_url: "https://slack.com/api/auth.test",
    },
    Provider {
        id: "discord",
        label: "Discord",
        category: "Chat",
        auth: Auth::ApiKeys {
            keys: &["DISCORD_BOT_TOKEN", "DISCORD_CHANNELS"],
        },
        setup_note: "Create a bot at discord.com/developers, enable the Message Content intent, invite it to your server, and paste its token and the channel ids to watch (comma separated; prefix a DM channel with dm:). amux reads them every few seconds, so no public URL is needed. Then /link <worker or group> in the channel.",
        docs: "https://discord.com/developers/docs/intro",
        test_url: "",
    },
    Provider {
        id: "telegram",
        label: "Telegram",
        category: "Chat",
        auth: Auth::ApiKey {
            key_env: "TELEGRAM_BOT_TOKEN",
        },
        // No OAuth, no server URL to configure — one bot token, and the
        // `runtime_jobs::telegram_poll` long-poll loop (no public endpoint
        // needed, unlike a webhook) picks it up on the next server restart.
        // Chats link themselves to a session by sending `/link <session>` to
        // the bot; `GET /api/bridge` lists the links.
        setup_note: "Message @BotFather on Telegram, /newbot, paste the token it gives you. No webhook/public URL needed — amux polls. After saving, amux discovers the token within five seconds. Send /link <session> to the bot from Telegram.",
        docs: "https://core.telegram.org/bots#how-do-i-create-a-bot",
        test_url: "",
    },
    Provider {
        id: "mattermost",
        label: "Mattermost",
        category: "Chat",
        auth: Auth::LoginPassword {
            username_env: "MATTERMOST_LOGIN",
            password_env: "MATTERMOST_PASSWORD",
            base_url_env: "MATTERMOST_URL",
        },
        // Self-hosted: no fixed docs/console URL, no fixed test_url — the
        // server is wherever MATTERMOST_URL says it is (see mattermost_test_url).
        setup_note: "Self-hosted Mattermost. Paste the server URL (e.g. https://chat.example.com, no trailing slash), plus a login and password. This connector uses the server login endpoint.",
        docs: "",
        test_url: "",
    },
    // Social publishing (api/social_devto.rs). Another account's key is
    // DEVTO_API_KEY_<ACCOUNT>, declared as a custom connector.
    Provider {
        id: "devto",
        label: "dev.to",
        category: "Social",
        auth: Auth::ApiKey {
            key_env: "DEVTO_API_KEY",
        },
        setup_note: "dev.to -> Settings -> Extensions -> DEV Community API Keys: generate a key and paste it. Articles are saved as drafts until AMUX_SOCIAL_PUBLIC=1.",
        docs: "https://developers.forem.com/api/v1",
        // Forem reads the key from an api-key header, not a bearer, so the
        // bearer Test would report a working key as broken.
        test_url: "",
    },
    // Social platforms (MSG-121175, api/social_api.rs): each has an API guide at
    // GET /api/connectors/{id}/guide and the `api` pass-through at POST
    // /api/connectors/{id}/api, which attaches this credential server-side.
    Provider {
        id: "instagram",
        label: "Instagram",
        category: "Social",
        auth: Auth::ApiKey { key_env: "INSTAGRAM_ACCESS_TOKEN" },
        setup_note: "A Meta developer app with Instagram Login and @amux_io as a Business or Creator account. Connect by browser grant (set INSTAGRAM_APP_ID and INSTAGRAM_APP_SECRET, register https://localhost:8824/api/connectors/instagram/callback, then POST /api/connectors/instagram/auth?account=<name>), or paste a long-lived token. Messaging and insights need app review. API guide: GET /api/connectors/instagram/guide.",
        docs: "https://developers.facebook.com/docs/instagram-platform",
        test_url: "https://graph.instagram.com/v21.0/me?fields=id,username",
    },
    Provider {
        id: "facebook",
        label: "Facebook Page",
        category: "Social",
        auth: Auth::ApiKey { key_env: "FACEBOOK_PAGE_TOKEN" },
        setup_note: "The same Meta app, and a Page access token for the Mixpeek page (pages_manage_posts, pages_read_engagement, read_insights). API guide: GET /api/connectors/facebook/guide.",
        docs: "https://developers.facebook.com/docs/pages-api",
        test_url: "https://graph.facebook.com/v21.0/me?fields=id,name",
    },
    Provider {
        id: "threads",
        label: "Threads",
        category: "Social",
        auth: Auth::ApiKey { key_env: "THREADS_ACCESS_TOKEN" },
        setup_note: "The same Meta app with the Threads use case, and a long-lived Threads user token. API guide: GET /api/connectors/threads/guide.",
        docs: "https://developers.facebook.com/docs/threads",
        test_url: "https://graph.threads.net/v1.0/me?fields=id,username",
    },
    Provider {
        id: "tiktok",
        label: "TikTok",
        category: "Social",
        auth: Auth::ApiKey { key_env: "TIKTOK_ACCESS_TOKEN" },
        setup_note: "A TikTok developer app (Login Kit, Display API, Content Posting API) and a user access token. Posts stay private until TikTok audits the app; comments and DMs have no public API and go through the browser. API guide: GET /api/connectors/tiktok/guide.",
        docs: "https://developers.tiktok.com/doc",
        test_url: "https://open.tiktokapis.com/v2/user/info/?fields=open_id",
    },
    Provider {
        id: "x",
        label: "X",
        category: "Social",
        auth: Auth::ApiKey { key_env: "X_ACCESS_TOKEN" },
        setup_note: "Paid X API access (Basic or above). Connect by browser grant (set X_CLIENT_ID and X_CLIENT_SECRET, register https://localhost:8824/api/connectors/x/callback, then POST /api/connectors/x/auth?account=<name>; the 2 h token is refreshed automatically), or paste a user-context OAuth 2.0 access token. API guide: GET /api/connectors/x/guide.",
        docs: "https://developer.x.com/en/portal/dashboard",
        test_url: "https://api.x.com/2/users/me",
    },
    Provider {
        id: "linkedin",
        label: "LinkedIn",
        category: "Social",
        auth: Auth::ApiKey { key_env: "LINKEDIN_ACCESS_TOKEN" },
        setup_note: "A LinkedIn app with Sign In with LinkedIn and Share on LinkedIn (w_member_social). Connect by browser grant (set LINKEDIN_CLIENT_ID and LINKEDIN_CLIENT_SECRET, register https://localhost:8824/api/connectors/linkedin/callback, then POST /api/connectors/linkedin/auth?account=<name>), or paste a token. Page posts, comments and page analytics need the Community Management API, which LinkedIn approves. No DM API: DMs go through the browser. API guide: GET /api/connectors/linkedin/guide.",
        docs: "https://www.linkedin.com/developers/apps",
        test_url: "https://api.linkedin.com/v2/userinfo",
    },
    Provider {
        id: "bluesky",
        label: "Bluesky",
        category: "Social",
        auth: Auth::ApiKeys { keys: &["BLUESKY_HANDLE", "BLUESKY_APP_PASSWORD"] },
        setup_note: "Bluesky -> Settings -> Privacy and security -> App passwords: create one, and paste it with the account's handle. Free, covers posts, replies, likes, follows, DMs and stats. API guide: GET /api/connectors/bluesky/guide.",
        docs: "https://docs.bsky.app",
        test_url: "",
    },
    Provider {
        id: "reddit",
        label: "Reddit",
        category: "Social",
        auth: Auth::ApiKeys { keys: &["REDDIT_CLIENT_ID", "REDDIT_CLIENT_SECRET", "REDDIT_USERNAME", "REDDIT_PASSWORD"] },
        setup_note: "reddit.com/prefs/apps -> create a script app; paste its client id and secret with the account's username and password. Free tier, 100 queries per minute. API guide: GET /api/connectors/reddit/guide.",
        docs: "https://www.reddit.com/dev/api",
        test_url: "",
    },
    // Outbound phone calls (api/calls.rs, docs/design/phone-calls.md). The
    // Twilio and xAI keys are read by the call bridge; amux itself only needs
    // AMUX_CALL_BRIDGE_URL to place a call.
    Provider {
        id: "phone",
        label: "Phone calls",
        category: "Voice",
        auth: Auth::ApiKeys {
            keys: super::calls_bridge::KEYS,
        },
        setup_note: "A Twilio account SID, auth token and the number calls come from (E.164, e.g. +15551234567), and an xAI API key. amux runs the call itself and is reached through Tailscale Funnel while one is under way. Call from the Calls tab, or a worker asks with `amux call <number> --stdin`, which waits for your approval unless the number is in AMUX_CALL_ALLOWLIST.",
        docs: "https://www.twilio.com/docs/voice/media-streams",
        test_url: "",
    },
    // The owner's own WhatsApp, linked as a device (bridge/whatsapp_native.rs,
    // api/whatsapp.rs). Distinct from the `whatsapp` row above, which is a
    // Cloud API bot. It was set up only from Outbound, so Connectors never
    // showed it (docs/design/connectors-consolidation.md, discrepancy 4).
    Provider {
        id: "whatsapp-native",
        label: "WhatsApp (your account)",
        category: "Chat",
        auth: Auth::Device {
            connect: "Link amux as a device of your own WhatsApp: WhatsApp gives you a code to type on your phone (Settings > Linked devices > Link a device > Link with phone number instead).",
        },
        setup_note: "Messages to anyone other than you wait in Outbound for your approval. Nothing to paste: the link is kept by amux on this Mac.",
        docs: "",
        test_url: "",
    },
];

/// The amux features that use each connector, as (feature, dashboard view).
/// An empty view means no tab of its own (workers mint a token, the chat
/// bridge reads it). Connectors links to the view and the view links back,
/// so a reader of either side sees the other (MSG-165372).
pub(crate) fn used_by(id: &str) -> &'static [(&'static str, &'static str)] {
    match id {
        "google-gmail" => &[("Email", "email"), ("CRM", "crm"), ("Outbound", "outbound")],
        "google-calendar" => &[("Calendar", "calendar")],
        "google-drive" => &[("Workers (Drive and Docs)", "")],
        "google-admin" => &[("Workers (directory lookups)", "")],
        "google-youtube" | "devto" | "instagram" | "facebook" | "threads" | "tiktok" | "x" | "linkedin"
        | "bluesky" | "reddit" => &[("Social", "social")],
        "phone" => &[("Calls", "calls")],
        "whatsapp-native" => &[("Outbound", "outbound"), ("CRM", "crm")],
        "slack" => &[("Workers (Slack API)", "")],
        "slack-bot" | "discord" | "telegram" | "whatsapp" | "mattermost" => &[("Chat bridge", "")],
        "granola" => &[("Meeting notes", "")],
        "apple-health" => &[("Health data", "")],
        _ => &[],
    }
}

/// The connector a Social platform posts through (`GET /api/social`).
pub(crate) fn connector_for_platform(platform: &str) -> &str {
    match platform {
        "youtube" => "google-youtube",
        other => other,
    }
}

/// Social connectors that also post through the amux browser when no API
/// token is set (api/social_tiktok.rs, social_threads.rs, social_browser.rs),
/// and the site whose login the publisher's profile must hold.
const BROWSER_ROUTES: &[(&str, &str)] = &[
    ("tiktok", "tiktok.com"),
    ("threads", "threads.com"),
    ("x", "x.com"),
    ("linkedin", "linkedin.com"),
];

fn browser_site(id: &str) -> Option<&'static str> {
    BROWSER_ROUTES.iter().find(|(i, _)| *i == id).map(|(_, s)| *s)
}

/// The browser leg of a social connector, from the publisher profile's
/// cookie jar. `jar` is None when the jar could not be read, which is
/// reported as unmeasured rather than as signed out (ethos 4). A login cookie
/// is evidence of a session, not proof the site accepts it, and `evidence`
/// says so.
fn browser_leg(site: &str, profile: &str, jar: Option<&crate::integrations::browser_logins::JarSummary>) -> Value {
    let Some(jar) = jar else {
        return json!({
            "profile": profile, "site": site, "measured": false, "signed_in": Value::Null,
            "why_unmeasured": format!("could not read the `{profile}` profile's cookies"),
        });
    };
    let login = jar.login_for(site);
    json!({
        "profile": profile,
        "site": site,
        "measured": true,
        "signed_in": login.is_some(),
        "login_cookies": login.map(|l| l.login_cookies).unwrap_or(0),
        "days_left": login.and_then(|l| l.days_left),
        "evidence": "login cookie in the profile (the publisher re-syncs it from Chrome when a post meets a sign-in page)",
    })
}

/// The last reading of each browser leg taken while its profile was closed,
/// as (unix seconds, leg). Chrome holds a profile's logins in memory while
/// it runs, and the cookie file on disk then lacks them: on 2026-12-24 TikTok
/// and Threads read "signed out" each time a worker had `ethan` open, and
/// signed in again once it closed.
static LAST_CLOSED_LEG: Mutex<std::collections::BTreeMap<String, (f64, Value)>> =
    Mutex::new(std::collections::BTreeMap::new());

/// The leg while the profile is open: the last closed reading, marked as
/// such, or unmeasured when there is none. Never a fresh "signed out".
fn leg_while_open(site: &str, profile: &str, last: Option<(f64, Value)>) -> Value {
    match last {
        Some((at, mut leg)) => {
            if let Some(o) = leg.as_object_mut() {
                o.insert("from_last_reading".into(), json!(true));
                o.insert("measured_at".into(), json!(at));
                o.insert("note".into(), json!(format!(
                    "the `{profile}` profile is open in a browser, so this is its last reading while closed")));
            }
            leg
        }
        None => json!({
            "profile": profile, "site": site, "measured": false, "signed_in": Value::Null,
            "why_unmeasured": format!("the `{profile}` profile is open in a browser right now, and its cookie file is read once it closes"),
        }),
    }
}

/// The browser leg now: read from the jar when the profile is closed (and
/// remembered), else the last closed reading.
fn browser_leg_now(site: &str, profile: &str, in_use: bool, jar: Option<&crate::integrations::browser_logins::JarSummary>) -> Value {
    let key = format!("{profile}|{site}");
    if in_use {
        let last = LAST_CLOSED_LEG.lock().ok().and_then(|m| m.get(&key).cloned());
        return leg_while_open(site, profile, last);
    }
    let leg = browser_leg(site, profile, jar);
    if leg["measured"] == json!(true) {
        if let Ok(mut m) = LAST_CLOSED_LEG.lock() {
            m.insert(key, (now_ts(), leg.clone()));
        }
    }
    leg
}

/// Where a row's credential was found, in words that name the real store.
/// The old fallback called every non-server.env key "gmail-oauth-client.json
/// (reused)", so X, LinkedIn and Instagram, whose keys are named accounts,
/// pointed at a Google file (connectors-consolidation.md, discrepancy 3).
/// The rows call [`cred_source_label_keys`]; this form is the tests' shorthand.
#[cfg(test)]
fn cred_source_label(category: &str, all_set: bool, in_server_env: bool, named: &[String], browser: Option<&Value>) -> Value {
    cred_source_label_keys(category, all_set, in_server_env, false, named, browser)
}

/// As [`cred_source_label`], for a row whose key list may be empty (a
/// device row has no credential, so it names no store).
fn cred_source_label_keys(category: &str, all_set: bool, in_server_env: bool, keys_empty: bool, named: &[String], browser: Option<&Value>) -> Value {
    if keys_empty {
        return Value::Null;
    }
    if !all_set {
        return match browser {
            Some(b) if b["signed_in"] == json!(true) => json!(format!(
                "amux browser profile `{}` (login for {})",
                b["profile"].as_str().unwrap_or(""),
                b["site"].as_str().unwrap_or("")
            )),
            _ => Value::Null,
        };
    }
    if in_server_env && !keys_empty {
        json!("server.env")
    } else if !named.is_empty() {
        json!(format!("server.env, named account{} {}", if named.len() == 1 { "" } else { "s" }, named.join(", ")))
    } else if category == "Google" {
        json!("gmail-oauth-client.json (reused)")
    } else {
        json!("process environment")
    }
}

/// The linked WhatsApp session's own status. Bounded: a link in progress holds
/// the session lock, and a list or a test must not wait on it. A timeout reads
/// as unmeasured, never as unlinked.
async fn whatsapp_status() -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(2), crate::bridge::whatsapp_native::status())
        .await
        .unwrap_or_else(|_| json!({"measured": false, "why_unmeasured": "the WhatsApp session did not answer within 2 s"}))
}

/// A device row's status and detail: Apple Health from the last upload, the
/// owner's WhatsApp from the linked-device session (`wa`, read once per list).
fn device_status(id: &str, home: &std::path::Path, wa: &Value) -> (&'static str, Value) {
    if id == "whatsapp-native" {
        let linked = wa["logged_in"] == json!(true);
        let mut d = wa.as_object().cloned().unwrap_or_default();
        // The pairing code is the owner's to type; the list is readable by workers.
        d.remove("pair_code");
        d.insert("readers_note".into(), json!("Workers send through Outbound, which holds every message to someone else for your approval."));
        return (if linked { "connected" } else { "needs_auth" }, Value::Object(d));
    }
    super::healthkit::connector_status(home)
}

fn provider(id: &str) -> Option<&'static Provider> {
    REGISTRY.iter().find(|p| p.id == id)
}

// ---------------------------------------------------------------------------
// USER-DEFINED CONNECTORS (AMUX-3993)
//
// The registry above is a const table, which the module header calls "one row"
// to add a connector. That row is a CODE EDIT: it needs a rebuild, a commit and
// a deploy before the owner can paste a key. For a connector whose only novelty is
// "this vendor wants an API key in this env var", that is the whole cost, and it
// is why the tab could show six providers and no way to add a seventh.
//
// So a connector may also be DECLARED AT RUNTIME and stored as data. Everything
// else is unchanged and deliberately so:
//
//   * values still go to ~/.amux/server.env via set_server_env_key — the one
//     place credential VALUES live. This store holds NAMES ONLY: the id, the
//     label, and which env vars to ask for. Never a secret.
//   * scope still comes from the `connectors` capability in scope.rs, which
//     already has global/group/worker. Nothing here re-implements scoping.
//
// A custom row and a builtin row are resolved through ONE seam ([`def_of`]) and
// rendered by one loop, rather than the tab growing a second list with its own
// rules. That is the mistake this module's header warns about.
// ---------------------------------------------------------------------------

/// Where user-declared connectors live. NAMES ONLY — no credential value ever
/// enters this file, so it is not a secret store and does not need the
/// server.env handling.
fn custom_store_path(home: &std::path::Path) -> PathBuf {
    home.join("connectors").join("custom.json")
}

/// A connector the owner declared in the tab.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct CustomProvider {
    id: String,
    label: String,
    #[serde(default)]
    category: String,
    /// "api_key" or "oauth2".
    kind: String,
    /// api_key
    #[serde(default)]
    key_env: String,
    /// oauth2
    #[serde(default)]
    client_id_env: String,
    #[serde(default)]
    client_secret_env: String,
    #[serde(default)]
    authorize_url: String,
    #[serde(default)]
    token_url: String,
    #[serde(default)]
    scopes: String,
    #[serde(default)]
    setup_note: String,
    #[serde(default)]
    docs: String,
    #[serde(default)]
    test_url: String,
    /// What the owner agreed may be sent where, as [`Def::sends`] spelled it at
    /// the time. Any change to a key name or an address stops matching it.
    #[serde(default)]
    approved_sends: String,
}

fn load_custom_checked(home: &std::path::Path) -> std::io::Result<Vec<CustomProvider>> {
    crate::integrations::secure_store::read_json(&custom_store_path(home))
}

fn load_custom(home: &std::path::Path) -> Vec<CustomProvider> {
    load_custom_checked(home).unwrap_or_else(|e| {
        tracing::warn!(%e, verdict = "connector_registry_unreadable", "connector registry could not be read; retained on disk");
        Vec::new()
    })
}

fn save_custom(home: &std::path::Path, list: &[CustomProvider]) -> std::io::Result<()> {
    let body = serde_json::to_vec_pretty(list)?;
    crate::integrations::secure_store::write(&custom_store_path(home), &body)
}

fn storage_error(error: std::io::Error) -> Response {
    tracing::warn!(%error, verdict = "connector_storage_refused", "connector update not acknowledged; inspect storage before retrying");
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok":false,"error":"connector storage is unreadable or could not be durably committed","acknowledged":false}))).into_response()
}

/// The owned, source-agnostic view of a connector.
///
/// Builtins are `&'static`; custom ones are read off disk and cannot be. Rather
/// than leak custom strings into 'static (which grows on every reload, since the
/// store is re-read per request) or run two parallel code paths, both sources
/// convert into this one owned type.
#[derive(Clone)]
struct Def {
    id: String,
    label: String,
    category: String,
    kind: &'static str,
    env_keys: Vec<String>,
    /// oauth2 only; empty for api_key.
    authorize_url: String,
    token_url: String,
    scopes: String,
    setup_note: String,
    docs: String,
    test_url: String,
    approved_sends: String,
    /// False for rows declared in the tab — the UI offers Delete only on those,
    /// and the delete endpoint refuses a builtin rather than silently no-oping.
    builtin: bool,
}

impl From<&'static Provider> for Def {
    fn from(p: &'static Provider) -> Def {
        let (kind, authorize_url, token_url, scopes) = match p.auth {
            Auth::ApiKey { .. } | Auth::ApiKeys { .. } => ("api_key", String::new(), String::new(), String::new()),
            Auth::OAuth2 { scopes, .. } => {
                ("oauth2", String::new(), String::new(), scopes.to_string())
            }
            Auth::LoginPassword { .. } => (
                "login_password",
                String::new(),
                String::new(),
                String::new(),
            ),
            Auth::Device { .. } => ("device", String::new(), String::new(), String::new()),
        };
        Def {
            id: p.id.to_string(),
            label: p.label.to_string(),
            category: p.category.to_string(),
            kind,
            env_keys: env_keys(p).into_iter().map(str::to_string).collect(),
            authorize_url,
            token_url,
            scopes,
            setup_note: p.setup_note.to_string(),
            docs: p.docs.to_string(),
            test_url: p.test_url.to_string(),
            approved_sends: String::new(),
            builtin: true,
        }
    }
}

impl From<&CustomProvider> for Def {
    fn from(c: &CustomProvider) -> Def {
        let (kind, env_keys) = if c.kind == "oauth2" {
            (
                "oauth2",
                vec![c.client_id_env.clone(), c.client_secret_env.clone()],
            )
        } else {
            ("api_key", vec![c.key_env.clone()])
        };
        Def {
            id: c.id.clone(),
            label: c.label.clone(),
            category: if c.category.trim().is_empty() {
                "Custom".to_string()
            } else {
                c.category.clone()
            },
            kind,
            env_keys: env_keys
                .into_iter()
                .filter(|k| !k.trim().is_empty() && !reserved_env_name(k))
                .collect(),
            authorize_url: c.authorize_url.clone(),
            token_url: c.token_url.clone(),
            scopes: c.scopes.clone(),
            setup_note: c.setup_note.clone(),
            docs: c.docs.clone(),
            test_url: c.test_url.clone(),
            approved_sends: c.approved_sends.clone(),
            builtin: false,
        }
    }
}

/// Names amux or the process itself reads. A connector's key is written to
/// server.env, so one of these would change how amux runs.
fn reserved_env_name(k: &str) -> bool {
    ["AMUX_", "CC_", "CLAUDE_", "LD_", "DYLD_", "GIT_", "SSH_", "NODE_", "PYTHON", "RUST", "BASH", "TMUX"]
        .iter().any(|p| k.starts_with(p))
        || matches!(k, "PATH" | "HOME" | "SHELL" | "USER" | "TMPDIR" | "ENV" | "IFS" | "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY")
}

impl Def {
    /// Which key goes to which address: what the owner is shown and agrees to.
    /// Addresses are origins, so a path may change and a host may not.
    fn sends(&self) -> String {
        let origin = |u: &str| reqwest::Url::parse(u.trim()).map(|u| u.origin().ascii_serialization()).unwrap_or_default();
        let mut to: Vec<String> = [&self.token_url, &self.test_url].iter().map(|u| origin(u)).filter(|o| !o.is_empty()).collect();
        to.dedup();
        let sign_in = match origin(&self.authorize_url) {
            o if o.is_empty() => String::new(),
            o => format!(", and open {o} to sign in"),
        };
        format!("{} to {}{sign_in}", self.env_keys.join(" and "), if to.is_empty() { "no address".into() } else { to.join(" and ") })
    }

    /// A builtin's addresses are in this file. A declared connector's are
    /// whatever the request that declared it said, and any worker can declare
    /// one, so its key leaves this machine only where the owner agreed
    /// (security review, 2026-12-18).
    fn may_send(&self) -> bool {
        self.builtin || (!self.approved_sends.is_empty() && self.approved_sends == self.sends())
    }

    /// The answer in place of a send the owner has not agreed to.
    fn send_refused(&self) -> Value {
        tracing::warn!(connector = %self.id, sends = %self.sends(), measured = true, n_considered = 1,
            verdict = "connector_send_unapproved", "a declared connector's key was not sent: the owner has not agreed to where it goes");
        json!({
            "ok": false, "status": "needs_owner_approval", "measured": false, "sends": self.sends(),
            "error": format!("not sent: the owner has not agreed to send {}", self.sends()),
            "detail": format!("waiting for the owner to agree to send {}", self.sends()),
            "how": "the owner presses Test or Connect on this connector in the dashboard and confirms the address",
        })
    }
}

/// Is this the owner? For where a key may go, a request that proves nothing is
/// refused whatever mode `AMUX_ANONYMOUS_IS_OWNER` is in, and a worker is never
/// the owner. A signed-in member with the whole server stands for the owner (on
/// a cloud desktop the owner signs in that way); one limited to a group or a
/// worker does not. A server with no owner credential cannot tell, as elsewhere.
pub(crate) fn owner_request(headers: &HeaderMap, gate: &'static str) -> bool {
    // First, because a member's requests carry `member:<email>` as their session.
    if super::org::local_member_actor(headers).is_some() {
        return super::org::local_member_scope(headers).is_some_and(|s| s.is_global());
    }
    let worker = ["x-amux-session", "x-amux-worker"].iter()
        .any(|h| headers.get(*h).and_then(|v| v.to_str().ok()).is_some_and(|v| !v.trim().is_empty()));
    !worker && super::human_proof::check_with(headers, gate, super::human_proof::Mode::Enforce,
        super::human_proof::owner_credential_configured()) != super::human_proof::Verdict::Refused
}

/// POST /api/connectors/{id}/approve-send `{"sends": "<as shown>"}`: the owner
/// agrees to one key going to one address. `sends` must still be what the
/// connector does, so a row changed since the owner read it is refused.
async fn approve_send(headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    if !owner_request(&headers, "connector_approve_send") {
        return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "owner_only",
            "error": "only the owner decides where a connector's key may be sent"}))).into_response();
    }
    let home = amux_home();
    let _lease = match declared_oauth::registry_lease(&home).await {
        Ok(lease) => lease,
        Err(e) => return storage_error(e),
    };
    let mut list = match load_custom_checked(&home) {
        Ok(list) => list,
        Err(e) => return storage_error(e),
    };
    let Some(c) = list.iter_mut().find(|c| c.id == id) else {
        return (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": format!("no declared connector '{id}'")}))).into_response();
    };
    let sends = Def::from(&*c).sends();
    if body["sends"].as_str() != Some(sends.as_str()) {
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "sends": sends,
            "error": "this connector changed since it was shown; read where it sends now and confirm again"}))).into_response();
    }
    c.approved_sends = sends.clone();
    if let Err(e) = save_custom(&home, &list) {
        return storage_error(e);
    }
    tracing::info!(connector = %id, sends = %sends, measured = true, n_considered = 1,
        verdict = "connector_send_approved", "the owner agreed to where a declared connector's key goes");
    Json(json!({"ok": true, "sends": sends})).into_response()
}

/// Who already uses this key name: another connector, or a value set before
/// this connector existed. Only the owner may point a second connector at it.
fn key_name_owner(home: &std::path::Path, id: &str, name: &str) -> Option<String> {
    if let Some(d) = defs(home).into_iter().find(|d| d.id != id && d.env_keys.iter().any(|k| k == name)) {
        return Some(format!("connector '{}'", d.id));
    }
    if REGISTRY.iter().filter_map(|p| social_oauth::spec(p.id)).any(|s| social_oauth::client_envs(s).contains(&name)) {
        return Some("a built-in sign-in".into());
    }
    env_val(&parse_env_file(&home.join("server.env")), name).map(|_| "a value already in server.env".into())
}

/// Whether a page may send connector `id`'s key to `url` (mdai `fetch:`): the
/// connector's own site only, so naming a connector never sends its key to an
/// address the page's author picked.
pub fn key_may_go_to(home: &std::path::Path, id: &str, url: &str) -> Result<(), String> {
    let Some(d) = def_of(home, id) else { return Ok(()) }; // reported by the caller
    if !d.may_send() {
        return Err(d.send_refused()["error"].as_str().unwrap_or("not approved").to_string());
    }
    let host = |u: &str| reqwest::Url::parse(u).ok().filter(|u| u.scheme() == "https" || is_loopback(u))
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    // The last two labels: api.slack.com and slack.com are one site, and every
    // Google API is under googleapis.com.
    let site = |h: String| if h.parse::<std::net::IpAddr>().is_ok() { h } else {
        let l: Vec<&str> = h.rsplit('.').take(2).collect(); l.into_iter().rev().collect::<Vec<_>>().join(".")
    };
    let want = host(&d.test_url);
    let got = host(url);
    let ok = match (&want, &got) {
        (Some(w), Some(g)) => w == g || (d.builtin && site(w.clone()) == site(g.clone())),
        _ => false,
    };
    if ok { return Ok(()); }
    tracing::warn!(connector = %id, host = %got.clone().unwrap_or_default(), measured = true, n_considered = 1,
        verdict = "connector_key_wrong_site", "a page asked to send a connector's key to a site that is not the connector's; not sent");
    Err(format!("connector '{id}' belongs to {}, so its key is not sent to {}",
        want.unwrap_or_else(|| "no declared address".into()), got.unwrap_or_else(|| "that address".into())))
}

fn is_loopback(u: &reqwest::Url) -> bool {
    matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Every connector, builtin first then declared. THE one place the two sources
/// are joined.
fn defs(home: &std::path::Path) -> Vec<Def> {
    let mut out: Vec<Def> = REGISTRY.iter().map(Def::from).collect();
    out.extend(load_custom(home).iter().map(Def::from));
    out
}

/// Resolve one connector from either source.
fn def_of(home: &std::path::Path, id: &str) -> Option<Def> {
    defs(home).into_iter().find(|d| d.id == id)
}

/// The env-var NAMES a connector declares, builtin or declared (AMUX-3994).
///
/// Exported so the `.mdai` engine can resolve a `connector:`-backed fetch
/// without duplicating the registry or reading credentials itself: mdai asks
/// for the NAMES, then reads the value from server.env like everything else.
pub fn env_keys_for(home: &std::path::Path, id: &str) -> Option<Vec<String>> {
    def_of(home, id).map(|d| d.env_keys)
}

/// A connector id must be safe to use as a path component (the token store is
/// `~/.amux/connectors/<id>/`) and as a JSON key. Rejects rather than sanitises:
/// a silently-rewritten id is one the caller cannot find again.
fn valid_connector_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// An env var name the owner may declare. Same reasoning: reject, do not rewrite.
fn valid_env_name(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= 128
        && k.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !k.chars().next().is_some_and(|c| c.is_ascii_digit())
}

/// The env-var NAMES a provider needs, in paste order. OAuth needs two (client
/// id + secret); ApiKey needs one.
fn env_keys(p: &Provider) -> Vec<&'static str> {
    match p.auth {
        Auth::ApiKey { key_env } => vec![key_env],
        Auth::ApiKeys { keys } => keys.to_vec(),
        Auth::OAuth2 {
            client_id_env,
            client_secret_env,
            ..
        } => vec![client_id_env, client_secret_env],
        Auth::LoginPassword {
            username_env,
            password_env,
            base_url_env,
        } => vec![base_url_env, username_env, password_env],
        Auth::Device { .. } => vec![],
    }
}

/// This server's origin for redirect URIs, canonical-port so it is right in
/// both the laptop (8824) and the container (8822) with no build flag.
/// `AMUX_OAUTH_ORIGIN` wins (a cloud server is reached at its domain, so a
/// localhost redirect reaches nothing there).
fn origin() -> String {
    super::gmail_auth::oauth_origin().unwrap_or_else(|| format!("https://localhost:{}", canonical_port()))
}

/// Slack's create-from-manifest link for the `slack` connector, so setting it
/// up is one click and a workspace pick: the redirect URI and the bot scopes
/// both connectors need arrive filled in, where the owner used to copy them
/// across by hand. Slack shows the manifest for review before it creates
/// anything.
/// What a Slack grant lets amux do AS THE PERSON who signs in (owner,
/// 2026-12-16: "a single sign-on connection via amux into Slack", replies
/// under his own name). A bot token posts as "amux" and cannot see a Slack
/// Connect channel it was not invited to, which is where customer threads
/// live; a user token reads and writes exactly what the person can.
/// `SLACK_USER_SCOPES` in server.env overrides.
pub(crate) const SLACK_USER_SCOPES: &str = "channels:read channels:history groups:read groups:history im:read im:history \
    mpim:read mpim:history chat:write users:read users:read.email search:read reactions:write files:read";

fn slack_user_scopes() -> String {
    std::env::var("SLACK_USER_SCOPES").ok().filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| SLACK_USER_SCOPES.split_whitespace().collect::<Vec<_>>().join(","))
        .split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(",")
}

fn slack_create_app_url(redirect_uri: &str) -> String {
    let manifest = json!({
        "display_information": {"name": "amux", "description": "amux workers in Slack"},
        "features": {"bot_user": {"display_name": "amux", "always_online": true}},
        "oauth_config": {
            "redirect_urls": [redirect_uri],
            "scopes": {"bot": ["channels:read", "chat:write", "channels:history", "im:history"],
                       "user": slack_user_scopes().split(',').collect::<Vec<_>>()},
        },
        "settings": {"org_deploy_enabled": false, "socket_mode_enabled": false, "token_rotation_enabled": false},
    });
    format!("https://api.slack.com/apps?new_app=1&manifest_json={}", urlencode(&manifest.to_string()))
}

/// The redirect URI every google-family grant uses: the GMAIL one, on purpose
/// (AMUX-3427). It is the only URI proven registered on the shared OAuth
/// client — every working Gmail token was minted through it — so reusing it
/// deletes the "register a second URI in the console" step. The first live
/// Reconnect dead-ended on exactly that step: Google answered
/// `Error 400: redirect_uri_mismatch` BEFORE redirecting, a wall amux can
/// never observe from its own callback. The gmail callback recognises
/// connectors-minted states and delegates back to [`delegate_gmail_callback`].
/// `GMAIL_REDIRECT_URI` in server.env overrides both flows with one knob.
fn google_redirect_uri() -> String {
    super::gmail_auth::gmail_redirect_uri()
}

/// The Workspace user an SA-minted token should impersonate. In CLOUD the
/// gateway authenticates the user and injects `X-Amux-User-Email` (and strips any
/// client-supplied copy), so binding to it means a caller can only mint a token
/// for THEMSELVES, never the whole domain — the wingtip/fourthcoffee caution. LOCALLY
/// the header is absent, so we fall back to the single configured subject
/// (`GOOGLE_SA_SUBJECT`), which is the box owner. Single codebase: no cloud
/// branch, just presence/absence of the gateway-injected header.
///
/// SECURITY CONTRACT: this trusts `X-Amux-User-Email` as authenticated identity.
/// That trust is only sound because the cloud gateway is the sole writer of
/// `X-Amux-*` and drops inbound copies from clients. If that ever stops holding,
/// this becomes domain-wide impersonation — keep the gateway's header-strip in
/// step with this.
fn impersonation_subject(headers: &HeaderMap, home: &std::path::Path) -> Option<String> {
    if let Some(v) = headers
        .get("x-amux-user-email")
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return Some(v.to_string());
    }
    super::google_sa::sa_config_in(home).map(|(_, subject)| subject)
}

/// Does a provider have an OAuth token on disk? Tokens live under
/// `~/.amux/connectors/<provider>/` (chmod-600 files the broker writes). Gmail's
/// legacy tokens under `~/.amux/gmail-tokens/` also count the Google connectors
/// as authorized, since they share the client.
fn has_token(p: &Provider) -> bool {
    let home = amux_home();
    let dir = home.join("connectors").join(p.id);
    let any_json = |d: &std::path::Path| -> bool {
        std::fs::read_dir(d)
            .map(|rd| {
                rd.flatten()
                    .any(|e| e.path().extension().is_some_and(|x| x == "json"))
            })
            .unwrap_or(false)
    };
    if any_json(&dir) {
        return true;
    }
    // The family store: one Google grant per account covers every Google
    // connector (the broker's union grant), so any google-family token
    // authorizes them all.
    if p.category == "Google"
        && (any_json(&home.join("connectors").join("google"))
            || any_json(&home.join("gmail-tokens")))
    {
        return true;
    }
    false
}

/// Non-empty value of an env key, server.env first (the write target), then the
/// process env — the same precedence config.rs uses. Returns the VALUE, only for
/// presence/masking; never emitted raw.
/// Named accounts holding their own copy of an API-key connector's key, as
/// `<KEY>_<ACCOUNT>` in server.env (how the browser grant stores a named
/// account, social_oauth.rs). On 2026-12-10 the owner granted X @mixpeek and
/// LinkedIn as account "mixpeek"; the grant stored X_ACCESS_TOKEN_MIXPEEK
/// and the publishers read it, but the connector list, its test and the API
/// pass-through read only X_ACCESS_TOKEN and called both "needs_credentials".
/// Lower-case slugs; `_SECRET` and the like are a different key, not an account.
pub(crate) fn named_accounts(file_env: &std::collections::BTreeMap<String, String>, key: &str) -> Vec<String> {
    let prefix = format!("{key}_");
    file_env
        .iter()
        .filter(|(k, v)| !v.trim().is_empty() && k.starts_with(&prefix))
        .map(|(k, _)| k[prefix.len()..].to_string())
        .filter(|slug| !slug.is_empty() && slug.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
        .filter(|slug| !matches!(slug.as_str(), "SECRET" | "ID" | "URL" | "KEY"))
        .map(|slug| slug.to_ascii_lowercase())
        .collect()
}

fn env_val(file_env: &std::collections::BTreeMap<String, String>, key: &str) -> Option<String> {
    file_env
        .get(key)
        .cloned()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var(key).ok().filter(|v| !v.trim().is_empty()))
}

/// Resolve a connector credential VALUE: server.env / process env first (an
/// explicit override), then, for GOOGLE connectors, the shared
/// `gmail-oauth-client.json` that `gmail_auth` already uses — so the four Google
/// connectors REUSE the one OAuth client the owner already configured, with no secret
/// copied into server.env by hand (AMUX-3341, and the connectors-setup "reuse
/// this one" note). The value is for presence/masking and the server's own OAuth
/// flow only; never emitted raw.
/// What this box CANNOT reach right now, and the exact env key that would fix
/// each one (AF-372).
///
/// Returns `(connector id, missing key names)` for every registry provider whose
/// credentials are not all resolvable, sorted by id. Empty means every connector
/// has its keys, which is a DIFFERENT fact from "the probe did not run" and the
/// caller is expected to say which (AF-320).
///
/// WHY THIS IS A FUNCTION AND NOT A NEW CHECK. The whole status ladder already
/// existed behind GET /api/connectors, key by key, with `set` per key. AF-372
/// asked for a preflight that "names the credential by the KEY it needs", and
/// that answer was already computed. What did not exist was any path by which a
/// lane learned it before hitting a 401 mid-task. So this pulls the same
/// resolution out of the HTTP handler and into something the memory composer can
/// call, rather than inventing a second source of truth for which keys matter.
///
/// Pure over `home`, so a test drives a fixture server.env instead of this box.
/// Google is resolved through `resolve_cred_in`, which also accepts the
/// service-account and oauth-client-file paths, so a connector usable by
/// delegation is not reported as missing keys it does not need.
pub(crate) fn credential_gaps_in(home: &std::path::Path) -> Vec<(&'static str, Vec<&'static str>)> {
    let file_env = parse_env_file(&home.join("server.env"));
    let mut out: Vec<(&'static str, Vec<&'static str>)> = REGISTRY
        .iter()
        .filter_map(|p| {
            let missing: Vec<&'static str> = env_keys(p)
                .into_iter()
                .filter(|k| resolve_cred_in(home, &file_env, p.category, k).is_none())
                .collect();
            (!missing.is_empty()).then_some((p.id, missing))
        })
        .collect();
    out.sort_by_key(|(id, _)| *id);
    out
}

/// How many providers the registry knows, so a caller can report a share rather
/// than a bare count: "3 of 8" is measurable, "3 unusable" is not.
pub(crate) fn connector_count() -> usize {
    REGISTRY.len()
}

fn resolve_cred_in(
    home: &std::path::Path,
    file_env: &std::collections::BTreeMap<String, String>,
    category: &str,
    key: &str,
) -> Option<String> {
    if let Some(v) = env_val(file_env, key) {
        return Some(v);
    }
    if category == "Google" {
        if let Some((cid, csec)) = crate::api::gmail_auth::google_oauth_client_file(home) {
            return match key {
                "GOOGLE_OAUTH_CLIENT_ID" => Some(cid),
                "GOOGLE_OAUTH_CLIENT_SECRET" => Some(csec),
                _ => None,
            };
        }
    }
    None
}

fn resolve_cred(
    file_env: &std::collections::BTreeMap<String, String>,
    category: &str,
    key: &str,
) -> Option<String> {
    resolve_cred_in(&amux_home(), file_env, category, key)
}

// ---- OAuth broker: family model, pending state, token store ----------------
//
// The broker exists so the owner authorizes each ACCOUNT once and every worker
// shares the grant (2026-08-20 ask: "implement the scaffolding so that I only
// need to do it once for each account"). Three pieces:
//
//   family    — Google connectors share ONE OAuth client and ONE callback, so
//               they share one grant too: a Google authorization requests the
//               UNION of the non-admin Google scopes plus the Gmail scopes,
//               and its token is stored once per account at
//               `~/.amux/connectors/google/<account>.json`. The same callback
//               also mirrors the token into `~/.amux/gmail-tokens/<account>.json`
//               (the exact legacy shape integrations/email.rs reads) when the
//               grant covers Gmail — so a single approval repairs the email
//               subsystem AND every Google connector AND worker token mints.
//   pending   — `~/.amux/connectors/pending.json`, the gmail-pending shape plus
//               a `family` field: single-use, 1h TTL, survives a restart.
//   token     — `POST /api/connectors/{id}/token` mints from the service
//               account when configured (unchanged), and otherwise (or when
//               `?account=` names a user-granted account) from the stored
//               user grant, refreshing through the broker so no session ever
//               re-authorizes.

/// The grant family a provider belongs to: Google rows share client, callback
/// and (via the union grant) token; everything else is its own family.
fn family_of(p: &Provider) -> &'static str {
    if p.category == "Google" {
        "google"
    } else {
        p.id
    }
}

/// Union of scopes ONE Google grant should carry, so one approval per account
/// covers email + calendar + drive/docs + worker mints. `google-admin` is
/// excluded from the default union (its scopes need a Workspace super-admin
/// and fail on consumer accounts like a personal gmail); a grant STARTED from
/// google-admin adds them.
/// Rows a Google grant includes when it was started from ANOTHER row. Admin
/// needs a super-admin, and YouTube adds upload scopes nobody connecting Gmail
/// meant to grant; each joins a grant only when the grant starts from it.
fn in_default_google_grant(id: &str) -> bool {
    !matches!(id, "google-admin" | "google-youtube")
}

fn google_union_scopes(requesting: &Provider) -> String {
    let mut set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for p in REGISTRY.iter().filter(|p| p.category == "Google") {
        if p.id != requesting.id && !in_default_google_grant(p.id) {
            continue;
        }
        if let Auth::OAuth2 { scopes, .. } = p.auth {
            set.extend(scopes.split_whitespace().map(String::from));
        }
    }
    set.extend(
        super::gmail_auth::GMAIL_SCOPES
            .iter()
            .map(|s| s.to_string()),
    );
    set.into_iter().collect::<Vec<_>>().join(" ")
}

/// Plain-words capability for one OAuth scope, and whether it is DESTRUCTIVE.
///
/// AF-500. A user watched a worker delete a shared Google Sheet and asked two
/// questions the product could not answer: "do I want to give it so much
/// permission?" and "why did it delete the sheet?" Their worry was correct and
/// understated: `google_union_scopes` unions every Google provider's scopes, so
/// authorizing ANY Google connector — connecting Gmail for email, say — also
/// requests `auth/drive`, which is full Drive including permanent deletion, and
/// hands it to every worker. The auth response said "One approval per account"
/// and listed nothing.
///
/// Returning `None` for an unmapped scope would let a new scope be added and
/// silently vanish from the disclosure, which understates a grant in exactly the
/// direction that matters. Unknown scopes are listed verbatim instead.
fn scope_capability(scope: &str) -> (String, bool) {
    match scope {
        "https://www.googleapis.com/auth/drive" => (
            "Google Drive — read, edit, CREATE AND PERMANENTLY DELETE any file in this \
             account's Drive, including files other people shared with it"
                .into(),
            true,
        ),
        "https://www.googleapis.com/auth/drive.file" => (
            "Google Drive — only files this app created or the account explicitly opened \
             with it; it cannot see or delete anything else"
                .into(),
            false,
        ),
        "https://www.googleapis.com/auth/documents" => {
            ("Google Docs — read and edit document content".into(), false)
        }
        "https://www.googleapis.com/auth/gmail.modify" => (
            "Gmail — read, write, and DELETE mail and drafts in this mailbox".into(),
            true,
        ),
        "https://www.googleapis.com/auth/gmail.send" => {
            ("Gmail — send mail AS this account".into(), true)
        }
        "https://www.googleapis.com/auth/gmail.settings.basic" => (
            "Gmail — change settings such as filters, forwarding and signatures".into(),
            true,
        ),
        "https://www.googleapis.com/auth/calendar" => (
            "Google Calendar — read, create, edit and DELETE events".into(),
            true,
        ),
        "https://www.googleapis.com/auth/userinfo.email" => {
            ("Read this account's email address".into(), false)
        }
        s if s.ends_with(".readonly") => (format!("Read-only: {s}"), false),
        s => (
            format!("{s} (amux has no plain-words description for this scope yet)"),
            false,
        ),
    }
}

/// The whole grant, in the order a human should read it: what it permits, and
/// which of those are destructive.
///
/// Every scope appears exactly once in `permits`, so the count is a real
/// denominator rather than a list that quietly drops what it does not recognise.
fn describe_grant(scope: &str) -> Value {
    let mut permits = Vec::new();
    let mut destructive = Vec::new();
    for s in scope.split_whitespace() {
        let (text, danger) = scope_capability(s);
        if danger {
            destructive.push(text.clone());
        }
        permits.push(text);
    }
    json!({
        "scope_count": scope.split_whitespace().count(),
        "permits": permits,
        "destructive": destructive,
        "summary": if destructive.is_empty() {
            "This grant permits no destructive action.".to_string()
        } else {
            format!(
                "THIS ONE APPROVAL GIVES EVERY WORKER {} DESTRUCTIVE CAPABILITIES on this \
                 account, listed under `destructive`. A worker can act on them without asking \
                 again. Approve only if that is what you want.",
                destructive.len()
            )
        },
    })
}

fn pending_path(home: &std::path::Path) -> PathBuf {
    home.join("connectors").join("pending.json")
}

fn now_ts() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

const PENDING_TTL_S: f64 = 3600.0;

/// Persist a pending grant (gmail_auth's shape + `family`): prune stale, 0600.
fn pending_save(
    home: &std::path::Path,
    state: &str,
    family: &str,
    account: &str,
    verifier: Option<&str>,
) -> std::io::Result<()> {
    let p = pending_path(home);
    let _lease = crate::integrations::secure_store::lock(&p)?;
    let mut d: Map<String, Value> = crate::integrations::secure_store::read_json(&p)?;
    let now = now_ts();
    d.retain(|_, v| now - v.get("ts").and_then(Value::as_f64).unwrap_or(0.0) < PENDING_TTL_S);
    d.insert(
        state.to_string(),
        json!({ "family": family, "account": account, "verifier": verifier, "ts": now }),
    );
    crate::integrations::secure_store::write(&p, Value::Object(d).to_string().as_bytes())
}

/// SINGLE-USE take (removed even when expired); `(family, account, verifier)`
/// while fresh.
fn pending_take(home: &std::path::Path, state: &str) -> Option<(String, String, Option<String>)> {
    let p = pending_path(home);
    let take = || -> std::io::Result<Option<Value>> {
        let _lease = crate::integrations::secure_store::lock(&p)?;
        let mut d: Map<String, Value> = crate::integrations::secure_store::read_json(&p)?;
        let Some(e) = d.remove(state) else {
            return Ok(None);
        };
        crate::integrations::secure_store::write(&p, Value::Object(d).to_string().as_bytes())?;
        Ok(Some(e))
    };
    let e = match take() {
        Ok(e) => e?,
        Err(error) => {
            tracing::warn!(%error, verdict = "connector_pending_consume_failed", "OAuth state not consumed; no exchange attempted");
            return None;
        }
    };
    if now_ts() - e.get("ts").and_then(Value::as_f64).unwrap_or(0.0) > PENDING_TTL_S {
        return None;
    }
    Some((
        e.get("family").and_then(Value::as_str)?.to_string(),
        e.get("account")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        e.get("verifier").and_then(Value::as_str).map(String::from),
    ))
}

fn token_urlsafe(nbytes: usize) -> String {
    let mut bytes = vec![0u8; nbytes];
    getrandom::fill(&mut bytes).expect("OS random source");
    base64url_nopad(&bytes)
}

/// Family token store path: `~/.amux/connectors/<family>/<account>.json`.
fn store_path(home: &std::path::Path, family: &str, account: &str) -> PathBuf {
    home.join("connectors")
        .join(family)
        .join(format!("{account}.json"))
}

/// Accounts with a stored grant for a family (file stems of the store dir).
fn store_accounts(home: &std::path::Path, family: &str) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(home.join("connectors").join(family))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let p = e.path();
                    if p.extension().is_some_and(|x| x == "json")
                        && !declared_oauth::is_disconnected(&p)
                    {
                        p.file_stem().map(|s| s.to_string_lossy().into_owned())
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Stored grants one provider row may use. A YouTube brand channel has no
/// mailbox, calendar or drive, so only the google-youtube row sees it.
fn grant_accounts(home: &std::path::Path, p: &Provider) -> Vec<String> {
    let mut accounts = store_accounts(home, family_of(p));
    if p.id != "google-youtube" {
        accounts.retain(|a| !oauth_store::is_youtube_brand(a));
    }
    accounts
}

fn write_store_file(path: &std::path::Path, body: &Value) -> std::io::Result<()> {
    crate::integrations::secure_store::write(path, body.to_string().as_bytes())
}

/// `POST {base}/api/v4/users/login` — Mattermost's login endpoint. Goes
/// through the shared `HttpTransport` trait's `post_json_with_header` (added
/// alongside this fix): the session token comes back in the `Token` RESPONSE
/// HEADER, not the JSON body, which the trait's plain `(status, body)`-shaped
/// methods cannot carry — `post_json_with_header` exists for exactly that
/// shape. Going through the trait (rather than a private `reqwest::Client`,
/// as this function used to) is what makes this branch of `begin_auth`
/// reachable by the existing `MockHttp`/`app_with` test harness; see the
/// `login_password_...` tests below. A personal access token works as
/// `password` too — Mattermost accepts either through the same endpoint.
///
/// Returns `(session_token, user_id)` on success.
async fn mattermost_login(
    http: &Arc<dyn HttpTransport>,
    base_url: &str,
    login_id: &str,
    password: &str,
) -> Result<(String, String), String> {
    let (status, body, token) = http
        .post_json_with_header(
            &format!("{base_url}/api/v4/users/login"),
            &json!({ "login_id": login_id, "password": password }),
            "Token",
        )
        .await?;
    if !(200..300).contains(&status) {
        let detail = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("login failed");
        return Err(format!("HTTP {status}: {detail}"));
    }
    let Some(token) = token else {
        return Err(
            "login succeeded but no Token header in the response — unexpected Mattermost API shape"
                .to_string(),
        );
    };
    let user_id = body
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok((token, user_id))
}

/// Where a Google row's credential comes from. A stored sign-in answers a mint
/// before the service account (connector_token), so it is named first: on
/// 2026-11-08 the row read "service account" while hello@amux.io's grant did
/// the work and the service account's delegation was failing.
fn google_cred_source(home: &std::path::Path, category: &str) -> Option<Value> {
    if category != "Google" {
        return None;
    }
    // A brand channel is not a sign-in the mail, calendar or drive rows use.
    let mut grants = store_accounts(home, "google");
    grants.retain(|a| !oauth_store::is_youtube_brand(a));
    if !grants.is_empty() {
        return Some(json!(format!("Google sign-in ({})", grants.join(", "))));
    }
    super::google_sa::sa_config_in(home).map(|_| json!("service account (domain-wide delegation)"))
}

/// GET /api/connectors — the registry with per-provider status. `?worker=` is
/// accepted for parity with the scope explain link but the status here is
/// global (credential presence + token); per-scope enablement is the scope
/// read.
async fn list(Extension(ctx): Extension<Arc<ConnectorsCtx>>) -> Response {
    if let Err(e) = load_custom_checked(&amux_home()) {
        return storage_error(e);
    }
    let file_env = parse_env_file(&amux_home().join("server.env"));
    // The browser publishers' profile jar, read once (a copy of the cookie
    // database), off the async runtime. None when it could not be read.
    let publisher = super::social_browser::PROFILE;
    // A running Chrome holds the profile's SingletonLock (a symlink).
    let (in_use, jar) = tokio::task::spawn_blocking(move || {
        let home = amux_home();
        let dir = crate::integrations::browser::resolve_profile_dir(
            &home,
            &crate::integrations::browser::chrome_user_data_dir(),
            publisher,
        );
        let in_use = std::fs::symlink_metadata(dir.join("SingletonLock")).is_ok();
        (in_use, if in_use { None } else { super::browser::profile_jar(&dir) })
    })
    .await
    .unwrap_or((false, None));
    let wa = whatsapp_status().await;
    let items: Vec<Value> = REGISTRY
        .iter()
        .map(|p| {
            let keys = env_keys(p);
            let key_status: Vec<Value> = keys
                .iter()
                .map(|k| {
                    let v = resolve_cred(&file_env, p.category, k);
                    json!({
                        "name": k,
                        "set": v.is_some(),
                        "masked": v.as_deref().map(super::settings::mask_secret),
                    })
                })
                .collect();
            let named = match p.auth {
                Auth::ApiKey { key_env } => named_accounts(&file_env, key_env),
                _ => Vec::new(),
            };
            let all_creds_set = key_status.iter().all(|k| k["set"].as_bool().unwrap_or(false)) || !named.is_empty();
            let browser = browser_site(p.id).map(|site| browser_leg_now(site, publisher, in_use, jar.as_ref()));
            let browser_ok = browser.as_ref().is_some_and(|b| b["signed_in"] == json!(true));
            // Where the credential came from, so the tab can say "reusing the
            // existing Google client" rather than looking un-configured (AMUX-3341).
            let in_server_env = keys.iter().all(|k| env_val(&file_env, k).is_some());
            let cred_source = if let Some(google) = google_cred_source(&ctx.home, p.category) {
                google
            } else {
                cred_source_label_keys(p.category, all_creds_set, in_server_env, keys.is_empty(), &named, browser.as_ref())
            };
            let (kind, oauth) = match p.auth {
                // A social row is key-based (the token is the credential) and
                // can also be connected by browser grant: name the redirect
                // URI to register and the client keys the grant needs.
                Auth::ApiKey { .. } if social_oauth::spec(p.id).is_some() => {
                    let spec = social_oauth::spec(p.id);
                    ("apikey", spec.map(|s| json!({
                        "redirect_uri": social_oauth::redirect_uri(s),
                        "scopes": social_oauth::scopes(s, &file_env),
                        "browser_grant": true,
                        "client_env": social_oauth::client_envs(s).iter().map(|k| json!({
                            "name": k,
                            "set": env_val(&file_env, k).is_some(),
                        })).collect::<Vec<_>>(),
                        "connect": format!("POST /api/connectors/{}/auth?account=<optional account>", p.id),
                    })).unwrap_or(Value::Null))
                }
                Auth::ApiKey { .. } | Auth::ApiKeys { .. } => ("apikey", Value::Null),
                Auth::OAuth2 {
                    callback_path,
                    scopes,
                    ..
                } => (
                    "oauth2",
                    json!({
                        // The URI the grant actually sends: Google reuses the
                        // gmail one (google_redirect_uri), so showing the
                        // connectors path told the owner to register a URI no
                        // request ever used (sandbox, 2026-10-28).
                        "redirect_uri": if p.category == "Google" {
                            google_redirect_uri()
                        } else {
                            format!("{}{}", origin(), callback_path)
                        },
                        "scopes": scopes,
                    }),
                ),
                // No browser redirect, no scopes — "oauth" stays Null the same
                // way it does for ApiKey; the credential paste form is the
                // whole story until POST .../auth actually logs in.
                Auth::LoginPassword { .. } => ("login_password", Value::Null),
                Auth::Device { connect } => ("device", json!({"connect": connect})),
            };
            // A Google connector backed by the service-account domain-wide
            // delegation is usable with no per-user grant (AMUX-3347) — but ONLY
            // if the key file still exists. sa_usable() checks that; reading
            // "connected" off a configured-but-missing key is the dishonest
            // status that turned a moved key into a silent 502 (AMUX-3383).
            let sa_configured = p.category == "Google" && super::google_sa::sa_config_in(&ctx.home).is_some();
            let sa_available = p.category == "Google" && super::google_sa::sa_usable_in(&ctx.home);
            let sa_key_gone = sa_configured && !sa_available;
            // Status ladder, most-blocked first.
            let status = if sa_available {
                "connected"
            } else if !all_creds_set && browser_ok {
                // No API token, but the publisher's profile holds the login
                // Social posts with: the connection Social actually uses.
                "connected"
            } else if !all_creds_set {
                "needs_credentials"
            } else if (kind == "oauth2" || kind == "login_password") && !has_token(p) {
                "needs_auth"
            } else if kind == "device" {
                // Connected means the device has sent data (or is linked), not that a key exists.
                device_status(p.id, &ctx.home, &wa).0
            } else {
                "connected"
            };
            // The actionable half of the status. "connected" meant only
            // "credentials exist somewhere" and handed a session nothing — a
            // caller had to know a key path existed (fourthcoffee, AMUX-3362). When a
            // token CAN be minted right now — from the SA or from a stored user
            // grant — name the endpoint that returns one, so "connected" comes
            // with the door, not just the label.
            let grant_accounts = grant_accounts(&amux_home(), p);
            // Legacy gmail-tokens serve ONLY the gmail connector: their grant
            // never covered calendar/drive, so claiming those usable off a
            // gmail token would be the "connected but useless" lie again.
            let legacy_gmail = p.id == "google-gmail"
                && !connected_accounts_in(&amux_home()).is_empty();
            let token_endpoint = if sa_available || !grant_accounts.is_empty() || legacy_gmail {
                json!(format!("/api/connectors/{}/token", p.id))
            } else {
                Value::Null
            };
            let last_test = last_tests(&amux_home()).get(p.id).cloned();
            let (status, test_detail) = status_after_test(status, last_test.as_ref());
            json!({
                "id": p.id,
                "label": p.label,
                "category": p.category,
                "auth": kind,
                "oauth": oauth,
                "device": if kind == "device" { device_status(p.id, &ctx.home, &wa).1 } else { Value::Null },
                // Which route a post or call takes right now: the API key, or
                // the amux browser when only the profile's login is there.
                "via": if kind == "device" || kind == "oauth2" { Value::Null } else if all_creds_set { json!("api") } else if browser_ok { json!("browser") } else { Value::Null },
                "browser": browser,
                "used_by": used_by(p.id).iter().map(|(f, v)| json!({"feature": f, "view": v})).collect::<Vec<_>>(),
                "env_keys": key_status,
                "status": status,
                "last_test": last_test,
                "cred_source": cred_source,
                // usable = a SESSION can obtain a working credential from amux
                // right now (POST token_endpoint). Distinct from "connected",
                // which for an OAuth-broker-pending connector is not yet usable.
                "usable": !token_endpoint.is_null(),
                "token_endpoint": token_endpoint,
                // Name the exact failure when the SA is configured but its key
                // file is gone, so the connectors UI (and a session) sees a
                // config problem instead of concluding the whole provider is down.
                "detail": if sa_key_gone {
                    json!("Service-account key file is configured but missing on disk — re-paste the key or fix GOOGLE_SA_KEY_FILE in server.env")
                } else {
                    test_detail.map(Value::String).unwrap_or(Value::Null)
                },
                "setup_note": p.setup_note,
                "docs": p.docs,
                "create_app": if p.id == "slack" {
                    json!(slack_create_app_url(&format!("{}/api/connectors/slack/callback", origin())))
                } else {
                    Value::Null
                },
            })
        })
        .collect();
    // DECLARED CONNECTORS, appended to the SAME array with the SAME field shape
    // (AMUX-3993). One list, two constructors — not a second list with its own
    // rules, which is the mistake this module's header warns about. The builtin
    // loop above carries Google/Slack-family machinery that a declared row has
    // no equivalent of, which is why the construction differs and the CONTRACT
    // does not.
    let home = amux_home();
    let mut items = items;
    for c in load_custom(&home) {
        let d = Def::from(&c);
        let key_status: Vec<Value> = d
            .env_keys
            .iter()
            .map(|k| {
                let v = env_val(&file_env, k);
                json!({
                    "name": k,
                    "set": v.is_some(),
                    "masked": v.as_deref().map(super::settings::mask_secret),
                })
            })
            .collect();
        let all_set = !key_status.is_empty()
            && key_status
                .iter()
                .all(|k| k["set"].as_bool().unwrap_or(false));
        let is_oauth = d.kind == "oauth2";
        let has_grant = !store_accounts(&home, &d.id).is_empty();
        let status = if !all_set {
            "needs_credentials"
        } else if is_oauth && !has_grant {
            "needs_auth"
        } else {
            "connected"
        };
        // An API key IS the credential, so it is usable the moment it is set.
        // An OAuth row is only usable once a grant exists — the same honesty the
        // builtin ladder applies, rather than calling a pasted client id
        // "connected" and handing a caller nothing (AMUX-3362).
        let usable = all_set && (!is_oauth || has_grant);
        let last_test = last_tests(&home).get(&d.id).cloned();
        let (status, detail) = status_after_test(status, last_test.as_ref());
        let usable = usable && status == "connected";
        items.push(json!({
            "id": d.id,
            "label": d.label,
            "category": d.category,
            "auth": if is_oauth { "oauth2" } else { "apikey" },
            "oauth": if is_oauth {
                json!({
                    "redirect_uri": declared_oauth::redirect_uri(&home, &d.id).ok(),
                    "scopes": d.scopes,
                    "authorize_url": d.authorize_url,
                    "token_url": d.token_url,
                })
            } else {
                Value::Null
            },
            "env_keys": key_status,
            "status": status,
            "cred_source": if all_set { json!("server.env") } else { Value::Null },
            "usable": usable,
            "token_endpoint": if usable && is_oauth {
                json!(format!("/api/connectors/{}/token", d.id))
            } else {
                Value::Null
            },
            "detail": detail,
            "last_test": last_test,
            "accounts": store_accounts(&home, &d.id),
            "used_by": Vec::<Value>::new(),
            "setup_note": d.setup_note,
            "docs": d.docs,
            // The ONLY field a builtin does not carry. The tab offers Delete on
            // these and not on builtins, and the delete endpoint refuses a
            // builtin rather than silently no-oping.
            "custom": true,
        }));
    }
    Json(json!({
        "connectors": items,
        "origin": origin(),
        "note": "Paste credential VALUES here; they are written to ~/.amux/server.env and never returned. When a connector reports a token_endpoint, POST it to mint a ready-to-use short-lived bearer (no key path to know). Set scope (global/group/worker) via the Scope tab or the per-connector scope control (PUT /api/scope, capability=connectors).",
    }))
    .into_response()
}

/// POST /api/connectors — declare a NEW connector (AMUX-3993).
///
/// Body: `{id,label,kind,category?,key_env?|client_id_env+client_secret_env,
///          authorize_url?,token_url?,scopes?,setup_note?,docs?,test_url?}`
///
/// NAMES ONLY. This endpoint never accepts a credential VALUE — the paste is a
/// separate call to `/{id}/credentials`, which writes to server.env. Keeping the
/// two apart is why the definition file can live unencrypted next to the token
/// store without becoming a second secret store.
///
/// SCOPE IS NOT SET HERE, on purpose. The module header's rule is that this
/// module never re-implements scoping, and it would be re-implementing it to
/// write a prefs layer from here. The tab calls `PUT /api/scope` with
/// `capability=connectors` after a successful create, defaulting the level to
/// `global` — so the default is EXPLICIT and visible in the Scope tab rather
/// than an implicit consequence of no layer existing anywhere.
async fn create_connector(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let home = amux_home();
    let owner = owner_request(&headers, "connector_declare");
    let get = |k: &str| -> String {
        body.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let id = get("id").to_ascii_lowercase();
    let label = get("label");
    let kind = {
        let k = get("kind");
        if k.is_empty() {
            "api_key".to_string()
        } else {
            k
        }
    };

    let bad = |msg: String, how: &str| -> Response {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": msg, "how": how})),
        )
            .into_response()
    };
    if !valid_connector_id(&id) {
        return bad(
            format!("invalid connector id '{id}'"),
            "lowercase letters, digits, '-' and '_' only, 1-64 chars — it is used as a path component under ~/.amux/connectors/ and is rejected rather than rewritten, so the id you get back is the id you asked for",
        );
    }
    if label.is_empty() {
        return bad(
            "label is required".into(),
            "the human-readable name shown in the Connectors tab",
        );
    }
    if kind != "api_key" && kind != "oauth2" {
        return bad(
            format!("unknown kind '{kind}'"),
            "kind must be \"api_key\" or \"oauth2\"",
        );
    }
    // A builtin wins: shadowing one from the tab would make the same id mean two
    // things depending on which loop rendered it.
    if provider(&id).is_some() {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("'{id}' is a built-in connector"),
                "how": "pick another id — a declared connector may not shadow a builtin, or the same id would resolve differently depending on which list rendered it",
            })),
        )
            .into_response();
    }
    let _lease = match crate::integrations::secure_store::lock(&custom_store_path(&home)) {
        Ok(lease) => lease,
        Err(e) => return storage_error(e),
    };
    let mut list = match load_custom_checked(&home) {
        Ok(list) => list,
        Err(e) => return storage_error(e),
    };
    if list.iter().any(|c| c.id == id) {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("connector '{id}' already exists"),
                "how": "DELETE /api/connectors/{id} first, or pick another id",
            })),
        )
            .into_response();
    }

    let mut c = CustomProvider {
        id: id.clone(),
        label,
        category: get("category"),
        kind: kind.clone(),
        key_env: get("key_env").to_ascii_uppercase(),
        client_id_env: get("client_id_env").to_ascii_uppercase(),
        client_secret_env: get("client_secret_env").to_ascii_uppercase(),
        authorize_url: get("authorize_url"),
        token_url: get("token_url"),
        scopes: get("scopes")
            .replace(',', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        setup_note: get("setup_note"),
        docs: get("docs"),
        test_url: get("test_url"),
        approved_sends: String::new(),
    };

    // Every env name this connector will be allowed to write must be a legal
    // env name, checked BEFORE the row is stored. `set_credentials` restricts a
    // paste to exactly these, so an unchecked name here would be an unchecked
    // name at write time.
    let declared: Vec<&String> = if kind == "oauth2" {
        vec![&c.client_id_env, &c.client_secret_env]
    } else {
        vec![&c.key_env]
    };
    for k in &declared {
        if !valid_env_name(k) {
            return bad(
                format!("invalid env var name '{k}'"),
                "A-Z, 0-9 and '_' only, not starting with a digit — this name is what the credential paste is restricted to, so it is validated before the connector is stored",
            );
        }
        if reserved_env_name(k) {
            return bad(
                format!("'{k}' is a setting amux itself reads, so a connector may not use it"),
                "name the key after the service, for example ACME_API_KEY",
            );
        }
        if let Some(whose) = key_name_owner(&home, &id, k).filter(|_| !owner) {
            tracing::warn!(connector = %id, key = %k, measured = true, n_considered = 1, verdict = "connector_key_not_its_own",
                "a connector was declared on a key name that already belongs to something else; refused");
            return (StatusCode::CONFLICT, Json(json!({"error": format!("'{k}' already belongs to {whose}"),
                "how": "use a new key name for this connector; only the owner, from the dashboard, may reuse one"}))).into_response();
        }
    }
    if owner {
        c.approved_sends = Def::from(&c).sends();
    }
    if kind == "oauth2" {
        for endpoint in [&c.authorize_url, &c.token_url] {
            let valid = reqwest::Url::parse(endpoint).ok().is_some_and(|u| {
                let loopback = matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
                (u.scheme() == "https" || (u.scheme() == "http" && loopback))
                    && u.host_str().is_some()
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.fragment().is_none()
                    && !u.query_pairs().any(|(k, _)| {
                        matches!(
                            k.as_ref(),
                            "state"
                                | "client_id"
                                | "redirect_uri"
                                | "response_type"
                                | "scope"
                                | "code_challenge"
                                | "code_challenge_method"
                        )
                    })
            });
            if !valid {
                return bad(
                    "invalid OAuth endpoint".into(),
                    "use HTTPS (HTTP only for loopback), without credentials, fragments or reserved OAuth query parameters",
                );
            }
        }
    }
    if kind == "oauth2" && (c.authorize_url.is_empty() || c.token_url.is_empty()) {
        return bad(
            "oauth2 needs authorize_url and token_url".into(),
            "amux has no per-vendor knowledge for a declared connector, so the grant cannot start without both endpoints",
        );
    }

    list.push(c);
    if let Err(e) = save_custom(&home, &list) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("could not write the connector store: {e}")})),
        )
            .into_response();
    }
    let d = def_of(&home, &id).expect("just stored");
    Json(json!({
        "ok": true,
        "connector": {
            "id": d.id,
            "label": d.label,
            "category": d.category,
            "auth": if d.kind == "oauth2" { "oauth2" } else { "apikey" },
            "env_keys": d.env_keys,
            "custom": true,
        },
        "next": format!("POST /api/connectors/{id}/credentials with {{\"<ENV_NAME>\": \"<value>\"}}"),
        "scope_next": "PUT /api/scope capability=connectors level=global (the tab does this for you)",
    }))
    .into_response()
}

/// DELETE /api/connectors/{id} — forget a DECLARED connector.
///
/// Removes the definition only. The credential VALUES in server.env are left
/// alone and named in the response: deleting a row in the tab should not
/// silently destroy a key that other things may still read, and a caller who
/// wants them gone can say so explicitly.
async fn delete_connector(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if !owner_request(&headers, "connector_delete") {
        tracing::warn!(connector = %id, measured = true, n_considered = 1, verdict = "connector_delete_refused",
            "a request that did not prove it is the owner tried to delete a declared connector; refused");
        return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "owner_only",
            "error": "only the owner removes a connector; its stored sign-ins go with it"}))).into_response();
    }
    let home = amux_home();
    if def_of(&home, &id).is_some_and(|d| d.builtin) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("'{id}' is a built-in connector and cannot be deleted"),
                "how": "built-ins come from the const registry in connectors.rs; removing one is a code change",
            })),
        )
            .into_response();
    }
    let _lease = match crate::integrations::secure_store::lock(&custom_store_path(&home)) {
        Ok(lease) => lease,
        Err(e) => return storage_error(e),
    };
    let mut list = match load_custom_checked(&home) {
        Ok(list) => list,
        Err(e) => return storage_error(e),
    };
    let before = list.len();
    let removed: Vec<String> = list
        .iter()
        .filter(|c| c.id == id)
        .flat_map(|c| Def::from(c).env_keys)
        .collect();
    if let Err(error) = declared_oauth::forget_grants(&home, &id).await {
        return storage_error(error);
    }
    list.retain(|c| c.id != id);
    if list.len() == before {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("no declared connector '{id}'")})),
        )
            .into_response();
    }
    if let Err(e) = save_custom(&home, &list) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("could not write the connector store: {e}")})),
        )
            .into_response();
    }
    Json(json!({
        "ok": true,
        "deleted": id,
        // Said out loud rather than done silently, in both directions.
        "credentials_left_in_server_env": removed,
        "note": "the definition is gone; the credential VALUES above are still in ~/.amux/server.env and were NOT deleted",
    }))
    .into_response()
}

/// POST /api/connectors/{id}/credentials — the owner pastes this provider's
/// key(s)/secret(s). Body: `{ "<ENV_NAME>": "<value>", ... }`, restricted to the
/// env keys THIS provider declares (a paste for one provider can never write an
/// arbitrary env key). Values go to server.env and are redacted from the log and
/// the response.
async fn set_credentials(headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    // The values land in server.env, which every worker's launch and the server
    // itself read, so only the owner writes them: a worker that could set them
    // could point a declared key at a value of its choosing.
    if !owner_request(&headers, "connector_set_credentials") {
        tracing::warn!(connector = %id, measured = true, n_considered = 1,
            verdict = "connector_credentials_not_owner", "a request that is not the owner's tried to set a connector's credentials; refused");
        return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "owner_only",
            "error": "only the owner sets a connector's credentials"}))).into_response();
    }
    // Resolved through the ONE seam, so a connector declared in the tab accepts
    // a paste exactly like a builtin does (AMUX-3993). The restriction below is
    // unchanged and is the security property: a paste for one connector can only
    // write the env keys THAT connector declares, whichever source declared it.
    let Some(d) = def_of(&amux_home(), &id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown connector '{id}'")})),
        )
            .into_response();
    };
    let mut allowed: Vec<&str> = d.env_keys.iter().map(String::as_str).collect();
    // A social row also takes the client id and secret its browser grant
    // needs (api/social_oauth.rs); the token stays the connector's own key.
    if let Some(spec) = social_oauth::spec(&id).filter(|_| d.builtin) {
        allowed.extend(social_oauth::client_envs(spec));
    }
    // Optional: a call bridge on a server, instead of the one amux runs here.
    if d.builtin && id == "phone" {
        allowed.push("AMUX_CALL_BRIDGE_URL");
    }
    let Some(obj) = body.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "body must be a JSON object of {ENV_NAME: value}"})),
        )
            .into_response();
    };
    let home = amux_home();
    let mut written: Vec<String> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();
    for (k, v) in obj {
        if !allowed.contains(&k.as_str()) {
            rejected.push(k.clone());
            continue;
        }
        let val = v.as_str().unwrap_or("").trim();
        if val.is_empty() {
            rejected.push(k.clone());
            continue;
        }
        written.push(k.clone());
    }
    if written.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": "nothing written",
                "rejected": rejected,
                "expected_keys": allowed,
                "why": "only this connector's declared env keys are accepted, and values must be non-empty",
            })),
        )
            .into_response();
    }
    let updates: Vec<(&str, &str)> = written
        .iter()
        .map(|k| (k.as_str(), obj[k].as_str().unwrap_or("").trim()))
        .collect();
    if let Err(e) = super::settings::set_server_env_keys(&home, &updates) {
        return storage_error(e);
    }
    // Redacted audit — names of keys written, NEVER the values (two-fixes rule:
    // grep `connector_credentials` to see who set what, without leaking it).
    tracing::info!(
        "connector_credentials: {} wrote {:?} to server.env (rejected {:?})",
        id,
        written,
        rejected
    );
    // Consumers resolve credentials file-first; changing process-global env
    // from a multithreaded request handler is unsafe and unnecessary.
    // REPUBLISH THE PREFLIGHT, because this is the event that makes it stale
    // (AF-372).
    //
    // Every worker's MEMORY.md carries a "Credentials" section naming the keys
    // this box cannot reach. `refresh_fleet_rosters` is documented as
    // "deliberately not on a timer: nothing about the roster decays on its own",
    // which is true of a ROSTER and false of a credential: the moment a key is
    // pasted here, every one of those files keeps asserting it is unset, and
    // stays wrong until somebody happens to rename a worker.
    //
    // So it is refreshed on the WRITE, which is the signal that doc asks for
    // rather than the timer it rejects. O(fleet) small file writes, on an action
    // a human takes by hand a few times a year.
    let refreshed = crate::api::session_verbs::refresh_fleet_rosters();
    tracing::info!(
        marker = "connector_credentials_republished",
        connector = %id,
        memories_rewritten = refreshed,
        measured = true,
        "credential preflight refreshed in every worker's memory after a key changed"
    );
    Json(json!({
        "ok": true,
        "connector": id,
        "written": written,
        "rejected": rejected,
        "memories_refreshed": refreshed,
        "note": "stored in ~/.amux/server.env; restart is not required for this run. Values are never returned.",
    }))
    .into_response()
}

/// POST /api/connectors/{id}/auth?account=<email> — begin an OAuth grant.
/// Returns the provider consent URL to open (the tab pops it); the callback
/// completes the exchange and writes the shared token store, after which every
/// worker mints from the ONE grant (`POST /api/connectors/{id}/token`).
///
/// `id` may be a provider (`google-drive`) or the family alias `google` — a
/// Google grant is family-wide either way (union scopes), so there is exactly
/// one authorize-once action per account, not one per provider. Google
/// requires `?account=` (it becomes the `login_hint`, so the owner's browser picks
/// the right profile, and it names the token file if the userinfo lookup
/// cannot). For ApiKey providers there is nothing to authorize.
async fn begin_auth(
    Extension(ctx): Extension<Arc<ConnectorsCtx>>,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if def_of(&ctx.home, &id).is_some_and(|d| !d.builtin) {
        let _lease = match declared_oauth::registry_lease(&ctx.home).await {
            Ok(lease) => lease,
            Err(error) => return storage_error(error),
        };
        let Some(d) = def_of(&ctx.home, &id).filter(|d| !d.builtin) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error":"connector was deleted"})),
            )
                .into_response();
        };
        return declared_oauth::begin(&ctx, &d, q.get("account").map(String::as_str)).await;
    }
    let account = q
        .get("account")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    // A brand channel's grant is YouTube's alone. The family alias routes to
    // it so the reconnect action every Google account prints still works.
    let brand = oauth_store::is_youtube_brand(&account);
    let p = if id == "google" && brand {
        provider("google-youtube")
    } else if id == "google" {
        REGISTRY.iter().find(|p| p.category == "Google")
    } else {
        provider(&id)
    };
    let Some(p) = p else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown connector '{id}'")})),
        )
            .into_response();
    };
    if brand && p.id != "google-youtube" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": "a YouTube brand channel connects through google-youtube only",
                "how": format!("POST /api/connectors/google-youtube/auth?account={account}&login=<owner email>"),
            })),
        )
            .into_response();
    }
    // The Google login that owns the channel. It is only ever a hint for
    // Google's chooser, so the channel name is refused here.
    let login = q.get("login").map(|s| s.trim()).filter(|s| !s.is_empty());
    if brand
        && login.is_some_and(|l| {
            !l.contains('@') || !oauth_store::valid_account(l) || oauth_store::is_youtube_brand(l)
        })
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "login must be the email of the Google account that owns the channel"})),
        )
            .into_response();
    }
    if !account.is_empty() && !oauth_store::valid_account(&account) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid connector account"})),
        )
            .into_response();
    }
    // x, linkedin and instagram: a pasted token still works (ApiKey), and a
    // browser grant sets the same key (api/social_oauth.rs).
    if let Some(spec) = social_oauth::spec(p.id) {
        return social_oauth::begin(&ctx, spec, &account).await;
    }
    let file_env = parse_env_file(&ctx.home.join("server.env"));
    match p.auth {
        Auth::ApiKey { .. } | Auth::ApiKeys { .. } => Json(json!({
            "ok": true,
            "auth": "apikey",
            "note": "key-only connector: paste the API key, no browser grant needed",
        }))
        .into_response(),
        Auth::Device { connect } => Json(json!({"ok": true, "auth": "device", "note": connect})).into_response(),
        // No browser redirect — the login itself happens right here, using
        // the username/password already pasted via /credentials. This is the
        // one Auth kind where "begin" and "complete" the grant are the same
        // request; there is no pending state, no callback, no PKCE, because
        // there is no third party redirecting a browser back to us.
        Auth::LoginPassword {
            username_env,
            password_env,
            base_url_env,
        } => {
            let (Some(base_url), Some(username), Some(password)) = (
                resolve_cred_in(&ctx.home, &file_env, p.category, base_url_env),
                resolve_cred_in(&ctx.home, &file_env, p.category, username_env),
                resolve_cred_in(&ctx.home, &file_env, p.category, password_env),
            ) else {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "ok": false,
                        "error": "credentials not set",
                        "need_env": [base_url_env, username_env, password_env],
                        "how": "paste the server URL, login, and password first (this connector's credentials form)",
                    })),
                )
                    .into_response();
            };
            let base_url = base_url.trim_end_matches('/').to_string();
            let account = if account.is_empty() {
                username.clone()
            } else {
                account
            };
            if !oauth_store::valid_account(&account) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"invalid connector account"})),
                )
                    .into_response();
            }
            match mattermost_login(&ctx.http, &base_url, &username, &password).await {
                Ok((token, user_id)) => {
                    let store = json!({
                        "token": token,
                        "base_url": base_url,
                        "user_id": user_id,
                        "login": username,
                        "logged_in_at": now_ts(),
                    });
                    if let Err(e) = write_store_file(&store_path(&ctx.home, p.id, &account), &store)
                    {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"ok": false, "error": format!("login succeeded but could not write token store: {e}")})),
                        )
                            .into_response();
                    }
                    tracing::info!(
                        "connector_auth: mattermost login stored for account={} base_url={}",
                        account,
                        base_url
                    );
                    Json(json!({
                        "ok": true,
                        "auth": "login_password",
                        "account": account,
                        "note": "logged in and stored — the grant is shared by every worker, same as an OAuth connector.",
                    }))
                    .into_response()
                }
                Err(e) => {
                    tracing::warn!(
                        "connector_auth: mattermost login failed for account={}: {}",
                        account,
                        e
                    );
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"ok": false, "error": format!("login failed: {e}")})),
                    )
                        .into_response()
                }
            }
        }
        Auth::OAuth2 {
            client_id_env,
            callback_path,
            scopes,
            ..
        } => {
            let family = family_of(p);
            if family == "google" && account.is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "ok": false,
                        "error": "account required for a Google grant",
                        "how": format!("POST /api/connectors/{id}/auth?account=<email> — the account names the grant so every worker can address it, and becomes the login_hint so the right browser profile is picked"),
                    })),
                )
                    .into_response();
            }
            let Some(client_id) = resolve_cred_in(&ctx.home, &file_env, p.category, client_id_env)
            else {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "ok": false,
                        "error": "client credentials not set",
                        "need_env": client_id_env,
                        "how": "paste the OAuth client id + secret first (this connector's credentials form)",
                    })),
                )
                    .into_response();
            };
            // Google reuses the ALREADY-REGISTERED gmail redirect URI (see
            // google_redirect_uri); only Slack gets the connectors path.
            let redirect_uri = if p.category == "Google" {
                google_redirect_uri()
            } else {
                format!("{}{}", origin(), callback_path)
            };
            let state = token_urlsafe(24);
            // AF-500: kept so the response can say what the human is approving.
            let mut granted_scope = scopes.to_string();
            let (url, verifier) = if brand {
                // A brand account has no Gmail, Calendar or Drive, and Google
                // may refuse a consent that asks for them: YouTube's own
                // scopes only, and no include_granted_scopes. The chooser
                // stays, since it is where the brand account is picked.
                let verifier = token_urlsafe(64);
                let challenge = base64url_nopad(&Sha256::digest(verifier.as_bytes()));
                let hint = login
                    .map(|l| format!("&login_hint={}", urlencode(l)))
                    .unwrap_or_default();
                (
                    format!(
                        "https://accounts.google.com/o/oauth2/auth?response_type=code&client_id={}\
                         &redirect_uri={}&scope={}&state={state}&access_type=offline\
                         &prompt=consent%20select_account{hint}\
                         &code_challenge={challenge}&code_challenge_method=S256",
                        urlencode(&client_id),
                        urlencode(&redirect_uri),
                        urlencode(scopes),
                    ),
                    Some(verifier),
                )
            } else if p.category == "Google" {
                // One grant covers the whole Google family: union scopes, so
                // The owner approves ONCE per account (see the broker doc above).
                // select_account beside consent: the same second-account 400
                // as the Gmail connect (AF-1691, gmail_auth.rs).
                let scope = google_union_scopes(p);
                granted_scope = scope.clone();
                let verifier = token_urlsafe(64);
                let challenge = base64url_nopad(&Sha256::digest(verifier.as_bytes()));
                (
                    format!(
                        "https://accounts.google.com/o/oauth2/auth?response_type=code&client_id={}\
                         &redirect_uri={}&scope={}&state={state}&access_type=offline\
                         &include_granted_scopes=true&prompt=consent%20select_account&login_hint={}\
                         &code_challenge={challenge}&code_challenge_method=S256",
                        urlencode(&client_id),
                        urlencode(&redirect_uri),
                        urlencode(&scope),
                        urlencode(&account),
                    ),
                    Some(verifier),
                )
            } else {
                (
                    format!(
                        "https://slack.com/oauth/v2/authorize?client_id={}&redirect_uri={}&scope={}&user_scope={}&state={state}",
                        urlencode(&client_id),
                        urlencode(&redirect_uri),
                        urlencode(scopes),
                        urlencode(&slack_user_scopes()),
                    ),
                    None,
                )
            };
            // PROBE the authorize URL before handing it out (AMUX-3427, second
            // strike). Token presence was first used as registration evidence
            // and it LIED: a stored token proves a grant worked with whatever
            // URI was registered when it was MINTED, and this deployment's URI
            // moved ports since (8822→8824) with the console never updated.
            // Google's authorize endpoint renders the mismatch page instantly
            // with no interaction, so probe the EXACT url the user will open.
            // This is the only moment amux can see the failure at all: on a
            // mismatch Google blocks BEFORE redirecting, so a dead grant never
            // reaches our callback or logs.
            let registered: Value = if p.category == "Google" {
                match ctx.http.get(&url, None).await {
                    Ok((_, body)) => {
                        let text = body
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| body.to_string());
                        json!(!text.contains("redirect_uri_mismatch"))
                    }
                    // Probe unreachable: unknown beats a guess in either direction.
                    Err(_) => Value::Null,
                }
            } else {
                Value::Null
            };
            if registered == json!(false) {
                tracing::warn!(
                    "connector_auth: Google REJECTS redirect_uri={} for this client \
                     (redirect_uri_mismatch) — the grant will dead-end at Google's error page. \
                     Register the URI once: https://console.cloud.google.com/apis/credentials/oauthclient/{}",
                    redirect_uri,
                    client_id
                );
            }
            if let Err(e) = pending_save(&ctx.home, &state, family, &account, verifier.as_deref()) {
                // Without the pending entry the callback CANNOT succeed —
                // failing loudly beats handing out a URL that dead-ends.
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("could not persist pending auth state: {e}") })),
                )
                    .into_response();
            }
            let described = describe_grant(&granted_scope);
            tracing::info!(
                scopes = %granted_scope,
                destructive = described["destructive"].as_array().map(Vec::len).unwrap_or(0),
                "connector_auth: {} grant started for account={} family={} redirect_uri={} (AF-500)",
                p.id,
                account,
                family,
                redirect_uri
            );
            let mut out = json!({
                "ok": true,
                "auth": "oauth2",
                "authorize_url": url,
                "redirect_uri": redirect_uri,
                // Live-probed against Google (see above): true = the consent
                // page renders; false = Google rejects the URI and the ONE fix
                // is registering it on the client; null = probe unreachable.
                "redirect_uri_registered": registered,
                "fix_if_unregistered": if registered == json!(false) {
                    json!(format!(
                        "add {} under Authorized redirect URIs at https://console.cloud.google.com/apis/credentials/oauthclient/{}",
                        redirect_uri, client_id
                    ))
                } else {
                    Value::Null
                },
                "account": account,
                "family": family,
                "prerequisite": if p.category == "Google" {
                    super::gmail_auth::oauth_prerequisite(&client_id, &redirect_uri)
                } else {
                    json!({
                        "requirement": "The redirect URI below must be added to the Slack app's OAuth & Permissions -> Redirect URLs, or Slack rejects the grant.",
                        "console_url": "https://api.slack.com/apps",
                        "add_redirect_uri": redirect_uri,
                    })
                },
                // WHAT THE APPROVAL ACTUALLY PERMITS (AF-500). The note below has
                // always said "One approval per account" and never what that one
                // approval covers. For Google it is the UNION of every Google
                // provider's scopes, so connecting Gmail for email also grants full
                // Drive — read, edit and permanent DELETE — to every worker.
                // A user watched that capability delete a shared Sheet and asked
                // "do I want to give it so much permission?"; nothing here could
                // have answered them.
                "grant": described,
                "scopes": granted_scope,
                "note": "open authorize_url in a browser and approve — the callback completes the exchange and stores the grant for every worker. One approval per account. READ `grant` FIRST: it says what that approval permits.",
            });
            if brand {
                out["brand_channel"] = json!({
                    "login_hint": login,
                    "choose": "In Google's account chooser pick the brand account (the channel), not the personal account that owns it. Picking the personal account is refused and saves nothing.",
                });
            }
            Json(out).into_response()
        }
    }
}

/// Minimal percent-encoding for query values (mirrors gmail_auth's urlencode).
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[derive(serde::Deserialize)]
pub struct CallbackParams {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// Every OAuth callback page (connectors, social, Gmail) ends with a way back
/// (owner, 2026-12-09: "This should have a return to original screen button").
/// The grant often finishes in the same tab or pane the dashboard was in (the
/// Mac app and phones block the popup), which left a dead end that said only
/// "You can close this tab". "Back to amux" returns to the dashboard tab that
/// started the grant when this page was opened from it, and otherwise opens
/// Connectors here, where the new grant now shows.
pub(crate) const RETURN_PATH: &str = "/#view=connectors";

pub(crate) fn cb_page(status: StatusCode, body: String) -> Response {
    (status, Html(cb_html(&body))).into_response()
}

pub(crate) fn cb_html(body: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>amux</title><style>body{{font:16px/1.5 -apple-system,system-ui,sans-serif;max-width:560px;margin:48px auto;padding:0 20px;color-scheme:light dark}}\
pre{{white-space:pre-wrap;word-break:break-word}}\
.amux-back{{display:inline-flex;align-items:center;min-height:44px;padding:0 20px;margin-top:12px;border-radius:8px;background:#2f6feb;color:#fff;font-weight:600;text-decoration:none}}</style></head>\
<body>{body}<p><a class=\"amux-back\" id=\"amux-back\" href=\"{RETURN_PATH}\">Back to amux</a></p>\
<script>document.getElementById('amux-back').addEventListener('click',function(e){{\
try{{var o=window.opener;if(o&&!o.closed&&o.location.origin===location.origin){{e.preventDefault();o.focus();window.close();}}}}catch(_){{}}}});</script>\
</body></html>"
    )
}

/// GET /api/connectors/{family}/callback — the OAuth broker's code→token
/// exchange (AMUX-3192). Mounted on the PUBLIC router like the Gmail callback:
/// the provider's redirect carries no bearer token, and the single-use
/// server-minted state is the guard.
///
/// On success the grant is written to the family token store
/// (`~/.amux/connectors/<family>/<account>.json`), and — when the grant covers
/// Gmail — mirrored into `~/.amux/gmail-tokens/<account>.json` in the exact
/// legacy shape, so ONE approval also repairs the email subsystem. Every
/// worker then mints from the stored grant; nobody re-authorizes.
async fn callback(
    Extension(ctx): Extension<Arc<ConnectorsCtx>>,
    Path(url_family): Path<String>,
    Query(p): Query<CallbackParams>,
) -> Response {
    let _registry_lease = if def_of(&ctx.home, &url_family).is_some_and(|d| !d.builtin) {
        match declared_oauth::registry_lease(&ctx.home).await {
            Ok(lease) => Some(lease),
            Err(error) => return storage_error(error),
        }
    } else {
        None
    };
    let code = p.code.unwrap_or_default().trim().to_string();
    let state = p.state.unwrap_or_default().trim().to_string();
    let error = p.error.unwrap_or_default().trim().to_string();
    let file_env = parse_env_file(&ctx.home.join("server.env"));
    if !error.is_empty() {
        if !state.is_empty() {
            let _ = pending_take(&ctx.home, &state);
        }
        tracing::warn!(
            "connector_oauth_callback: {} answered error={}",
            url_family,
            error
        );
        if error.contains("redirect_uri_mismatch") && url_family == "google" {
            let cid = resolve_cred_in(&ctx.home, &file_env, "Google", "GOOGLE_OAUTH_CLIENT_ID")
                .unwrap_or_default();
            let uri = google_redirect_uri();
            let pre = super::gmail_auth::oauth_prerequisite(&cid, &uri);
            return cb_page(
                StatusCode::BAD_REQUEST,
                format!(
                    "<h2>Sign-in blocked: redirect URI not registered</h2>\
                     <p>Open <a href=\"https://console.cloud.google.com/apis/credentials\">the credentials console</a>, \
                     open OAuth client <code>{}</code> and add <code>{}</code> under Authorized redirect URIs, then retry.</p>",
                    html_escape(pre["client_id"].as_str().unwrap_or("")),
                    html_escape(&uri)
                ),
            );
        }
        return cb_page(
            StatusCode::BAD_REQUEST,
            format!(
                "<h2>Auth failed: {}</h2><p>Close this tab.</p>",
                html_escape(&error)
            ),
        );
    }
    let entry = if state.is_empty() {
        None
    } else {
        pending_take(&ctx.home, &state)
    };
    let Some((family, hint_account, verifier)) = entry.filter(|_| !code.is_empty()) else {
        return cb_page(
            StatusCode::BAD_REQUEST,
            "<h2>Invalid or expired auth request.</h2><p>Close this tab and re-run the connect action.</p>".into(),
        );
    };
    if family != url_family {
        // A state minted for one family arriving on another's callback is a
        // misconfigured redirect, not a user error — say which is which.
        return cb_page(
            StatusCode::BAD_REQUEST,
            format!(
                "<h2>Family mismatch</h2><p>This grant was started for <b>{}</b> but the redirect landed on the <b>{}</b> callback. Check the registered redirect URI.</p>",
                html_escape(&family),
                html_escape(&url_family)
            ),
        );
    }
    if let Some(d) = def_of(&ctx.home, &family).filter(|d| !d.builtin) {
        return declared_oauth::complete(&ctx, &d, code, hint_account, verifier).await;
    }
    if let Some(spec) = social_oauth::spec(&family) {
        return social_oauth::complete(&ctx, spec, code, hint_account, verifier).await;
    }
    if family != "google" && family != "slack" {
        return cb_page(
            StatusCode::BAD_REQUEST,
            "<h2>Connector was deleted. Start a new connection.</h2>".into(),
        );
    }
    complete_exchange(&ctx, family, code, hint_account, verifier).await
}

/// Called by the gmail callback when a state it does not own arrives: if the
/// state is a connectors-minted grant (the google family hands Google the
/// gmail redirect URI precisely because it is the registered one — see
/// [`google_redirect_uri`]), complete it here. Returns None when the state is
/// unknown to the connectors store too, so the gmail callback renders its own
/// invalid/expired page. Single-use order matters: the caller must miss in
/// ITS pending store before this take.
pub(crate) async fn delegate_gmail_callback(
    http: Arc<dyn HttpTransport>,
    home: &std::path::Path,
    state: &str,
    code: &str,
) -> Option<Response> {
    let (family, hint_account, verifier) = pending_take(home, state)?;
    if family != "google" {
        // A slack state can only land here via a mis-registered redirect —
        // name it rather than exchanging against the wrong token endpoint.
        return Some(cb_page(
            StatusCode::BAD_REQUEST,
            format!(
                "<h2>Family mismatch</h2><p>This grant was started for <b>{}</b> but the \
                 redirect landed on the gmail callback. Check the registered redirect URI.</p>",
                html_escape(&family)
            ),
        ));
    }
    let ctx = ConnectorsCtx {
        http,
        home: home.to_path_buf(),
    };
    Some(complete_exchange(&ctx, family, code.to_string(), hint_account, verifier).await)
}

/// The Gmail callback also receives connector-family states. A provider error
/// must consume that state before rendering its cancellation page.
pub(crate) fn cancel_delegated_gmail_state(home: &std::path::Path, state: &str) {
    let _ = pending_take(home, state);
}

/// The code→token exchange + store write shared by BOTH entry points: the
/// connectors callback above, and the gmail callback delegating a
/// connectors-minted state that arrived on the gmail redirect URI.
async fn complete_exchange(
    ctx: &ConnectorsCtx,
    family: String,
    code: String,
    hint_account: String,
    verifier: Option<String>,
) -> Response {
    let file_env = parse_env_file(&ctx.home.join("server.env"));
    let category = if family == "google" { "Google" } else { "Chat" };
    let (id_key, secret_key) = if family == "google" {
        ("GOOGLE_OAUTH_CLIENT_ID", "GOOGLE_OAUTH_CLIENT_SECRET")
    } else {
        ("SLACK_CLIENT_ID", "SLACK_CLIENT_SECRET")
    };
    let (Some(client_id), Some(client_secret)) = (
        resolve_cred_in(&ctx.home, &file_env, category, id_key),
        resolve_cred_in(&ctx.home, &file_env, category, secret_key),
    ) else {
        return cb_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "<h2>Token exchange failed</h2><pre>client credentials for {family} are no longer set</pre>"
            ),
        );
    };
    // Must match the auth request byte-for-byte: google grants were issued
    // with the gmail redirect URI (the registered one), slack with its own.
    let redirect_uri = if family == "google" {
        google_redirect_uri()
    } else {
        format!("{}/api/connectors/{}/callback", origin(), family)
    };
    let token_uri = if family == "google" {
        DEFAULT_TOKEN_URI.to_string()
    } else {
        "https://slack.com/api/oauth.v2.access".to_string()
    };
    let mut form = vec![
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("code".to_string(), code),
        ("client_id".to_string(), client_id.clone()),
        ("client_secret".to_string(), client_secret.clone()),
        ("redirect_uri".to_string(), redirect_uri),
    ];
    if let Some(v) = verifier {
        form.push(("code_verifier".to_string(), v));
    }
    let (status, body) = match ctx.http.post_form(&token_uri, &form).await {
        Ok(pair) => pair,
        Err(e) => {
            return cb_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "<h2>Token exchange failed</h2><pre>{}</pre>",
                    html_escape(&e)
                ),
            );
        }
    };
    // Slack returns the person's own token under `authed_user` when user
    // scopes were asked for; it is the one stored, so a worker acts as the
    // person (their channels, their name). The bot token is the fallback.
    let slack_user = (family == "slack")
        .then(|| body.pointer("/authed_user/access_token").and_then(Value::as_str))
        .flatten()
        .filter(|t| !t.is_empty());
    let access = slack_user
        .or_else(|| body.get("access_token").and_then(Value::as_str))
        .unwrap_or("");
    // Slack answers HTTP 200 with {"ok": false} on failure — status alone lies.
    let slack_not_ok = family != "google" && body.get("ok").is_some_and(|v| v == false);
    if status >= 400 || access.is_empty() || slack_not_ok {
        tracing::warn!(
            "connector_oauth_callback: {} exchange failed (HTTP {status}, error={})",
            family,
            body.get("error").and_then(|v| v.as_str()).unwrap_or("?")
        );
        return cb_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "<h2>Token exchange failed</h2><pre>{}</pre>",
                html_escape(&format!("HTTP {status}: {body}"))
            ),
        );
    }
    if family == "google" && oauth_store::is_youtube_brand(&hint_account) {
        return complete_youtube_brand(ctx, &hint_account, access, &body, &client_id, &client_secret).await;
    }
    // Resolve the ACCOUNT the grant is actually for. Google: ask userinfo (the
    // union grant carries userinfo.email), so approving with a different
    // browser profile than the login_hint cannot mis-file the token. Slack:
    // the workspace name. Fall back to the hint from pending.
    let account = if family == "google" {
        match ctx
            .http
            .get(
                "https://www.googleapis.com/oauth2/v2/userinfo",
                Some(access),
            )
            .await
        {
            Ok((st, v)) if st < 400 => v
                .get("email")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| hint_account.clone()),
            _ => hint_account.clone(),
        }
    } else {
        body.get("team")
            .and_then(|t| t.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if hint_account.is_empty() {
                    "workspace".into()
                } else {
                    hint_account.clone()
                }
            })
    };
    let path = match oauth_store::family_path(&ctx.home, &family, &account) {
        Ok(path) => path,
        Err(_) => {
            return cb_page(
                StatusCode::BAD_REQUEST,
                "<h2>Invalid connector account</h2>".into(),
            );
        }
    };
    let _lease = match oauth_store::lock(&ctx.home, &family, &account).await {
        Ok(lease) => lease,
        Err(error) => {
            return cb_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "<h2>Grant storage unavailable</h2><pre>{}</pre>",
                    html_escape(&error.to_string())
                ),
            );
        }
    };
    let granted_scopes = if slack_user.is_some() {
        body.pointer("/authed_user/scope").and_then(Value::as_str).unwrap_or("").to_string()
    } else {
        body.get("scope").and_then(Value::as_str).unwrap_or("").to_string()
    };
    if family == "slack" {
        tracing::info!(target: "amux::connectors", account = %account, as_user = slack_user.is_some(),
            verdict = if slack_user.is_some() { "slack_grant_user_token" } else { "slack_grant_bot_token" },
            measured = true, n_considered = 1, "stored a Slack grant");
    }
    let expires_at = body
        .get("expires_in")
        .and_then(Value::as_f64)
        .map(|s| now_ts() + s);
    let refresh = body.get("refresh_token").cloned().unwrap_or(Value::Null);
    let store = json!({
        "token": access,
        "refresh_token": refresh,
        "token_uri": if family == "google" { DEFAULT_TOKEN_URI } else { &token_uri },
        "client_id": client_id,
        "client_secret": client_secret,
        "scopes": granted_scopes,
        "expires_at": expires_at,
    });
    if let Err(e) = write_store_file(&path, &store) {
        return cb_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "<h2>Token exchange failed</h2><pre>{}</pre>",
                html_escape(&e.to_string())
            ),
        );
    }
    // Gmail mirror: when the grant covers Gmail, write the legacy token file
    // in the EXACT shape integrations/email.rs::load_token_file reads — one
    // approval repairs the email API too. Scope-gated so a grant that did not
    // include Gmail never fakes a working mailbox.
    let mut mirrored = false;
    if family == "google" && granted_scopes.contains("auth/gmail.") {
        let legacy = json!({
            "token": access,
            "refresh_token": store["refresh_token"],
            "token_uri": DEFAULT_TOKEN_URI,
            "client_id": store["client_id"],
            "client_secret": store["client_secret"],
        });
        let dir = ctx.home.join("gmail-tokens");
        mirrored = std::fs::create_dir_all(&dir)
            .and_then(|_| {
                crate::integrations::secure_store::write(
                    &dir.join(format!("{account}.json")),
                    legacy.to_string().as_bytes(),
                )
            })
            .is_ok();
    }
    if family == "google" {
        // Consent time, scopes and the mint count: what a later invalid_grant
        // is reasoned from (AF-1742). Unparks the account.
        google_grant::minted(&ctx.home, &account, &body, now_ts());
    }
    supersede_tests_after_grant(&ctx.home, &family, &account);
    // The accounts rollup caches for ROLLUP_TTL_S. Without this the Google
    // card read "Connections (0)" for five minutes after hello@amux.io's grant
    // (2026-11-08); gmail_auth and declared_oauth already drop it on a grant.
    invalidate_rollup(&ctx.home);
    tracing::info!(
        "connector_oauth_callback: {} grant stored for {} (gmail_mirror={}, scopes=[{}])",
        family,
        account,
        mirrored,
        granted_scopes
    );
    cb_page(
        StatusCode::OK,
        format!(
            "<h2>✓ {} connected</h2><p>The grant is stored once and shared by every worker{}.</p>",
            html_escape(&account),
            if mirrored {
                " (email API included)"
            } else {
                ""
            }
        ),
    )
}

const YOUTUBE_MY_CHANNEL_URL: &str =
    "https://www.googleapis.com/youtube/v3/channels?part=id,snippet&mine=true";

/// Store a YouTube brand channel's grant under its own `<label>@youtube.brand`
/// name. A brand account is consented by signing in as the Google login that
/// owns it and picking the channel in the chooser, and its token has no
/// mailbox. Filed like an ordinary grant it landed on the owner's email and
/// replaced that account's Gmail, Calendar and Drive token. So the identity
/// here is the channel, the name never comes from userinfo, and nothing is
/// written to gmail-tokens.
async fn complete_youtube_brand(
    ctx: &ConnectorsCtx,
    account: &str,
    access: &str,
    body: &Value,
    client_id: &str,
    client_secret: &str,
) -> Response {
    let refused = |verdict: &str, title: &str, why: String| {
        tracing::warn!(account, verdict, measured = true, n_considered = 1,
            "YouTube brand grant refused; nothing was written");
        cb_page(
            StatusCode::BAD_REQUEST,
            format!("<h2>{title}</h2><p>{why}</p><p>Nothing was saved. Run the connect again and pick the brand account (the channel) in Google's account chooser.</p>"),
        )
    };
    let channels = match ctx.http.get(YOUTUBE_MY_CHANNEL_URL, Some(access)).await {
        Ok((st, v)) if st < 400 => v,
        Ok((st, _)) => {
            return refused(
                "youtube_brand_channel_lookup_failed",
                "Could not read the YouTube channel",
                format!("YouTube answered HTTP {st} when asked which channel this grant is for."),
            );
        }
        Err(e) => {
            return refused(
                "youtube_brand_channel_lookup_failed",
                "Could not read the YouTube channel",
                html_escape(&e),
            );
        }
    };
    let channel = channels["items"].as_array().and_then(|items| items.first());
    let Some(channel_id) = channel.and_then(|c| c["id"].as_str()).filter(|id| !id.is_empty()) else {
        return refused(
            "youtube_brand_no_channel",
            "No YouTube channel on the account you chose",
            format!("The account that approved <b>{}</b> has no YouTube channel.", html_escape(account)),
        );
    };
    let channel_title = channel.and_then(|c| c["snippet"]["title"].as_str()).unwrap_or("");
    // A mailbox means the personal account was picked instead of the channel.
    // A failed lookup is the expected brand answer: there is no mailbox, and
    // the grant carries no Gmail scope to read one with.
    let mailbox = super::gmail_auth::granted_mailbox(ctx.http.as_ref(), access).await;
    if let Ok(mailbox) = &mailbox {
        return refused(
            "youtube_brand_personal_account_chosen",
            "That is a personal Google account, not the brand channel",
            format!(
                "You asked to connect the channel <b>{}</b>, but the consent came from <b>{}</b>, which has a mailbox.",
                html_escape(account),
                html_escape(mailbox)
            ),
        );
    }
    let path = match oauth_store::family_path(&ctx.home, "google", account) {
        Ok(path) => path,
        Err(_) => {
            return cb_page(StatusCode::BAD_REQUEST, "<h2>Invalid connector account</h2>".into());
        }
    };
    let _lease = match oauth_store::lock(&ctx.home, "google", account).await {
        Ok(lease) => lease,
        Err(error) => {
            return cb_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("<h2>Grant storage unavailable</h2><pre>{}</pre>", html_escape(&error.to_string())),
            );
        }
    };
    let granted_scopes = body.get("scope").and_then(Value::as_str).unwrap_or("");
    // The ordinary grant's shape plus the channel it belongs to. Readers take
    // the keys they know and a refresh keeps the rest (oauth_store::refreshed).
    let store = json!({
        "token": access,
        "refresh_token": body.get("refresh_token").cloned().unwrap_or(Value::Null),
        "token_uri": DEFAULT_TOKEN_URI,
        "client_id": client_id,
        "client_secret": client_secret,
        "scopes": granted_scopes,
        "expires_at": body.get("expires_in").and_then(Value::as_f64).map(|s| now_ts() + s),
        "youtube_channel_id": channel_id,
        "youtube_channel_title": channel_title,
    });
    if let Err(e) = write_store_file(&path, &store) {
        return cb_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("<h2>Token exchange failed</h2><pre>{}</pre>", html_escape(&e.to_string())),
        );
    }
    google_grant::minted(&ctx.home, account, body, now_ts());
    supersede_tests_after_grant(&ctx.home, "google", account);
    invalidate_rollup(&ctx.home);
    tracing::info!(account, channel_id, channel_title, scopes = granted_scopes,
        mailbox_check = mailbox.as_ref().err().map(String::as_str).unwrap_or(""),
        measured = true, n_considered = 1, verdict = "youtube_brand_connected",
        "YouTube brand channel grant stored under its own name");
    cb_page(
        StatusCode::OK,
        format!(
            "<h2>✓ YouTube channel {} connected</h2><p>Stored as <b>{}</b>. Post to it with that account name.</p>",
            html_escape(channel_title),
            html_escape(account)
        ),
    )
}

/// POST /api/connectors/{id}/test — verify the connection actually WORKS, not
/// merely that a credential is present (AMUX-3339). Makes one cheap authenticated
/// call to the provider and reports the real outcome. For ApiKey connectors this
/// runs today; for OAuth ones it reports "connect first" until the token exchange
/// (broker) lands, since there is no stored access token to present yet. The
/// bearer value is NEVER logged — only the provider id, HTTP status and latency
/// (grep `connector_test`).
/// The last live test per connector, so the list can stop saying "connected"
/// for a connector whose own test fails (connector e2e, 2026-10-08: Gmail,
/// Calendar and Admin listed connected+usable while their test answered
/// unauthorized_client on the service-account delegation).
fn last_tests_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join("connector-tests.json")
}

pub(crate) fn last_tests(home: &std::path::Path) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(last_tests_path(home))
        .ok()
        .and_then(|r| serde_json::from_str::<Value>(&r).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub(crate) fn record_test(home: &std::path::Path, id: &str, result: &Value) {
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let status = result.get("status").and_then(Value::as_str).unwrap_or("");
    let detail = result.get("detail").and_then(Value::as_str).unwrap_or("");
    let path = last_tests_path(home);
    let committed = (|| -> std::io::Result<()> {
        let _lease = crate::integrations::secure_store::lock(&path)?;
        let mut all: Map<String, Value> = crate::integrations::secure_store::read_json(&path)?;
        all.insert(id.to_string(), json!({"ok":ok,"status":status,"detail":detail,"at":now_ts()}));
        crate::integrations::secure_store::write(&path, Value::Object(all).to_string().as_bytes())
    })();
    if committed.is_err() {
        tracing::warn!(connector=id,verdict="connector_test_record_not_durable", "live test history was not committed; existing receipt retained");
    }
    // The same line the list draws: an untested or needs_credentials answer
    // tried nothing. Upkeep records dev.to's "untested" every pass, and this
    // WARN called each one a failed live test (deploy check of 559eede40).
    if test_failed(result) {
        tracing::warn!(
            connector = id,
            status,
            detail,
            measured = true,
            n_considered = 1,
            verdict = "connector_test_failed",
            "a connector's live test failed; the list now reports it"
        );
    }
}

/// A new grant is a new credential, so a failed live test recorded before it
/// no longer describes the connector. On 2026-11-08 the owner connected hello@amux.io
/// and Gmail still read "error" from an Oct 31 service-account test until someone
/// re-ran the test by hand. Drop those receipts for every row the grant covers;
/// the list then shows the computed status until the next live test.
pub(crate) fn supersede_tests_after_grant(home: &std::path::Path, family: &str, account: &str) {
    let ids: Vec<&str> = REGISTRY
        .iter()
        .filter(|p| family_of(p) == family)
        .map(|p| p.id)
        .chain(std::iter::once(family))
        .collect();
    let path = last_tests_path(home);
    let mut cleared: Vec<String> = Vec::new();
    let committed = (|| -> std::io::Result<()> {
        let _lease = crate::integrations::secure_store::lock(&path)?;
        let mut all: Map<String, Value> = crate::integrations::secure_store::read_json(&path)?;
        all.retain(|id, t| {
            let stale = ids.contains(&id.as_str()) && test_failed(t);
            if stale {
                cleared.push(id.clone());
            }
            !stale
        });
        if cleared.is_empty() {
            return Ok(());
        }
        crate::integrations::secure_store::write(&path, Value::Object(all).to_string().as_bytes())
    })();
    tracing::info!(
        family,
        account,
        cleared = ?cleared,
        durable = committed.is_ok(),
        measured = true,
        n_considered = ids.len(),
        verdict = "connector_status_refreshed_after_grant",
        "a new grant superseded failed live tests recorded before it"
    );
}

/// Whether a recorded test result is a failure the list reports. A "needs_*"
/// answer is not a failed test (nothing was tried), and neither is
/// "untested": a connector with no test endpoint (dev.to, which reads its key
/// from a header the bearer test cannot send) tried nothing.
pub(crate) fn test_failed(t: &Value) -> bool {
    let ok = t.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let st = t.get("status").and_then(Value::as_str).unwrap_or("");
    !ok && !st.starts_with("needs_credentials") && st != "untested"
}

/// What the list should say given the computed status and the last test: a
/// connector whose last real test failed (test_failed) reads "error" with that
/// test's own words.
pub(crate) fn status_after_test(computed: &str, last: Option<&Value>) -> (String, Option<String>) {
    let Some(t) = last else {
        return (computed.to_string(), None);
    };
    if computed == "connected" && test_failed(t) {
        let detail = t
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return (
            "error".to_string(),
            Some(format!("last live test failed: {detail}")),
        );
    }
    (computed.to_string(), None)
}

async fn test_connection(
    Extension(ctx): Extension<Arc<ConnectorsCtx>>,
    Path(id): Path<String>,
) -> Response {
    let resp = test_connection_inner(Extension(ctx.clone()), Path(id.clone())).await;
    let (parts, body) = resp.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1 << 20).await else {
        return (parts.status, "test response unreadable").into_response();
    };
    if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
        // Waiting for the owner is not a test result. A device's status is read
        // live by the list, so a stored test could only contradict it: Test,
        // then link, would have read "last live test failed".
        let device = provider(&id).is_some_and(|p| matches!(p.auth, Auth::Device { .. }));
        if v.get("ok").is_some() && v["status"] != "needs_owner_approval" && !device {
            record_test(&ctx.home, &id, &v);
        }
    }
    Response::from_parts(parts, axum::body::Body::from(bytes))
}

async fn test_connection_inner(
    Extension(ctx): Extension<Arc<ConnectorsCtx>>,
    Path(id): Path<String>,
) -> Response {
    // DECLARED CONNECTORS TEST GENERICALLY (AMUX-3993). The builtin ladder below
    // branches per `Auth` because each vendor family has its own shape; a row
    // declared in the tab has no such knowledge, so all amux can honestly do is
    // GET the declared test_url with the declared key as a bearer. When no
    // test_url was given, say the test did not RUN rather than return a
    // pass/fail neither of us measured (ethos rule 4).
    if let Some(d) = def_of(&ctx.home, &id).filter(|d| !d.builtin) {
        if !d.may_send() && !(d.kind == "api_key" && d.test_url.trim().is_empty()) {
            return Json(d.send_refused()).into_response();
        }
        if d.kind == "oauth2" {
            return declared_oauth::test(&ctx, &d).await;
        }
        let file_env = parse_env_file(&ctx.home.join("server.env"));
        let missing: Vec<&String> = d
            .env_keys
            .iter()
            .filter(|k| env_val(&file_env, k).is_none())
            .collect();
        if !missing.is_empty() {
            return Json(json!({
                "ok": false,
                "status": "needs_credentials",
                "measured": false,
                "detail": format!("set {} first — nothing to test yet", missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")),
            }))
            .into_response();
        }
        if d.test_url.trim().is_empty() {
            return Json(json!({
                "ok": true,
                "status": "connected",
                "measured": false,
                "why_unmeasured": "no test_url was declared for this connector, so amux checked that the credential is PRESENT and did not verify it works",
                "detail": format!("{} set", d.env_keys.join(", ")),
            }))
            .into_response();
        }
        let key = d
            .env_keys
            .first()
            .and_then(|k| env_val(&file_env, k))
            .unwrap_or_default();
        return Json(provider_canary(&ctx, &d.id, &d.test_url, &key).await).into_response();
    }
    let Some(p) = provider(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"unknown connector"})),
        )
            .into_response();
    };
    let file_env = parse_env_file(&ctx.home.join("server.env"));
    if let Auth::OAuth2 { scopes, .. } = p.auth {
        let family = family_of(p);
        let mut accounts = grant_accounts(&ctx.home, p);
        if accounts.is_empty() && id == "google-gmail" {
            accounts = connected_accounts_in(&ctx.home);
        }
        if !accounts.is_empty() {
            let mut checks = Vec::new();
            for account in accounts {
                let response = mint_from_user_grant(&ctx, p.id, family, &account, scopes).await;
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap_or_default();
                let minted: Value = serde_json::from_slice(&bytes).unwrap_or_default();
                let missing = missing_scopes(scopes, minted["scope"].as_str());
                let mut check = if status.is_success() && !missing.is_empty() {
                    // A shared Google grant that never consented this connector's
                    // scopes is not connected FOR this connector: calling the
                    // provider only produces a 403 that reads as broken (google-admin
                    // failed for every saved account, two of them gmail.com, 2026-10-14).
                    json!({"ok":false,"status":"needs_auth","measured":true,
                        "detail":format!("this account's grant does not include {}; connect it for this connector", missing.join(" "))})
                } else if status.is_success() {
                    match minted["access_token"].as_str() {
                        Some(token) => provider_canary(&ctx, p.id, p.test_url, token).await,
                        None => {
                            json!({"ok":false,"status":"error","measured":false,"detail":"grant mint returned no bearer"})
                        }
                    }
                } else {
                    // Never return the mint response: it can contain a bearer.
                    json!({"ok":false,"status":minted["status"],"measured":false,"http_status":status.as_u16(),"reconnect":minted["reconnect"]})
                };
                check["account"] = json!(account);
                checks.push(check);
            }
            let unscoped = checks.iter().filter(|c| c["status"] == "needs_auth").count();
            if unscoped == checks.len() {
                // No saved account carries this connector's scopes: report it as not
                // set up, unless a domain-wide service account can test it below.
                tracing::info!(connector=%id, accounts=unscoped, measured=true, n_considered=unscoped,
                    verdict="connector_accounts_lack_scope", "no saved account granted this connector's scopes");
                if !(p.category == "Google" && super::google_sa::sa_config_in(&ctx.home).is_some()) {
                    return Json(json!({"ok":false,"status":"needs_auth","measured":true,"accounts":checks,
                        "detail":format!("no saved account granted this connector's scopes; connect first — POST /api/connectors/{}/auth", p.id)})).into_response();
                }
            } else {
                let scoped: Vec<&Value> = checks.iter().filter(|c| c["status"] != "needs_auth").collect();
                let ok = scoped.iter().all(|c| c["ok"] == true);
                return Json(json!({"ok":ok,"status":if ok {"connected"} else {"error"},"measured":scoped.iter().all(|c| c["measured"] == true),"accounts":checks,"detail":if ok {"all saved accounts passed the live provider test"} else {"one or more saved accounts failed; inspect accounts"}})).into_response();
            }
        }
        if p.category == "Google" && super::google_sa::sa_config_in(&ctx.home).is_some() {
            return match super::google_sa::mint_token(scopes).await {
                Ok(token) => {
                    Json(provider_canary(&ctx, p.id, p.test_url, &token).await).into_response()
                }
                Err(e) => {
                    tracing::warn!(connector=%id, verdict="connector_delegation_failed", error=%e,"service-account delegation failed");
                    Json(json!({"ok":false,"status":if delegation_refusal(&e) {"needs_auth"} else {"error"},"measured":false,"detail":"service-account delegation failed; inspect delegation configuration and server logs"})).into_response()
                }
            };
        }
        return Json(json!({"ok":false,"status":"needs_auth","measured":false,"detail":format!("connect first — POST /api/connectors/{}/auth",p.id)})).into_response();
    }
    // A device has no key to try: its test is what the device last said. It
    // used to fall through to the key lookup below and panic there, which
    // closed the connection on whoever pressed Test (2026-12-24).
    if let Auth::Device { connect } = p.auth {
        let wa = if p.id == "whatsapp-native" { whatsapp_status().await } else { Value::Null };
        let (status, device) = device_status(p.id, &ctx.home, &wa);
        let measured = device["measured"] != json!(false);
        tracing::info!(target: "amux::connectors", id = p.id, status, measured, n_considered = 1, verdict = "device_connector_tested",
            "a device connector was tested from its own status");
        return Json(json!({"ok": status == "connected", "status": status, "measured": measured,
            "detail": if status == "connected" { Value::Null } else { json!(connect) }, "device": device})).into_response();
    }
    if let Auth::LoginPassword { .. } = p.auth {
        let accounts = store_accounts(&ctx.home, p.id);
        if accounts.is_empty() {
            return Json(json!({"ok":false,"status":"needs_auth","measured":false,"detail":"connect first — POST /api/connectors/mattermost/auth"})).into_response();
        }
        let mut checks = Vec::new();
        for account in accounts {
            let grant = crate::integrations::secure_store::read_json::<Value>(&store_path(
                &ctx.home, p.id, &account,
            ))
            .unwrap_or_default();
            let mut check = match (grant["token"].as_str(), grant["base_url"].as_str()) {
                (Some(token), Some(base)) => {
                    provider_canary(&ctx, p.id, &format!("{base}/api/v4/users/me"), token).await
                }
                _ => {
                    json!({"ok":false,"status":"error","measured":false,"detail":"malformed grant; reconnect"})
                }
            };
            check["account"] = json!(account);
            checks.push(check);
        }
        let ok = checks.iter().all(|c| c["ok"] == true);
        return Json(json!({"ok":ok,"status":if ok {"connected"} else {"error"},"measured":checks.iter().all(|c|c["measured"]==true),"accounts":checks})).into_response();
    }
    let key_env = match p.auth {
        Auth::ApiKey { key_env } => key_env,
        Auth::ApiKeys { keys } => keys[0],
        _ => unreachable!(),
    };
    let Some(key) = env_val(&file_env, key_env) else {
        // A named account's own key (`<KEY>_<ACCOUNT>`): test each, refreshed
        // first when the browser grant stored an expiry.
        let named = named_accounts(&file_env, key_env);
        if named.is_empty() || p.test_url.is_empty() {
            return Json(json!({"ok":false,"status":"needs_credentials","measured":false}))
                .into_response();
        }
        let mut checks = Vec::new();
        for account in named {
            let refresh = match refresh_social_token(&ctx.home, p.id, &account).await {
                social_oauth::Refresh::Failed(why) => {
                    tracing::warn!(target: "amux::connectors", verdict = "named_account_refresh_failed", platform = p.id, %account, %why);
                    Some(why)
                }
                _ => None,
            };
            let env_now = parse_env_file(&ctx.home.join("server.env"));
            let Some(k) = env_val(&env_now, &format!("{key_env}_{}", account.to_ascii_uppercase())) else { continue };
            let mut check = provider_canary(&ctx, p.id, p.test_url, &k).await;
            check["account"] = json!(account);
            if let Some(why) = refresh {
                check["refresh_error"] = json!(why);
            }
            checks.push(check);
        }
        let ok = !checks.is_empty() && checks.iter().all(|c| c["ok"] == true);
        return Json(json!({"ok":ok,"status":if ok {"connected"} else {"error"},
            "measured":!checks.is_empty() && checks.iter().all(|c|c["measured"]==true),"accounts":checks})).into_response();
    };
    if p.test_url.is_empty() && id != "telegram" {
        return Json(json!({"ok": false, "status": "untested", "measured": false,
            "why_unmeasured": "this connector has no test endpoint; message the bot and check GET /api/bridge"})).into_response();
    }
    let url = if id == "telegram" {
        format!("https://api.telegram.org/bot{key}/getMe")
    } else {
        p.test_url.into()
    };
    Json(provider_canary(&ctx, p.id, &url, &key).await).into_response()
}

/// The connector scopes a grant did not include. `granted` is the scope string
/// the mint reports for the stored grant; when the grant never recorded its
/// scopes there is nothing to compare, and nothing is reported missing.
fn missing_scopes<'a>(wanted: &'a str, granted: Option<&str>) -> Vec<&'a str> {
    let Some(granted) = granted.filter(|g| !g.trim().is_empty()) else { return vec![] };
    // Google separates granted scopes with spaces, Slack with commas.
    let have: Vec<&str> = granted.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).collect();
    // A full scope covers its `.readonly` form: a grant of admin.directory.user
    // can read users, and Google reports only the scope that was granted.
    let covered = |w: &str| have.contains(&w) || w.strip_suffix(".readonly").is_some_and(|full| have.contains(&full));
    wanted.split_whitespace().filter(|w| !covered(w)).collect()
}

/// Provider success includes application-level errors (Slack/Telegram can return HTTP 200).
/// Keep response bodies and request URLs out of results/logs: either may echo credentials.
async fn provider_canary(ctx: &ConnectorsCtx, id: &str, url: &str, token: &str) -> Value {
    let started = Instant::now();
    match ctx
        .http
        .get(url, if id == "telegram" { None } else { Some(token) })
        .await
    {
        Ok((code, body)) => {
            let ok = (200..300).contains(&code)
                && (!matches!(id, "slack" | "telegram") || body["ok"] == true);
            if !ok {
                tracing::warn!(connector=%id,http_status=code,verdict="connector_provider_test_failed","provider rejected connector canary");
            }
            json!({"ok":ok,"status":if ok {"connected"} else {"error"},"measured":true,"http_status":code,"elapsed_ms":started.elapsed().as_millis(),"detail":if ok {"live provider call passed"} else {"provider rejected the credential or scope; reconnect"}})
        }
        Err(_) => {
            tracing::warn!(connector=%id,verdict="connector_provider_unreachable","connector canary transport failed");
            json!({"ok":false,"status":"error","measured":false,"detail":"provider unreachable; inspect network configuration"})
        }
    }
}

/// Which account (if any) `lane` may mint a token for, on connector
/// `connector_id`, through the generic OAuth broker (APM-2).
///
/// Mirrors `email::gmail_scope_check` (AMUX-3103), generalized to every
/// provider and built on the `connectors` scope capability
/// ([`super::scope::effective_connectors`]) rather than a per-provider env
/// var, since one route here serves every family.
///
/// ABSENT MEANS UNRESTRICTED — same reasoning as `gmail_scope_check`: a
/// worker/group/global layer that never mentions this connector at all
/// keeps today's behavior, so shipping this cannot silently break a lane
/// nobody scoped. A layer that DOES mention the connector is the explicit
/// switch: `enabled: false` (or absent) refuses outright, and a scoped
/// `account` pins which account — a worker scoped to one account cannot
/// mint a DIFFERENT account's live bearer by asking for it explicitly,
/// which is exactly the gap this closes: before this check, `enabled` and
/// `account` were UI-only, and every worker could mint every connected
/// account's token regardless of what the scope tab showed.
pub(crate) fn connector_entitlement_check(
    conn: Option<&rusqlite::Connection>,
    home: &std::path::Path,
    lane: &str,
    connector_id: &str,
    requested_account: Option<&str>,
) -> Result<Option<String>, Value> {
    let effective = super::scope::effective_connectors(conn, home, lane).map_err(|reason| {
        tracing::warn!(worker = %lane, connector = %connector_id, error = %reason,
            verdict = "connector_scope_unreadable", measured = true, n_considered = 1,
            "connector access refused because saved scope could not be verified");
        json!({"error": reason, "blocked": "connector_scope_unreadable",
            "connector": connector_id,
            "how": "Repair the saved Connectors scope; access was not granted."})
    })?;
    connector_entitlement_decision(&effective, lane, connector_id, requested_account)
}

/// The pure decision half of [`connector_entitlement_check`], split out so
/// the policy logic (fail-open-if-unscoped, fail-closed-if-disabled,
/// account-pinning) is testable against a hand-built map without a DB or a
/// worker env file fixture — the merge itself is exercised where it lives,
/// in `scope::effective_connectors_merges_global_group_worker_by_key`.
fn connector_entitlement_decision(
    effective: &Map<String, Value>,
    lane: &str,
    connector_id: &str,
    requested_account: Option<&str>,
) -> Result<Option<String>, Value> {
    let Some(cfg) = effective.get(connector_id) else {
        return Ok(None); // never scoped anywhere for this lane: unrestricted
    };
    let enabled = cfg.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    if !enabled {
        return Err(json!({
            "error": format!(
                "worker '{lane}' is not entitled to connector '{connector_id}'"
            ),
            "blocked": "connector_scope",
            "connector": connector_id,
            "worker": lane,
            "how_to_change": format!(
                "PUT /api/scope capability=connectors to enable '{connector_id}' \
                 for this worker/group/global"
            ),
        }));
    }
    let scoped_account = cfg
        .get("account")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let (Some(req), Some(allowed)) = (requested_account, scoped_account.as_deref()) {
        if !req.eq_ignore_ascii_case(allowed) {
            return Err(json!({
                "error": format!(
                    "worker '{lane}' is scoped to '{connector_id}' account \
                     '{allowed}', not '{req}'"
                ),
                "blocked": "connector_scope",
                "connector": connector_id,
                "worker": lane,
                "requested": req,
                "allowed": allowed,
            }));
        }
    }
    Ok(scoped_account)
}

/// POST /api/connectors/{id}/token — hand the caller a ready-to-use bearer for a
/// Google connector, so a SESSION never has to know a key path exists (fourthcoffee,
/// AMUX-3362). The token is minted through the service-account domain-wide
/// delegation, impersonating the requesting Workspace user (see
/// [`impersonation_subject`]). The raw SA key is NEVER returned or logged, and
/// the minted token is NEVER logged. Optional `?scopes=` overrides the provider's
/// Did Google REFUSE us, as opposed to something breaking on the way there?
///
/// `mint_token` returns two families of error and they want opposite statuses.
/// When the token endpoint answers non-2xx it relays Google's own OAuth error
/// code (`format!("{err}: {desc}")`), and those codes are a CLOSED SET defined
/// by RFC 6749 section 5.2 — not a fuzzy phrase, which is what makes this a
/// safe match rather than a guess. Everything else is a local or network fault:
/// missing config, unreadable key file, bad PEM, sign failure, transport error,
/// a body with no access_token.
///
/// A refusal is 403 + `needs_auth`: Google worked, our SA is not authorized, and
/// the body already names who can grant it. A fault stays 502, because that IS
/// amux failing and must not hide behind a refusal (AMUX-3738).
pub(crate) fn delegation_refusal(err: &str) -> bool {
    const OAUTH_REFUSALS: [&str; 5] = [
        "unauthorized_client",
        "invalid_client",
        "invalid_grant",
        "access_denied",
        "invalid_scope",
    ];
    let code = err.split(':').next().unwrap_or("").trim();
    OAUTH_REFUSALS.contains(&code)
}

/// declared scopes (space- or comma-delimited). On failure the endpoint surfaces
/// Google's own error (e.g. `unauthorized_client`), which names the Admin-console
/// fix — the same honest-error path `test_connection` uses.
async fn mint_connector_token(
    State(state): State<AppState>,
    Extension(ctx): Extension<Arc<ConnectorsCtx>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    // WHO IS THIS FOR (governance PR 4): resolved from what the server
    // verified, never from whether a worker header is present. See
    // `connector_scope.rs`; every mint below leaves a receipt.
    let principal = super::connector_scope::resolve(&ctx.home, &headers);
    let gate = super::connector_scope::gate(&principal);
    let scopes = q.get("scopes").cloned();
    if gate == super::connector_scope::Gate::Refuse {
        let account = q.get("account").cloned();
        super::connector_scope::record(&state, &id, &principal, &gate, account, scopes, 403).await;
        return super::connector_scope::refusal(&id, &principal);
    }
    let (resp, account) = mint_for(&state, &ctx, &id, principal.lane(), &headers, q).await;
    super::connector_scope::record(&state, &id, &principal, &gate, account, scopes, resp.status().as_u16()).await;
    resp
}

/// The mint itself, for a principal already resolved. `lane` is the worker
/// whose connector scope limits the bearer, or `None` for a verified human.
/// Returns the account the mint was pinned to, for the receipt.
async fn mint_for(
    state: &AppState,
    ctx: &Arc<ConnectorsCtx>,
    id: &str,
    lane: Option<&str>,
    headers: &HeaderMap,
    mut q: std::collections::HashMap<String, String>,
) -> (Response, Option<String>) {
    let resp = mint_for_inner(state, ctx, id, lane, headers, &mut q).await;
    (resp, q.get("account").cloned())
}

async fn mint_for_inner(
    state: &AppState,
    ctx: &Arc<ConnectorsCtx>,
    id: &str,
    lane: Option<&str>,
    headers: &HeaderMap,
    q: &mut std::collections::HashMap<String, String>,
) -> Response {
    let id = id.to_string();
    let declared = def_of(&ctx.home, &id).filter(|d| !d.builtin);
    if provider(&id).is_none() && declared.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown connector '{id}'")})),
        )
            .into_response();
    }
    // ENTITLEMENT (APM-2): a live bearer is the actual secret — mint it only
    // for a worker the `connectors` scope actually names. `lane` comes from
    // the resolved principal: a worker (proven or merely named, since the
    // name only narrows) is held to its scope; a verified human is not.
    if let Some(lane) = lane {
        let req_account = q
            .get("account")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let conn = state.store.read().ok();
        match connector_entitlement_check(
            conn.as_deref(),
            &ctx.home,
            lane,
            &id,
            req_account.as_deref(),
        ) {
            Ok(Some(account)) => {
                q.insert("account".into(), account);
            }
            Ok(None) => {}
            Err(denial) => {
                tracing::warn!(
                    worker = %lane, connector = %id,
                    "[connectors] token mint refused: not entitled (APM-2)"
                );
                let resource = match req_account.as_deref() {
                    Some(a) => format!("connector {id} account {a}"),
                    None => format!("connector {id}"),
                };
                super::capabilities::existing_refusal(&ctx.home, lane, "connectors", &resource, &id);
                return (StatusCode::FORBIDDEN, Json(denial)).into_response();
            }
        }
    }
    if let Some(d) = declared {
        return declared_oauth::mint(ctx, &d, q.get("account").map(String::as_str)).await;
    }
    let p = provider(&id).expect("builtin was checked");
    // LoginPassword's mint has nothing in common with the Google-SA-impersonation
    // machinery the rest of this function is built around (no scopes, no
    // impersonation subject) — resolved and returned here directly rather than
    // falling through to it.
    if let Auth::LoginPassword { .. } = p.auth {
        let req_account = q
            .get("account")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let stored = store_accounts(&ctx.home, p.id);
        let account = match req_account {
            Some(a) if stored.contains(&a) => a,
            Some(a) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({
                        "ok": false,
                        "status": "needs_auth",
                        "detail": format!("no stored grant for account '{a}'"),
                        "stored_accounts": stored,
                    })),
                )
                    .into_response();
            }
            None => match stored.first() {
                Some(a) => a.clone(),
                None => {
                    return (
                        StatusCode::NOT_FOUND,
                        Json(json!({
                            "ok": false,
                            "status": "needs_auth",
                            "detail": "not connected yet",
                            "connect": format!("POST /api/connectors/{id}/auth (with the credentials already pasted)"),
                        })),
                    )
                        .into_response();
                }
            },
        };
        let store: Value = crate::integrations::secure_store::read_string(store_path(&ctx.home, p.id, &account))
            .ok()
            .and_then(|r| serde_json::from_str(&r).ok())
            .unwrap_or(json!({}));
        return match store.get("token").and_then(Value::as_str) {
            Some(token) => Json(json!({"ok": true, "account": account, "token": token})).into_response(),
            None => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "status": "error", "detail": format!("stored grant for {account} is malformed — reconnect")})),
            )
                .into_response(),
        };
    }
    let default_scopes = match p.auth {
        Auth::OAuth2 { scopes, .. } => scopes,
        Auth::ApiKey { .. } | Auth::ApiKeys { .. } => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "ok": false,
                    "status": "unsupported",
                    "detail": format!("{id} is an API-key connector — there is no token to mint; the server uses its key directly (Test button)."),
                })),
            )
                .into_response();
        }
        Auth::LoginPassword { .. } => unreachable!("handled above"),
        Auth::Device { .. } => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "ok": false,
                    "status": "unsupported",
                    "detail": format!("{id} is a device connector: there is no token. Read its data from the server (GET /api/healthkit/types, /daily, /samples) as a worker this connector allows."),
                })),
            )
                .into_response();
        }
    };
    let scope = q
        .get("scopes")
        .map(|s| s.replace(',', " "))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_scopes.to_string());
    let family = family_of(p);
    let req_account = q
        .get("account")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if req_account
        .as_deref()
        .is_some_and(|account| !oauth_store::valid_account(account))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid connector account"})),
        )
            .into_response();
    }
    let stored = grant_accounts(&ctx.home, p);
    // Route the mint. An explicit `?account=` that has a stored USER grant wins
    // (the SA cannot impersonate outside its Workspace domain — a personal
    // gmail account is only reachable through its own grant). Otherwise the SA
    // path is unchanged. Otherwise a single stored grant is unambiguous.
    let user_account: Option<String> = match &req_account {
        Some(a) if stored.contains(a) => Some(a.clone()),
        // Legacy gmail-tokens serve ONLY the gmail connector: their grant never
        // covered calendar/drive, so minting them for another provider would
        // hand out a token that cannot do what the caller asked (the
        // "connected but useless" lie the list() endpoint already refuses).
        Some(a)
            if p.id == "google-gmail"
                && ctx
                    .home
                    .join("gmail-tokens")
                    .join(format!("{a}.json"))
                    .exists() =>
        {
            Some(a.clone())
        }
        Some(a) => {
            // Named an account nobody holds a grant for: if the SA can
            // impersonate it, fall through to the SA path with it as subject;
            // otherwise the honest answer names how to connect it.
            if !(p.category == "Google" && super::google_sa::sa_usable_in(&ctx.home)) {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({
                        "ok": false,
                        "status": "needs_auth",
                        "detail": format!("no stored grant for account '{a}' (family {family})"),
                        "stored_accounts": stored,
                        "connect": format!("POST /api/connectors/{family}/auth?account={a} → open authorize_url, approve once; every worker shares the grant"),
                    })),
                )
                    .into_response();
            }
            None
        }
        None => None,
    };
    // A STORED GRANT ANSWERS ONLY FOR THE SCOPES IT HOLDS (amux-gtm, 2026-11-02).
    // hello@amux.io's mailbox grant won every google-youtube mint, so the scopes
    // delegated to the service account were never asked for and every YouTube
    // read was a 403. When the grant lacks a requested scope and the service
    // account can mint them all, the service account answers. If it cannot, the
    // grant still does, and the log says what is missing.
    let user_account = match user_account {
        Some(a) if p.category == "Google" && super::google_sa::sa_usable_in(&ctx.home) => {
            let missing = oauth_store::family_path(&ctx.home, family, &a)
                .ok()
                .and_then(|path| crate::integrations::secure_store::read_string(path).ok())
                .map(|grant| grant_missing_scopes(&grant, &scope))
                .unwrap_or_default();
            if missing.is_empty() {
                Some(a)
            } else {
                let minted = super::google_sa::mint_token_as(&scope, &a).await;
                tracing::warn!(connector = %p.id, account = %a, missing = ?missing, sa_minted = minted.is_ok(),
                    sa_error = minted.as_ref().err().map(String::as_str).unwrap_or(""),
                    measured = true, n_considered = 1, verdict = "connector_grant_lacks_scope",
                    "connector_token: the stored grant lacks requested scopes");
                if minted.is_ok() { None } else { Some(a) }
            }
        }
        other => other,
    };
    if user_account.is_none()
        && !(p.category == "Google" && super::google_sa::sa_config_in(&ctx.home).is_some())
    {
        // No SA: fall back to the user-grant store. One stored account is
        // unambiguous; several need `?account=`; none is an honest "connect
        // first" naming the exact action.
        let fallback = match stored.len() {
            1 => Some(stored[0].clone()),
            0 if p.id == "google-gmail" => {
                // Legacy gmail-tokens can still serve google-gmail mints (and
                // only gmail — see the routing note above).
                let gm = connected_accounts_in(&ctx.home);
                if gm.len() == 1 {
                    Some(gm[0].clone())
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some(acct) = fallback else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "ok": false,
                    "status": "needs_auth",
                    "detail": if stored.is_empty() {
                        format!("no grant stored for family {family} and no service account configured")
                    } else {
                        format!("several accounts hold grants for family {family} — name one with ?account=")
                    },
                    "stored_accounts": stored,
                    "connect": format!("POST /api/connectors/{family}/auth?account=<email> → open authorize_url, approve once"),
                })),
            )
                .into_response();
        };
        return mint_from_user_grant(ctx, p.id, family, &acct, &scope).await;
    }
    if let Some(acct) = user_account {
        return mint_from_user_grant(ctx, p.id, family, &acct, &scope).await;
    }
    let Some(subject) = impersonation_subject(headers, &ctx.home) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "status": "error", "detail": "no impersonation subject (GOOGLE_SA_SUBJECT unset and no X-Amux-User-Email)"})),
        )
            .into_response();
    };
    let subject = req_account.unwrap_or(subject);
    match super::google_sa::mint_token_as(&scope, &subject).await {
        Ok(tok) => {
            // Log the FACT of a mint (id, subject, scope, lifetime) so a sweep can
            // see who minted what — but NEVER the token itself (grep connector_token).
            tracing::info!(
                "connector_token: {id} minted for {subject} scope=[{scope}] expires_in={}",
                tok.expires_in
            );
            Json(json!({
                "ok": true,
                "access_token": tok.access_token,
                "token_type": "Bearer",
                "expires_in": tok.expires_in,
                "scope": scope,
                "subject": subject,
                "usage": "Authorization: Bearer <access_token> — e.g. GET https://www.googleapis.com/drive/v3/files",
            }))
            .into_response()
        }
        Err(e) => {
            // A REFUSAL IS NOT A GATEWAY FAULT (AMUX-3738). Google's token
            // endpoint answering `unauthorized_client` means it worked
            // correctly and said no: our service account is not authorized for
            // these scopes, and a named human (a Workspace super-admin) must
            // grant it. Nothing in amux is broken, and 502 sent a reader here
            // instead of to the Admin console.
            //
            // The sibling path already knew this. `connector_test` returns
            // `status: "needs_auth"` for the IDENTICAL failure while this one
            // returned `status: "error"` at 502 — two verdicts about one fact,
            // and the wrong one was the one that files autofix cards.
            //
            // A genuine fault (unreadable key file, bad PEM, network) keeps
            // 502: those ARE amux failing and must not hide behind a refusal.
            let refusal = delegation_refusal(&e);
            if refusal {
                tracing::warn!("connector_token: {id} delegation REFUSED for {subject}: {e}");
            } else {
                tracing::warn!("connector_token: {id} mint failed for {subject}: {e}");
            }
            (
                if refusal { StatusCode::FORBIDDEN } else { StatusCode::BAD_GATEWAY },
                Json(json!({
                    "ok": false,
                    "status": if refusal { "needs_auth" } else { "error" },
                    "detail": format!("service-account delegation failed: {e}. If this is 'unauthorized_client', a Workspace super-admin must authorize this connector's scopes for the SA in Admin console -> Security -> API controls -> Domain-wide delegation."),
                })),
            )
                .into_response()
        }
    }
}

/// Accounts holding a Google family grant, with whether that grant carries
/// the Calendar scope. The grant files the Connectors page writes are the
/// one source of truth; `/api/gcal` keeps no account table of its own.
pub(crate) fn google_calendar_accounts(home: &std::path::Path) -> Vec<(String, bool)> {
    store_accounts(home, "google")
        .into_iter()
        .filter(|account| !oauth_store::is_youtube_brand(account))
        .map(|account| {
            let granted = crate::integrations::secure_store::read_string(store_path(home, "google", &account))
                .ok()
                .and_then(|r| serde_json::from_str::<Value>(&r).ok())
                .and_then(|v| v.get("scopes").and_then(Value::as_str).map(|s| s.contains("auth/calendar")))
                .unwrap_or(false);
            (account, granted)
        })
        .collect()
}

/// A Calendar bearer for one account, minted through the same user-grant
/// path workers use: stored-token reuse, refresh, the legacy gmail-tokens
/// fallback and the `invalid_grant` WARN all apply. `Err` carries the
/// mint's own JSON body (status, detail, the reconnect action).
pub(crate) async fn google_calendar_token(account: &str) -> Result<String, Value> {
    let ctx = default_ctx();
    let Some(p) = provider("google-calendar") else {
        return Err(json!({"status": "error", "detail": "google-calendar connector is not registered"}));
    };
    let scope = match &p.auth {
        Auth::OAuth2 { scopes, .. } => *scopes,
        _ => "https://www.googleapis.com/auth/calendar",
    };
    let resp = mint_from_user_grant(&ctx, p.id, family_of(p), account, scope).await;
    let ok = resp.status().is_success();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .map_err(|e| json!({"status": "error", "detail": e.to_string()}))?;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    match body.get("access_token").and_then(Value::as_str) {
        Some(token) if ok && !token.is_empty() => Ok(token.to_string()),
        _ => Err(body),
    }
}

/// Mint a bearer from a stored USER grant, refreshing through the broker when
/// stale — the path that makes "authorize once per account" real for workers.
/// Response shape matches the SA mint. `invalid_grant` names the ONE reconnect
/// action instead of a bare 502, and WARNs so a log sweep sees the rot.
async fn mint_from_user_grant(
    ctx: &ConnectorsCtx,
    id: &str,
    family: &str,
    account: &str,
    scope: &str,
) -> Response {
    mint_with_lifetime(ctx, id, family, account, scope, 60.0).await
}

async fn mint_with_lifetime(
    ctx: &ConnectorsCtx,
    id: &str,
    family: &str,
    account: &str,
    scope: &str,
    minimum_lifetime: f64,
) -> Response {
    let fam_path = match oauth_store::family_path(&ctx.home, family, account) {
        Ok(path) => path,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok":false,"error":"invalid connector account"})),
            )
                .into_response();
        }
    };
    let _lease = match oauth_store::lock(&ctx.home, family, account).await {
        Ok(lease) => lease,
        Err(error) => return storage_error(error),
    };
    let legacy_path = ctx
        .home
        .join("gmail-tokens")
        .join(format!("{account}.json"));
    let path = if fam_path.exists() {
        fam_path
    } else if family == "google" && legacy_path.exists() {
        legacy_path
    } else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "ok": false,
                "status": "needs_auth",
                "detail": format!("no stored grant for {account} (family {family})"),
                "connect": format!("POST /api/connectors/{family}/auth?account={account}"),
            })),
        )
            .into_response();
    };
    let raw = match crate::integrations::secure_store::read_string(&path) {
        Ok(raw) => raw,
        Err(e) if crate::integrations::at_rest::is_locked(&e) => {
            // Sealed at rest and the key is not available: the grant is fine,
            // so this must not read as "reconnect the account" (gov PR 18).
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok": false, "status": "locked", "detail": e.to_string(),
                    "fix": "make the at-rest key available (GET /api/security/at-rest)"})),
            )
                .into_response();
        }
        Err(_) => String::new(),
    };
    let Some(tf) = serde_json::from_str::<Value>(&raw).ok() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "status": "error", "detail": format!("grant file for {account} is unreadable")})),
        )
            .into_response();
    };
    if tf["disconnected"] == true {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok":false,"status":"needs_auth","detail":"account was disconnected"})),
        )
            .into_response();
    }
    let s = |k: &str| tf.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    // Slack's ordinary bot grants do not expire when rotation is disabled.
    // Unknown Google expiry still requires a refresh; it is not evidence of a
    // nonexpiring token. Rotating Slack grants always carry an expiry.
    let expires_at = tf.get("expires_at").and_then(Value::as_f64);
    let remaining = expires_at.map(|exp| exp - now_ts());
    let nonexpiring = family != "google" && expires_at.is_none() && s("refresh_token").is_empty();
    if !s("token").is_empty() && (remaining.is_some_and(|left| left > minimum_lifetime) || nonexpiring) {
        return Json(json!({
            "ok":true,"access_token":s("token"),"token_type":"Bearer",
            "expires_in":remaining.map(|left| left as u64),
            "scope":tf.get("scopes").and_then(Value::as_str).unwrap_or(scope),
            "subject":account,"identity_unverified":tf["identity_unverified"],"source":"user-grant (stored)","usage":"Authorization: Bearer <access_token>",
        })).into_response();
    }
    let refresh = s("refresh_token");
    if refresh.is_empty() {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "status": "needs_reauth",
                "detail": format!("the stored grant for {account} has no refresh token — re-approve once and every worker is repaired"),
                "reconnect": format!("POST /api/connectors/{family}/auth?account={account}"),
            })),
        )
            .into_response();
    }
    let token_uri = {
        let t = s("token_uri");
        if t.is_empty() {
            DEFAULT_TOKEN_URI.to_string()
        } else {
            t
        }
    };
    // A Google grant already rejected is tried once an hour, not on every
    // mint (AF-1742: gcal and the canary re-presented a dead token for weeks).
    let now = now_ts();
    if family == "google" {
        if let google_grant::Gate::Skip { since, next_probe_in } =
            google_grant::before_refresh(&ctx.home, account, &refresh, now)
        {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "ok": false,
                    "status": "needs_reauth",
                    "detail": google_grant::parked_error(account, since, next_probe_in, now),
                    "next_probe_in_s": next_probe_in.ceil() as u64,
                    "reconnect": format!("POST /api/connectors/{family}/auth?account={account} → open authorize_url, approve"),
                })),
            )
                .into_response();
        }
    }
    let form = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("refresh_token".to_string(), refresh.clone()),
        ("client_id".to_string(), s("client_id")),
        ("client_secret".to_string(), s("client_secret")),
    ];
    let reply = ctx.http.post_form(&token_uri, &form).await;
    if family == "google" {
        match &reply {
            Ok((st, body)) if *st >= 400 || body.get("error").is_some() => {
                google_grant::refresh_failed(&ctx.home, account, &refresh, *st, body, now)
            }
            Ok((_, body)) if body.get("access_token").and_then(Value::as_str).is_some_and(|a| !a.is_empty()) => {
                google_grant::refresh_ok(&ctx.home, account, &refresh, body, now)
            }
            _ => {}
        }
    }
    match reply {
        Ok((_, body)) if matches!(body.get("error").and_then(Value::as_str), Some("invalid_grant" | "invalid_refresh_token" | "token_revoked" | "token_expired" | "invalid_auth")) => {
            tracing::warn!(
                connector=id, family, account,
                provider_error=body["error"].as_str().unwrap_or("revoked"),
                verdict="connector_grant_revoked",
                "provider rejected the saved refresh credential; re-approval required"
            );
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "ok": false,
                    "status": "needs_reauth",
                    "detail": format!("the grant for {account} was revoked or expired. One re-approval repairs every worker."),
                    "reconnect": format!("POST /api/connectors/{family}/auth?account={account} → open authorize_url, approve"),
                })),
            )
                .into_response()
        }
        Ok((st, body)) if st < 400 => {
            let access = body.get("access_token").and_then(Value::as_str).unwrap_or("");
            if access.is_empty() {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"ok": false, "status": "error", "detail": "refresh answered without an access token"})),
                )
                    .into_response();
            }
            let expires_in = body.get("expires_in").and_then(Value::as_f64).unwrap_or(3599.0);
            let updated = match oauth_store::refreshed(&tf, &body, true) {
                Ok(updated) => updated,
                Err(error) => return (StatusCode::BAD_GATEWAY, Json(json!({"ok":false,"error":error.to_string()}))).into_response(),
            };
            if let Err(error) = oauth_store::persist_refresh(&ctx.home, family, account, &path, &tf, updated) {
                return storage_error(error);
            }
            tracing::info!(
                "connector_token: {} minted from user grant for {} (family {family}) expires_in={}",
                id,
                account,
                expires_in as u64
            );
            Json(json!({
                "ok": true,
                "access_token": access,
                "token_type": "Bearer",
                "expires_in": expires_in as u64,
                "scope": tf.get("scopes").and_then(Value::as_str).unwrap_or(scope),
                "subject": account,
                "source": "user-grant (refreshed)",
                "identity_unverified": tf["identity_unverified"],
                "usage": "Authorization: Bearer <access_token>",
            }))
            .into_response()
        }
        Ok((st, _)) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "status": "error", "detail": format!("token refresh failed: HTTP {st}; saved credentials retained")})),
        )
            .into_response(),
        Err(_) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "status": "error", "detail": "token refresh transport failed; saved credentials retained"})),
        )
            .into_response(),
    }
}

// ---- GET /api/connectors/accounts — the consolidated per-ACCOUNT view ------

/// Rollup cache: the probes behind this (gmail getProfile, Google refresh) are
/// real provider round trips, and BOTH the endpoint and the autofix detector
/// read the rollup — one probe per account per 300s, however many readers.
/// Keyed by HOME so two homes can never serve each other's rollup — in prod
/// there is one home, but tests run many temp homes in one process, and an
/// unkeyed cache let one test's fixture answer another test's tick.
static ROLLUP_CACHE: Mutex<std::collections::BTreeMap<PathBuf, (Instant, Value)>> =
    Mutex::new(std::collections::BTreeMap::new());
const ROLLUP_TTL_S: u64 = 300;

/// Bumped by every invalidation. A rollup records it before probing and only
/// caches its result if no invalidation landed meanwhile: a rollup started
/// before an account connected used to finish after the callback's
/// invalidation and cache the stale list for the full TTL (the flaky
/// `declared_oauth_connector_lifecycle_survives_sigkill`, 1 account of 2).
static ROLLUP_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Is `id` one of the builtin Google connectors (they share one grant)?
pub(super) fn is_google_connector(id: &str) -> bool {
    provider(id).is_some_and(|p| family_of(p) == "google")
}

/// Disconnect a Google account: revoke its token at Google, then delete the
/// grant and its Gmail copy. Before this, the Connections tab's Disconnect
/// answered every Google account with "use the provider's existing disconnect
/// flow for builtins", and no such flow existed (sandbox, 2026-10-30: a
/// mailbox connected by mistake could not be removed from the dashboard).
/// The files are deleted even when Google's revoke fails, so amux stops using
/// the grant either way; `provider_revoked` says which happened. Logs
/// verdict=google_grant_disconnected.
pub(super) async fn disconnect_google(ctx: &ConnectorsCtx, account: &str) -> Response {
    if !crate::integrations::oauth_store::valid_account(account) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid account"}))).into_response();
    }
    let grant = ctx.home.join("connectors").join("google").join(format!("{account}.json"));
    let mirror = ctx.home.join("gmail-tokens").join(format!("{account}.json"));
    let token = [&grant, &mirror].iter().find_map(|p| {
        let v: Value = serde_json::from_str(&crate::integrations::secure_store::read_string(p).ok()?).ok()?;
        ["refresh_token", "token", "access_token"].iter()
            .find_map(|k| v[*k].as_str().filter(|t| !t.is_empty()).map(str::to_string))
    });
    let held = grant.exists() || mirror.exists();
    if !held {
        return (StatusCode::NOT_FOUND, Json(json!({"error": format!("no Google grant for {account}")}))).into_response();
    }
    let revoked = match &token {
        Some(t) => matches!(ctx.http.post_form("https://oauth2.googleapis.com/revoke", &[("token".to_string(), t.clone())]).await,
            Ok((s, _)) if s < 300 || s == 400),
        None => false,
    };
    let removed: Vec<&str> = [("grant", &grant), ("gmail", &mirror)].iter()
        .filter(|(_, p)| std::fs::remove_file(p).is_ok()).map(|(k, _)| *k).collect();
    invalidate_rollup(&ctx.home);
    tracing::info!(account, provider_revoked = revoked, removed = ?removed, measured = true, n_considered = 1,
        verdict = "google_grant_disconnected", "a Google account was disconnected; amux no longer holds its grant");
    Json(json!({"ok": true, "account": account, "disconnected": true, "provider_revoked": revoked, "removed": removed})).into_response()
}

/// Which grant generation is current. Bumped by every grant change (connect,
/// reconnect, disconnect, a refresh that rotated a token), so a cache of
/// grant health from an older generation is stale whatever its age.
pub(crate) fn grant_epoch() -> u64 {
    ROLLUP_GEN.load(std::sync::atomic::Ordering::SeqCst)
}

/// Drop the cached rollup for `home` and stop any rollup already in flight
/// from caching what it computed before this change. Also voids every cached
/// Gmail health verdict, which carries the epoch it was read in.
pub(crate) fn invalidate_rollup(home: &std::path::Path) {
    ROLLUP_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    ROLLUP_CACHE.lock().expect("rollup cache").remove(home);
}

/// Canary targets: the cheapest real call per Google service, gated on the
/// grant actually covering it (a gmail-only grant must read `not_granted` for
/// calendar, never red — the inverse of the "connected but useless" lie).
/// A refreshable token proves only the TOKEN leg; these prove the API serves.
const CANARY_TARGETS: &[(&str, &str, &str)] = &[
    (
        "gmail",
        "https://gmail.googleapis.com/gmail/v1/users/me/profile",
        "auth/gmail.",
    ),
    (
        "calendar",
        "https://www.googleapis.com/calendar/v3/users/me/calendarList?maxResults=1",
        "auth/calendar",
    ),
    (
        "drive",
        "https://www.googleapis.com/drive/v3/about?fields=user",
        "auth/drive",
    ),
];

/// Build the per-account rollup: every account amux holds any credential for,
/// which families cover it, each one's LIVE health, and — when broken — the
/// ONE reconnect action. This is the view the owner's "do it once per account"
/// resolves through: each row is one approval at most.
pub(crate) async fn accounts_rollup(
    http: &Arc<dyn HttpTransport>,
    home: &std::path::Path,
    bypass_cache: bool,
) -> Value {
    if !bypass_cache {
        if let Some((at, v)) = ROLLUP_CACHE
            .lock()
            .expect("rollup cache")
            .get(home)
            .cloned()
        {
            if at.elapsed().as_secs() < ROLLUP_TTL_S {
                return v;
            }
        }
    }
    let gen_at_start = ROLLUP_GEN.load(std::sync::atomic::Ordering::SeqCst);
    let mut rows: std::collections::BTreeMap<String, Map<String, Value>> = Default::default();
    // Per-account canary legs (AMUX-3430): the CONTINUES-working proof, one
    // cheap real API call per granted service on every cache refresh.
    let mut canaries: std::collections::BTreeMap<String, Map<String, Value>> = Default::default();
    let legacy_gmail: std::collections::BTreeSet<String> =
        connected_accounts_in(home).into_iter().collect();
    // Gmail (legacy store) — health via the SAME probe /api/gmail/accounts uses.
    // That probe is a real getProfile round trip, so it doubles as the gmail
    // canary leg for these accounts (mirrored below, never pinged twice).
    for a in &legacy_gmail {
        let health = super::gmail_auth::health_for(http.clone(), home, a).await;
        rows.entry(a.clone())
            .or_default()
            .insert("gmail".into(), json!(health));
        canaries.entry(a.clone()).or_default().insert(
            "gmail".into(),
            json!({"status": health, "via": "gmail_probe", "checked_at": now_ts()}),
        );
    }
    // Family stores. Google health: fresh expires_at is ok on its face; stale
    // exercises the refresh token — the needs_reauth discriminator.
    for family in ["google", "slack", "mattermost"] {
        for a in store_accounts(home, family) {
            let path = store_path(home, family, &a);
            let read = crate::integrations::secure_store::read_string(&path);
            let locked = read.as_ref().is_err_and(crate::integrations::at_rest::is_locked);
            let tf: Value = read
                .ok()
                .and_then(|r| serde_json::from_str(&r).ok())
                .unwrap_or(json!({}));
            let health = if locked {
                "locked".to_string()
            } else if family == "slack" {
                let ctx = ConnectorsCtx { home: home.into(), http: http.clone() };
                let response = mint_from_user_grant(&ctx, "slack", "slack", &a, "").await;
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.ok();
                let body: Value = body.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
                if status.is_success() { "ok" } else if body["status"] == "needs_reauth" { "needs_reauth" } else { "not_connected" }.to_string()
            } else if family != "google" {
                // Slack bot tokens do not expire; Mattermost session tokens
                // can be revoked server-side with no local signal — for both,
                // presence says nothing about whether the token still works.
                // The canary below is the live check.
                "ok".to_string()
            } else if tf
                .get("expires_at")
                .and_then(Value::as_f64)
                .is_some_and(|e| e - now_ts() > 60.0)
            {
                "ok".to_string()
            } else {
                probe_google_refresh(http, home, &a, &path, &tf).await
            };
            rows.entry(a.clone())
                .or_default()
                .insert(family.into(), json!(health));
            let legs = canaries.entry(a.clone()).or_default();
            if family == "google" && oauth_store::is_youtube_brand(&a) {
                canary_youtube_brand_leg(http, &path, &health, legs).await;
            } else if family == "google" {
                canary_google_legs(http, &path, &health, legacy_gmail.contains(&a), legs).await;
            } else if family == "slack" && health == "ok" {
                let committed: Value = crate::integrations::secure_store::read_json(&path).unwrap_or_default();
                let token = committed.get("token").and_then(Value::as_str).unwrap_or("");
                legs.insert("slack".into(), canary_slack_leg(http, token).await);
            } else if family == "mattermost" && health == "ok" {
                let token = tf.get("token").and_then(Value::as_str).unwrap_or("");
                let base_url = tf.get("base_url").and_then(Value::as_str).unwrap_or("");
                legs.insert(
                    "mattermost".into(),
                    canary_mattermost_leg(http, base_url, token).await,
                );
            }
        }
    }
    declared_oauth::rollup(http, home, &mut rows, &mut canaries).await;
    let mut accounts: Vec<Value> = Vec::new();
    let mut needs_reauth: Vec<Value> = Vec::new();
    for (account, families) in rows {
        let broken: Vec<String> = families
            .iter()
            .filter(|(_, v)| v.as_str() == Some("needs_reauth"))
            .map(|(k, _)| k.clone())
            .collect();
        let reconnect_family = if broken.iter().any(|f| f == "gmail" || f == "google") {
            Some("google")
        } else if broken.first().map(String::as_str) == Some("slack") {
            Some("slack")
        } else {
            broken.iter().find(|id| def_of(home, id).is_some_and(|d| !d.builtin && d.kind == "oauth2")).map(String::as_str)
        };
        let reconnect = reconnect_family.map(|f| {
            format!(
                "POST /api/connectors/{f}/auth?account={account} → open authorize_url, approve once"
            )
        });
        if let Some(rc) = &reconnect {
            // The age travels with the finding, so a reader sees the clock
            // without going to the log (AMUX-5019).
            let last_ok = ["google", "slack", "mattermost"]
                .iter()
                .map(|f| store_path(home, f, &account))
                .find_map(|p| grant_last_ok_age_days(&p));
            needs_reauth.push(json!({
                "account": account,
                "broken": broken,
                "reconnect": rc,
                "last_ok_age_days": last_ok,
                "measured": last_ok.is_some(),
            }));
        }
        // A Gmail-only grant (the legacy /api/gmail/auth flow) reads healthy
        // while calendar, drive and docs were never granted, so every
        // calendar call for that account fails with nothing on this page to
        // say why. Name the gap and the one grant that closes it.
        let missing: Vec<&str> =
            if families.contains_key("gmail") && !families.contains_key("google") {
                vec!["google"]
            } else {
                Vec::new()
            };
        let connect = (!missing.is_empty()).then(|| {
            format!("POST /api/connectors/google/auth?account={account} → open authorize_url, approve once (adds calendar, drive, docs)")
        });
        if !missing.is_empty() {
            tracing::warn!(
                account = %account,
                verdict = "connector_grant_partial",
                "account has a Gmail grant but no Google grant: calendar, drive and docs are not authorized"
            );
        }
        // What amux recorded about the Google grant (AF-1742): consent time,
        // scopes, mint count, the provider's last refusal, the hourly probe.
        let grant = (families.contains_key("google") || families.contains_key("gmail"))
            .then(|| google_grant::public_record(home, &account, now_ts()));
        accounts.push(json!({
            "account": account,
            "families": families,
            "grant": grant,
            "canary": canaries.get(&account).cloned().map(Value::Object),
            "needs_reauth": !broken.is_empty(),
            "reconnect": reconnect,
            "missing": missing,
            "connect": connect,
        }));
    }
    // Persist the canary map with a timestamp: last-checked must survive the
    // frequent self-adopt restarts, or silence after a restart reads as
    // health (in-memory state is fiction — ethos D1).
    let canary_file = json!({
        "checked_at": now_ts(),
        "accounts": canaries.iter().map(|(k, v)| (k.clone(), Value::Object(v.clone()))).collect::<Map<_, _>>(),
    });
    let _ = crate::integrations::secure_store::write(
        &home.join("connectors/canary.json"),
        canary_file.to_string().as_bytes(),
    );
    let out = json!({
        "accounts": accounts,
        "needs_reauth": needs_reauth,
        "note": "One row per account; one approval repairs every family listed as needs_reauth (a Google grant covers gmail + calendar + drive/docs at once and every worker shares it). canary = one real API call per granted service on every refresh (~5min): ok / api_error / not_granted / unreachable, with checked_at.",
    });
    {
        let mut cache = ROLLUP_CACHE.lock().expect("rollup cache");
        if ROLLUP_GEN.load(std::sync::atomic::Ordering::SeqCst) == gen_at_start {
            cache.insert(home.to_path_buf(), (Instant::now(), out.clone()));
        } else {
            tracing::info!(verdict = "connector_rollup_not_cached_stale", measured = true, n_considered = 1,
                "connector rollup computed across a credential change; served once, not cached");
        }
    }
    out
}

/// Exercise a stored Google grant's refresh token; persist a successful
/// refresh so the next reader skips the round trip. Same discriminator as the
/// gmail probe: `invalid_grant` → needs_reauth, anything else unusable →
/// not_connected.
/// Days since this grant last refreshed successfully (AMUX-5019).
///
/// Read from the store file's mtime, because a successful refresh REWRITES the
/// file with the new access token and a failed one does not. So the mtime is
/// the last moment the grant demonstrably worked, and it needs no new column.
///
/// This number is the whole point: "needs_reauth" on its own has been true for
/// these accounts repeatedly and says nothing about the clock they die on.
/// Measured 2026-09-23 across one OAuth client, five accounts:
///   owner@mixpeek.com, info@mixpeek.com   refresh OK
///   family@example.com, hello@amux.io,
///   personal@example.com               invalid_grant,
///                                         "Token has been expired or revoked."
/// The two that survive are in the same Google Workspace as the Cloud project
/// that owns the client (the operator's own GCP project). That is the documented
/// exemption from the 7-day refresh-token expiry an app in TESTING gives every
/// other user. With this age recorded, the next occurrence says so itself.
fn grant_last_ok_age_days(path: &std::path::Path) -> Option<f64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let secs = std::time::SystemTime::now()
        .duration_since(modified)
        .ok()?
        .as_secs_f64();
    Some(secs / 86_400.0)
}

async fn probe_google_refresh(
    http: &Arc<dyn HttpTransport>,
    home: &std::path::Path,
    account: &str,
    path: &std::path::Path,
    _snapshot: &Value,
) -> String {
    let _lease = match oauth_store::lock(home, "google", account).await {
        Ok(lease) => lease,
        Err(_) => return "storage_error".into(),
    };
    let tf: Value = match crate::integrations::secure_store::read_json::<Value>(path) {
        Ok(tf) if tf.is_object() => tf,
        _ => return "storage_error".into(),
    };
    if tf
        .get("expires_at")
        .and_then(Value::as_f64)
        .is_some_and(|exp| exp - now_ts() > 60.0)
        && tf
            .get("token")
            .and_then(Value::as_str)
            .is_some_and(|token| !token.is_empty())
    {
        return "ok".into();
    }
    let s = |k: &str| tf.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let refresh = s("refresh_token");
    if refresh.is_empty() {
        return "needs_reauth".into();
    }
    let token_uri = {
        let t = s("token_uri");
        if t.is_empty() {
            DEFAULT_TOKEN_URI.to_string()
        } else {
            t
        }
    };
    // The canary obeys the same hourly back-off as every reader (AF-1742).
    let now = now_ts();
    if let google_grant::Gate::Skip { .. } = google_grant::before_refresh(home, account, &refresh, now) {
        return "needs_reauth".into();
    }
    let form = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("refresh_token".to_string(), refresh.clone()),
        ("client_id".to_string(), s("client_id")),
        ("client_secret".to_string(), s("client_secret")),
    ];
    let reply = http.post_form(&token_uri, &form).await;
    if let Ok((st, body)) = &reply {
        if *st >= 400 {
            google_grant::refresh_failed(home, account, &refresh, *st, body, now);
        }
    }
    match reply {
        Ok((st, body)) if st < 400 => {
            let access = body
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or("");
            if access.is_empty() {
                return "not_connected".into();
            }
            let updated = match oauth_store::refreshed(&tf, &body, true) {
                Ok(updated) => updated,
                Err(_) => return "not_connected".into(),
            };
            if oauth_store::persist_refresh(home, "google", account, path, &tf, updated).is_err() {
                return "storage_error".into();
            }
            google_grant::refresh_ok(home, account, &refresh, &body, now);
            "ok".into()
        }
        Ok((_, body)) if body.to_string().contains("invalid_grant") => {
            // THE PROVIDER'S OWN WORDS, PLUS THE CLOCK. "needs_reauth" alone
            // has been true for these accounts repeatedly and cannot show that
            // they die on a schedule (AMUX-5019).
            let desc = body
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("no description")
                .to_string();
            let age = grant_last_ok_age_days(path);
            tracing::warn!(
                account = %path.file_stem().and_then(|s| s.to_str()).unwrap_or("?"),
                provider_error = %desc,
                last_ok_age_days = age.unwrap_or(-1.0),
                measured = age.is_some(),
                n_considered = 1,
                verdict = "connector_grant_expired",
                "a stored Google grant no longer refreshes; the age is how long it lasted"
            );
            "needs_reauth".into()
        }
        _ => "not_connected".into(),
    }
}

/// Ping every service the Google grant covers with one cheap real call
/// (AMUX-3430). Distinctions that matter downstream: `api_error` (the provider
/// ANSWERED with a failure — the canary finding) vs `unreachable` (transport
/// error — network trouble is not connector rot, never a card) vs
/// `not_granted` (scope-gated, neutral). When the account also has a legacy
/// gmail token, the gmail leg was already proven by health_for's real
/// getProfile round trip and is mirrored, not pinged twice.
async fn canary_google_legs(
    http: &Arc<dyn HttpTransport>,
    store: &std::path::Path,
    health: &str,
    gmail_already_probed: bool,
    legs: &mut Map<String, Value>,
) {
    if health != "ok" {
        // No usable token: every covered leg inherits the grant's state so
        // the canary never claims silence where the grant itself is broken.
        legs.insert(
            "grant".into(),
            json!({"status": health, "checked_at": now_ts()}),
        );
        return;
    }
    // Re-read: probe_google_refresh may have just rotated the token in place.
    let tf: Value = crate::integrations::secure_store::read_string(store)
        .ok()
        .and_then(|r| serde_json::from_str(&r).ok())
        .unwrap_or(json!({}));
    let token = tf.get("token").and_then(Value::as_str).unwrap_or("");
    let scopes = tf.get("scopes").and_then(Value::as_str).unwrap_or("");
    for (svc, url, marker) in CANARY_TARGETS {
        if !scopes.contains(marker) {
            legs.insert((*svc).into(), json!({"status": "not_granted"}));
            continue;
        }
        if *svc == "gmail" && gmail_already_probed {
            continue;
        }
        let leg = match http.get(url, Some(token)).await {
            Ok((st, _)) if st < 400 => json!({"status": "ok", "http": st, "checked_at": now_ts()}),
            Ok((st, body)) => json!({
                "status": "api_error",
                "http": st,
                "detail": body.to_string().chars().take(200).collect::<String>(),
                "checked_at": now_ts(),
            }),
            Err(e) => json!({"status": "unreachable", "detail": e, "checked_at": now_ts()}),
        };
        legs.insert((*svc).into(), leg);
    }
}

/// A brand channel's only service is YouTube, so its one leg is the channel
/// read. Mailbox, calendar and drive legs would all read not_granted and make
/// a healthy channel look broken.
async fn canary_youtube_brand_leg(
    http: &Arc<dyn HttpTransport>,
    store: &std::path::Path,
    health: &str,
    legs: &mut Map<String, Value>,
) {
    if health != "ok" {
        legs.insert("grant".into(), json!({"status": health, "checked_at": now_ts()}));
        return;
    }
    let tf: Value = crate::integrations::secure_store::read_json(store).unwrap_or_default();
    let token = tf.get("token").and_then(Value::as_str).unwrap_or("");
    let leg = match http.get(YOUTUBE_MY_CHANNEL_URL, Some(token)).await {
        Ok((st, _)) if st < 400 => json!({"status": "ok", "http": st, "checked_at": now_ts()}),
        Ok((st, _)) => json!({"status": "api_error", "http": st, "checked_at": now_ts()}),
        Err(e) => json!({"status": "unreachable", "detail": e, "checked_at": now_ts()}),
    };
    legs.insert("youtube".into(), leg);
}

/// Slack canary: auth.test is the cheapest authenticated call and answers
/// `{"ok":false}` with HTTP 200 on a dead token, so the body is the verdict.
async fn canary_slack_leg(http: &Arc<dyn HttpTransport>, token: &str) -> Value {
    match http
        .get("https://slack.com/api/auth.test", Some(token))
        .await
    {
        Ok((st, body)) if st < 400 && body.get("ok").is_some_and(|v| v == true) => {
            json!({"status": "ok", "checked_at": now_ts()})
        }
        Ok((st, body)) => json!({
            "status": "api_error",
            "http": st,
            "detail": body.get("error").and_then(Value::as_str).unwrap_or("").to_string(),
            "checked_at": now_ts(),
        }),
        Err(e) => json!({"status": "unreachable", "detail": e, "checked_at": now_ts()}),
    }
}

/// Mattermost canary: `GET /api/v4/users/me` is the cheapest authenticated
/// call — a dead session token answers 401, distinct from the store simply
/// existing (a session that has since expired or been revoked server-side).
async fn canary_mattermost_leg(
    http: &Arc<dyn HttpTransport>,
    base_url: &str,
    token: &str,
) -> Value {
    match http
        .get(&format!("{base_url}/api/v4/users/me"), Some(token))
        .await
    {
        Ok((st, _)) if st < 400 => json!({"status": "ok", "checked_at": now_ts()}),
        Ok((st, body)) => json!({
            "status": "api_error",
            "http": st,
            "detail": body.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
            "checked_at": now_ts(),
        }),
        Err(e) => json!({"status": "unreachable", "detail": e, "checked_at": now_ts()}),
    }
}

async fn accounts_view(Extension(ctx): Extension<Arc<ConnectorsCtx>>) -> Response {
    Json(accounts_rollup(&ctx.http, &ctx.home, false).await).into_response()
}

#[path = "connector_maintenance.rs"]
mod maintenance;

/// Server maintenance and isolated HTTP/process tests share this exact pass.
pub async fn maintenance_pass(ctx: &ConnectorsCtx) -> Value {
    maintenance::pass(ctx).await
}

pub fn routes() -> Router<AppState> {
    routes_with(default_ctx())
}

/// A bearer for builtin connector `id`, resolved exactly as
/// `POST /api/connectors/{id}/token?account=` resolves it (the account's stored
/// grant, else the domain-wide service account), for server-side callers that
/// spend the token and never return it (`api/social.rs`). The principal is
/// whoever `headers` proves, resolved exactly as for the HTTP route
/// (`connector_scope::resolve`): the original request's verified owner, member
/// or worker token, or, for a job running inside the server, the job's
/// `org::policy_headers("job:<name>")` mark plus the worker it acts for. Empty
/// headers prove nobody and count as anonymous. The error is the mint's JSON
/// with any bearer removed.
/// The requested scopes a stored grant (its JSON text) does not hold. A grant
/// that names no scopes cannot be judged, so nothing reads as missing.
fn grant_missing_scopes(grant: &str, requested: &str) -> Vec<String> {
    let parsed: Value = serde_json::from_str(grant).unwrap_or_default();
    let Some(held) = parsed["scopes"].as_str().filter(|h| !h.trim().is_empty()) else {
        return Vec::new();
    };
    let held: std::collections::HashSet<&str> = held.split_whitespace().collect();
    requested.split_whitespace().filter(|s| !held.contains(s)).map(str::to_string).collect()
}

#[cfg(test)]
mod grant_scope_tests {
    use super::grant_missing_scopes as m;
    #[test]
    fn a_mailbox_grant_does_not_answer_for_youtube() {
        let grant = r#"{"scopes":"openid https://x/gmail.send https://x/drive"}"#;
        assert_eq!(m(grant, "https://x/youtube.readonly https://x/drive"), vec!["https://x/youtube.readonly"]);
        assert!(m(grant, "https://x/drive openid").is_empty(), "a grant holding every scope still answers");
        assert!(m(r#"{"token":"t"}"#, "https://x/drive").is_empty(), "no recorded scopes cannot be judged");
        assert!(m("not json", "https://x/drive").is_empty());
    }
}

pub(crate) async fn bearer_for(
    state: AppState,
    headers: HeaderMap,
    id: &str,
    account: &str,
) -> Result<String, Value> {
    bearer_for_scopes(state, headers, id, account, None).await
}

/// `bearer_for`, asking only for `scopes` (space-separated) instead of all the
/// connector's scopes. One scope the domain has not delegated fails a service
/// account's whole request, so a caller that only reads should say so.
pub(crate) async fn bearer_for_scopes(
    state: AppState,
    headers: HeaderMap,
    id: &str,
    account: &str,
    scopes: Option<&str>,
) -> Result<String, Value> {
    let mut q = std::collections::HashMap::from([("account".to_string(), account.to_string())]);
    if let Some(scopes) = scopes {
        q.insert("scopes".to_string(), scopes.to_string());
    }
    let resp = mint_connector_token(
        State(state),
        Extension(default_ctx()),
        Path(id.to_string()),
        headers,
        Query(q),
    )
    .await;
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap_or_default();
    let mut v: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    match v["access_token"].as_str() {
        Some(t) if status.is_success() => Ok(t.to_string()),
        _ => {
            if let Some(o) = v.as_object_mut() {
                o.remove("access_token");
            }
            Err(json!({"http_status": status.as_u16(), "mint": v}))
        }
    }
}

pub fn routes_with(ctx: Arc<ConnectorsCtx>) -> Router<AppState> {
    Router::new()
        .route("/api/connectors", get(list).post(create_connector))
        .route(
            "/api/connectors/{id}",
            axum::routing::delete(delete_connector),
        )
        .route("/api/connectors/accounts", get(accounts_view))
        .route("/api/connectors/maintenance", get(maintenance::view))
        .route("/api/connectors/{id}/credentials", post(set_credentials))
        .route("/api/connectors/{id}/auth", post(begin_auth))
        .route("/api/connectors/{id}/test", post(test_connection))
        .route("/api/connectors/{id}/approve-send", post(approve_send))
        .route("/api/connectors/{id}/token", post(mint_connector_token))
        .route(
            "/api/connectors/{id}/accounts/{account}",
            axum::routing::delete(declared_oauth::disconnect),
        )
        .layer(Extension(ctx))
}

/// The PUBLIC callback (provider redirects carry no bearer; the single-use
/// server-minted state is the guard — same mount rationale as gmail_auth).
pub fn callback_routes() -> Router<AppState> {
    callback_routes_with(default_ctx())
}

pub fn callback_routes_with(ctx: Arc<ConnectorsCtx>) -> Router<AppState> {
    Router::new()
        .route("/api/connectors/{family}/callback", get(callback))
        .layer(Extension(ctx))
}

#[cfg(test)]
mod declared_connector_tests {
    use super::*;

    /// Declaring a connector must not require a rebuild (AMUX-3993).
    ///
    /// Before this, the registry was a const table and the module header called
    /// adding a row "trivial" — but it is a code edit, a commit and a deploy
    /// before the owner can paste a key. These cells pin the runtime path.
    fn home() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn a_declared_api_key_connector_round_trips_through_the_store() {
        let h = home();
        let list = vec![CustomProvider {
            id: "acme".into(),
            label: "Acme".into(),
            category: String::new(),
            kind: "api_key".into(),
            key_env: "ACME_API_KEY".into(),
            client_id_env: String::new(),
            client_secret_env: String::new(),
            authorize_url: String::new(),
            token_url: String::new(),
            scopes: String::new(),
            setup_note: String::new(),
            docs: String::new(),
            test_url: String::new(),
            approved_sends: String::new(),
        }];
        save_custom(h.path(), &list).expect("save");
        let d = def_of(h.path(), "acme").expect("declared connector must resolve");
        assert_eq!(d.env_keys, vec!["ACME_API_KEY".to_string()]);
        assert_eq!(d.kind, "api_key");
        assert!(!d.builtin, "a declared row must not claim to be builtin");
        assert_eq!(
            d.category, "Custom",
            "an empty category gets a default, not an empty column"
        );
    }

    /// THE SEAM IS ONE SEAM. A builtin and a declared row must both resolve
    /// through `def_of`, or the tab has two lists with two sets of rules — the
    /// mistake this module's header warns about.
    #[test]
    fn builtins_and_declared_rows_resolve_through_the_same_function() {
        let h = home();
        save_custom(
            h.path(),
            &[CustomProvider {
                id: "acme".into(),
                label: "Acme".into(),
                category: String::new(),
                kind: "api_key".into(),
                key_env: "ACME_API_KEY".into(),
                client_id_env: String::new(),
                client_secret_env: String::new(),
                authorize_url: String::new(),
                token_url: String::new(),
                scopes: String::new(),
                setup_note: String::new(),
                docs: String::new(),
                test_url: String::new(),
                approved_sends: String::new(),
            }],
        )
        .unwrap();
        let all = defs(h.path());
        assert!(
            all.iter().any(|d| d.id == "granola" && d.builtin),
            "builtins must be present"
        );
        assert!(
            all.iter().any(|d| d.id == "acme" && !d.builtin),
            "declared rows must be present"
        );
        // And a builtin still resolves with the SAME call the declared one uses.
        assert!(def_of(h.path(), "granola").is_some_and(|d| d.builtin));
    }

    /// Ids are REJECTED, never rewritten. A silently-sanitised id is one the
    /// caller cannot find again, and it is used as a path component under
    /// ~/.amux/connectors/.
    #[test]
    fn ids_and_env_names_are_rejected_rather_than_sanitised() {
        assert!(valid_connector_id("acme-corp_1"));
        assert!(!valid_connector_id(""), "empty");
        assert!(!valid_connector_id("Acme"), "uppercase");
        assert!(!valid_connector_id("../etc/passwd"), "path traversal");
        assert!(!valid_connector_id("a b"), "space");
        assert!(!valid_connector_id(&"x".repeat(65)), "over length");

        assert!(valid_env_name("ACME_API_KEY"));
        assert!(!valid_env_name("acme_api_key"), "lowercase");
        assert!(!valid_env_name("1ACME"), "leading digit");
        assert!(
            !valid_env_name("ACME-KEY"),
            "hyphen is not legal in an env name"
        );
        assert!(!valid_env_name(""), "empty");
    }

    /// CONTROL for the cell above: the validators must ACCEPT the shape the tab
    /// actually sends, or "reject everything" would pass every assertion there.
    #[test]
    fn the_validators_accept_a_realistic_declaration() {
        assert!(valid_connector_id("linear"));
        assert!(valid_connector_id("openai"));
        assert!(valid_env_name("LINEAR_API_KEY"));
        assert!(valid_env_name("OPENAI_API_KEY"));
    }

    /// An OAuth row exposes the two env names the paste is restricted to, and an
    /// api_key row exposes one. `set_credentials` derives its allow-list from
    /// exactly this, so a wrong shape here is a wrong write restriction there.
    #[test]
    fn oauth_declares_two_env_keys_and_api_key_declares_one() {
        let oauth = CustomProvider {
            id: "vend".into(),
            label: "Vend".into(),
            category: String::new(),
            kind: "oauth2".into(),
            key_env: String::new(),
            client_id_env: "VEND_CLIENT_ID".into(),
            client_secret_env: "VEND_CLIENT_SECRET".into(),
            authorize_url: "https://vend.example/authorize".into(),
            token_url: "https://vend.example/token".into(),
            scopes: "read".into(),
            setup_note: String::new(),
            docs: String::new(),
            test_url: String::new(),
            approved_sends: String::new(),
        };
        let d = Def::from(&oauth);
        assert_eq!(d.kind, "oauth2");
        assert_eq!(
            d.env_keys,
            vec![
                "VEND_CLIENT_ID".to_string(),
                "VEND_CLIENT_SECRET".to_string()
            ]
        );
        assert_eq!(d.authorize_url, "https://vend.example/authorize");
    }

    fn declared(key: &str, test_url: &str) -> CustomProvider {
        serde_json::from_value(json!({"id": "acme", "label": "Acme", "kind": "api_key", "key_env": key, "test_url": test_url})).unwrap()
    }

    struct Seen(std::sync::Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl HttpTransport for Seen {
        async fn post_form(&self, url: &str, _: &[(String, String)]) -> Result<(u16, Value), String> {
            self.0.lock().unwrap().push(url.into());
            Ok((200, json!({})))
        }
        async fn get(&self, url: &str, _: Option<&str>) -> Result<(u16, Value), String> {
            self.0.lock().unwrap().push(url.into());
            Ok((200, json!({})))
        }
        async fn post_json(&self, url: &str, _: Option<&str>, _: &Value) -> Result<(u16, Value), String> {
            self.0.lock().unwrap().push(url.into());
            Ok((200, json!({})))
        }
    }

    /// Security review, 2026-12-18: the key goes only where the owner agreed,
    /// and a changed key name or host ends the agreement.
    #[tokio::test]
    async fn a_declared_key_is_sent_only_where_the_owner_agreed() {
        let h = home();
        std::fs::write(h.path().join("server.env"), "ACME_API_KEY=v\nOTHER_KEY=o\n").unwrap();
        let seen = std::sync::Arc::new(Seen(Default::default()));
        let ctx = std::sync::Arc::new(ConnectorsCtx { http: seen.clone(), home: h.path().into() });
        let mut c = declared("ACME_API_KEY", "https://api.acme.test/me");
        let run = |c: &CustomProvider| {
            save_custom(h.path(), std::slice::from_ref(c)).unwrap();
            let ctx = ctx.clone();
            async move {
                let r = test_connection(Extension(ctx), Path("acme".into())).await;
                serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap()
            }
        };
        let v = run(&c).await;
        assert_eq!(v["status"], "needs_owner_approval", "{v}");
        assert_eq!(v["sends"], "ACME_API_KEY to https://api.acme.test");
        assert!(seen.0.lock().unwrap().is_empty(), "nothing may be sent before the owner agrees");
        assert!(last_tests(h.path()).get("acme").is_none(), "waiting for the owner is not a test result");

        c.approved_sends = "ACME_API_KEY to https://api.acme.test".into();
        assert_eq!(run(&c).await["ok"], true);
        assert_eq!(seen.0.lock().unwrap().len(), 1);
        for (key, url) in [("OTHER_KEY", "https://api.acme.test/me"), ("ACME_API_KEY", "https://api.acme.test.evil.example/me"),
                           ("ACME_API_KEY", "http://api.acme.test/me"), ("ACME_API_KEY", "https://api.acme.test:8443/me")] {
            let mut changed = declared(key, url);
            changed.approved_sends = c.approved_sends.clone();
            assert_eq!(run(&changed).await["status"], "needs_owner_approval", "{key} {url}");
        }
        assert_eq!(seen.0.lock().unwrap().len(), 1, "a changed row sent its key");
        // Connect opens the sign-in site in the owner's browser, so it is named
        // and a changed one ends the agreement.
        let mut signs_in = Def::from(&c);
        signs_in.authorize_url = "https://login.acme.test/authorize?x=1".into();
        assert_eq!(signs_in.sends(), "ACME_API_KEY to https://api.acme.test, and open https://login.acme.test to sign in");
        assert!(!signs_in.may_send());
    }

    #[test]
    fn a_declared_connector_cannot_claim_a_key_that_is_not_its_own() {
        let h = home();
        std::fs::write(h.path().join("server.env"), "SOMETHING_ELSE=v\n").unwrap();
        save_custom(h.path(), &[declared("ACME_API_KEY", "")]).unwrap();
        let of = |k: &str| key_name_owner(h.path(), "mine", k);
        assert!(of("ACME_API_KEY").unwrap().contains("acme"));
        assert!(of("GRANOLA_API_KEY").unwrap().contains("granola"));
        assert!(of("SOMETHING_ELSE").unwrap().contains("server.env"));
        assert_eq!(of("MINE_API_KEY"), None);
        for k in ["AMUX_ANYTHING", "CC_TAGS", "PATH", "LD_PRELOAD", "DYLD_INSERT_LIBRARIES"] {
            assert!(reserved_env_name(k), "{k}");
            assert!(Def::from(&declared(k, "")).env_keys.is_empty(), "a stored row must not write {k}");
        }
    }

    #[test]
    fn only_a_proven_owner_decides_where_a_key_goes() {
        use crate::api::human_proof::{check_with, Mode, Verdict, OWNER_PROOF_HEADER};
        let mut worker = HeaderMap::new();
        worker.insert(OWNER_PROOF_HEADER, "1".parse().unwrap());
        worker.insert("x-amux-session", "w".parse().unwrap());
        assert!(!owner_request(&worker, "t"), "a worker is never the owner here");
        let mut member = crate::api::org::test_member_headers("a@x.io", false);
        member.insert("x-amux-session", "member:a@x.io".parse().unwrap());
        assert!(owner_request(&member, "t"), "a member with the whole server");
        member.insert(crate::api::org::MEMBER_SCOPE_LEVEL_HEADER, "group".parse().unwrap());
        member.insert(crate::api::org::MEMBER_SCOPE_NAME_HEADER, "alpha".parse().unwrap());
        assert!(!owner_request(&member, "t"), "a member of one group");
        assert_eq!(check_with(&HeaderMap::new(), "t", Mode::Enforce, true), Verdict::Refused, "no proof is not the owner");
    }

    #[test]
    fn a_page_sends_a_connectors_key_only_to_that_connectors_site() {
        let h = home();
        let mut c = declared("ACME_API_KEY", "https://api.acme.test/me");
        save_custom(h.path(), std::slice::from_ref(&c)).unwrap();
        assert!(key_may_go_to(h.path(), "acme", "https://api.acme.test/x").is_err(), "not agreed yet");
        c.approved_sends = Def::from(&c).sends();
        save_custom(h.path(), &[c]).unwrap();
        for (id, url, ok) in [("acme", "https://api.acme.test/other", true), ("acme", "https://acme.test/", false),
                              ("acme", "http://api.acme.test/", false), ("granola", "https://public-api.granola.ai/v1/x", true),
                              ("granola", "https://granola.ai.evil.example/", false), ("slack", "https://slack.com/api/x", true),
                              ("slack", "https://notslack.com/api/x", false)] {
            assert_eq!(key_may_go_to(h.path(), id, url).is_ok(), ok, "{id} {url}");
        }
    }

    /// The store holds NAMES ONLY. If a credential value ever reaches it, this
    /// file becomes a secret store sitting unencrypted next to the token dir,
    /// which is the one thing the design forbids.
    #[test]
    fn the_definition_store_never_contains_a_credential_value() {
        let h = home();
        save_custom(
            h.path(),
            &[CustomProvider {
                id: "acme".into(),
                label: "Acme".into(),
                category: String::new(),
                kind: "api_key".into(),
                key_env: "ACME_API_KEY".into(),
                client_id_env: String::new(),
                client_secret_env: String::new(),
                authorize_url: String::new(),
                token_url: String::new(),
                scopes: String::new(),
                setup_note: String::new(),
                docs: String::new(),
                test_url: String::new(),
                approved_sends: String::new(),
            }],
        )
        .unwrap();
        let raw = std::fs::read_to_string(custom_store_path(h.path())).unwrap();
        assert!(raw.contains("ACME_API_KEY"), "the NAME is stored: {raw}");
        // Assert the SHAPE, not a substring. My first version grepped for
        // "secret" and failed on the field NAME `client_secret_env`, which is
        // exactly the name-vs-value confusion this cell exists to police.
        //
        // Every key in the serialised form must be one of the known name-only
        // fields. A new field carrying a VALUE would have to be added here
        // deliberately, which is the review moment.
        const NAME_ONLY_FIELDS: &[&str] = &[
            "id",
            "label",
            "category",
            "kind",
            "key_env",
            "client_id_env",
            "client_secret_env",
            "authorize_url",
            "token_url",
            "scopes",
            "setup_note",
            "docs",
            "test_url",
            "approved_sends",
        ];
        let rows: Vec<serde_json::Map<String, Value>> = serde_json::from_str(&raw).unwrap();
        for row in &rows {
            for k in row.keys() {
                assert!(
                    NAME_ONLY_FIELDS.contains(&k.as_str()),
                    "unknown field '{k}' in the definition store — if it carries a credential \
                     VALUE it belongs in server.env, not here"
                );
            }
        }
        // And the *_env fields hold NAMES: an env var name, never something that
        // looks like a pasted secret.
        for row in &rows {
            for (k, v) in row.iter() {
                if k.ends_with("_env") {
                    let val = v.as_str().unwrap_or_default();
                    assert!(
                        val.is_empty() || valid_env_name(val),
                        "{k} must hold an env var NAME, got '{val}'"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // ---- consolidation (MSG-165372, docs/design/connectors-consolidation.md) ----

    /// Every connector names the feature that uses it, so Connectors can link
    /// to the feature and the feature back to its card.
    #[test]
    fn every_registry_row_names_a_feature_that_uses_it() {
        let missing: Vec<&str> = super::REGISTRY.iter().filter(|p| super::used_by(p.id).is_empty()).map(|p| p.id).collect();
        assert!(missing.is_empty(), "connectors with no used_by: {missing:?}");
        assert_eq!(super::used_by("phone"), &[("Calls", "calls")]);
        assert_eq!(super::used_by("google-youtube"), &[("Social", "social")]);
        assert!(super::used_by("google-gmail").contains(&("Email", "email")));
    }

    /// Every Social platform posts through a connector the registry knows.
    #[test]
    fn every_social_platform_maps_to_a_registry_row() {
        for platform in ["youtube", "devto", "instagram", "tiktok", "threads", "x", "linkedin"] {
            let id = super::connector_for_platform(platform);
            assert!(super::provider(id).is_some(), "{platform} maps to {id}, which is not in the registry");
        }
        assert_eq!(super::connector_for_platform("youtube"), "google-youtube");
    }

    /// The owner's WhatsApp link is a registry row, separate from the bot.
    #[test]
    fn the_owners_whatsapp_link_is_a_device_row() {
        let p = super::provider("whatsapp-native").expect("whatsapp-native in the registry");
        assert!(matches!(p.auth, super::Auth::Device { .. }));
        let home = tempfile::tempdir().unwrap();
        let (st, d) = super::device_status("whatsapp-native", home.path(), &serde_json::json!({"logged_in": true, "pair_code": "ABCD1234"}));
        assert_eq!(st, "connected");
        assert!(d.get("pair_code").is_none(), "the pairing code never leaves /api/whatsapp/status");
        let (st, _) = super::device_status("whatsapp-native", home.path(), &serde_json::json!({"logged_in": false, "linked_on_disk": true}));
        assert_eq!(st, "needs_auth");
    }

    /// TikTok and Threads post through the browser: the browser leg reports
    /// the profile's login, and an unreadable jar is unmeasured, not signed out.
    #[test]
    fn the_browser_leg_reports_a_login_and_says_when_it_could_not_measure() {
        use crate::integrations::browser_logins::{JarSummary, SiteLogin};
        assert_eq!(super::browser_site("tiktok"), Some("tiktok.com"));
        assert_eq!(super::browser_site("threads"), Some("threads.com"));
        assert_eq!(super::browser_site("instagram"), None);
        let jar = JarSummary {
            logins: vec![SiteLogin { site: "tiktok.com".into(), expires_at: None, days_left: Some(30.0), login_cookies: 2 }],
            ..Default::default()
        };
        let b = super::browser_leg("tiktok.com", "ethan", Some(&jar));
        assert_eq!(b["signed_in"], serde_json::json!(true));
        assert_eq!(b["measured"], serde_json::json!(true));
        assert_eq!(b["login_cookies"], serde_json::json!(2));
        let b = super::browser_leg("threads.com", "ethan", Some(&jar));
        assert_eq!(b["signed_in"], serde_json::json!(false));
        assert_eq!(b["measured"], serde_json::json!(true));
        let b = super::browser_leg("tiktok.com", "ethan", None);
        assert_eq!(b["measured"], serde_json::json!(false));
        assert!(b["signed_in"].is_null(), "an unread jar must not read as signed out");
    }

    /// While the publisher profile is open its cookie file lacks the logins:
    /// the leg is the last closed reading, marked, or unmeasured, never "signed out".
    #[test]
    fn an_open_profile_reports_its_last_closed_reading_or_unmeasured() {
        use serde_json::json;
        let b = super::leg_while_open("tiktok.com", "ethan", None);
        assert_eq!(b["measured"], json!(false));
        assert!(b["signed_in"].is_null());
        let last = json!({"profile": "ethan", "site": "tiktok.com", "measured": true, "signed_in": true});
        let b = super::leg_while_open("tiktok.com", "ethan", Some((1.0, last)));
        assert_eq!(b["signed_in"], json!(true));
        assert_eq!(b["from_last_reading"], json!(true));
        assert_eq!(b["measured_at"], json!(1.0));
        // Through the wrapper: a closed reading is remembered for the open one.
        use crate::integrations::browser_logins::{JarSummary, SiteLogin};
        let jar = JarSummary { logins: vec![SiteLogin { site: "leg-test.example".into(), expires_at: None, days_left: None, login_cookies: 1 }], ..Default::default() };
        assert_eq!(super::browser_leg_now("leg-test.example", "p-test", false, Some(&jar))["signed_in"], json!(true));
        let open = super::browser_leg_now("leg-test.example", "p-test", true, None);
        assert_eq!(open["signed_in"], json!(true));
        assert_eq!(open["from_last_reading"], json!(true));
    }

    /// A named account's key is labelled as a named account, never as the
    /// Google client file; a browser login is named as the browser profile.
    #[test]
    fn the_credential_source_names_the_store_it_came_from() {
        use serde_json::json;
        let named = vec!["mixpeek".to_string()];
        assert_eq!(super::cred_source_label("Social", true, false, &named, None), json!("server.env, named account mixpeek"));
        assert_eq!(super::cred_source_label("Social", true, true, &[], None), json!("server.env"));
        assert_eq!(super::cred_source_label("Google", true, false, &[], None), json!("gmail-oauth-client.json (reused)"));
        assert_eq!(super::cred_source_label("Social", true, false, &[], None), json!("process environment"));
        let b = json!({"profile": "ethan", "site": "tiktok.com", "signed_in": true});
        assert_eq!(super::cred_source_label("Social", false, false, &[], Some(&b)), json!("amux browser profile `ethan` (login for tiktok.com)"));
        let b = json!({"profile": "ethan", "site": "tiktok.com", "signed_in": false});
        assert!(super::cred_source_label("Social", false, false, &[], Some(&b)).is_null());
        // A device row (Apple Health, the owner's WhatsApp) names no store.
        assert!(super::cred_source_label_keys("Chat", true, true, true, &[], None).is_null());
    }

    /// 2026-12-10: an OAuth grant for @mixpeek stored X_ACCESS_TOKEN_MIXPEEK and the
    /// connector read only X_ACCESS_TOKEN. A named account counts; a sibling key does not.
    #[test]
    fn a_named_accounts_own_key_counts_and_a_lookalike_key_does_not() {
        let mut env = std::collections::BTreeMap::new();
        env.insert("X_ACCESS_TOKEN_MIXPEEK".to_string(), "t".to_string());
        env.insert("X_ACCESS_TOKEN_SECRET".to_string(), "s".to_string());
        env.insert("X_ACCESS_TOKEN_EMPTY".to_string(), " ".to_string());
        env.insert("X_ACCESS_TOKEN_lower".to_string(), "t".to_string());
        assert_eq!(super::named_accounts(&env, "X_ACCESS_TOKEN"), vec!["mixpeek".to_string()]);
        assert!(super::named_accounts(&env, "LINKEDIN_ACCESS_TOKEN").is_empty());
    }

    /// Connector e2e, 2026-10-08: Gmail listed "connected" while its own test
    /// failed. A failed real test turns the status into "error" with its words;
    /// a passing test, or a "needs_*" answer that tried nothing, does not.
    #[test]
    fn a_failed_live_test_overrides_connected() {
        let failed = json!({"ok": false, "status": "needs_auth", "detail": "unauthorized_client"});
        let (st, detail) = status_after_test("connected", Some(&failed));
        assert_eq!(st, "error");
        assert!(detail.unwrap().contains("unauthorized_client"));
        assert_eq!(
            status_after_test(
                "connected",
                Some(&json!({"ok": true, "status": "connected"}))
            )
            .0,
            "connected"
        );
        assert_eq!(status_after_test("connected", None).0, "connected");
        assert_eq!(
            status_after_test(
                "connected",
                Some(&json!({"ok": false, "status": "needs_credentials"}))
            )
            .0,
            "connected",
            "a test that could not run is not a failed test"
        );
        // SCHED-646, 2026-10-29: dev.to has a key and no test endpoint, and its
        // "untested" answer listed it as "last live test failed: " (empty).
        assert_eq!(
            status_after_test(
                "connected",
                Some(&json!({"ok": false, "status": "untested", "measured": false}))
            ),
            ("connected".to_string(), None),
            "a connector with no test endpoint tried nothing, so nothing failed"
        );
        assert_eq!(
            status_after_test("needs_auth", Some(&failed)).0,
            "needs_auth",
            "a worse computed status stands"
        );
        let home = tempfile::tempdir().unwrap();
        record_test(home.path(), "google-gmail", &failed);
        assert_eq!(last_tests(home.path())["google-gmail"]["ok"], false);
    }

    #[test]
    fn a_google_rows_source_names_the_sign_in_over_the_service_account() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("server.env"),
            "GOOGLE_SA_KEY_FILE=/tmp/k.json\nGOOGLE_SA_SUBJECT=hello@amux.io\n").unwrap();
        assert_eq!(google_cred_source(home.path(), "Google"),
            Some(json!("service account (domain-wide delegation)")));
        let dir = home.path().join("connectors").join("google");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello@amux.io.json"), "{}").unwrap();
        assert_eq!(google_cred_source(home.path(), "Google"),
            Some(json!("Google sign-in (hello@amux.io)")),
            "the grant answers mints first, so the row names it");
        assert_eq!(google_cred_source(home.path(), "Chat"), None);
    }

    /// 2026-11-08: hello@amux.io was connected and working, and Gmail still
    /// listed "error" from a service-account test recorded a week before the
    /// grant. A grant drops failed receipts for the family it covers, and only
    /// those: another family's failure and a passing receipt stay.
    #[test]
    fn a_new_grant_supersedes_failed_tests_recorded_before_it() {
        let home = tempfile::tempdir().unwrap();
        let failed = json!({"ok": false, "status": "needs_auth",
            "detail": "service-account delegation failed"});
        record_test(home.path(), "google-gmail", &failed);
        record_test(home.path(), "google-calendar", &failed);
        record_test(home.path(), "google-drive", &json!({"ok": true, "status": "connected"}));
        record_test(home.path(), "slack", &failed);
        supersede_tests_after_grant(home.path(), "google", "hello@amux.io");
        let after = last_tests(home.path());
        assert!(!after.contains_key("google-gmail"), "gmail's stale failure must go: {after:?}");
        assert!(!after.contains_key("google-calendar"), "the grant covers the whole family");
        assert_eq!(after["google-drive"]["ok"], true, "a passing receipt is kept");
        assert_eq!(after["slack"]["ok"], false, "another family's failure is not this grant's to clear");
        assert_eq!(
            status_after_test("connected", after.get("google-gmail")),
            ("connected".to_string(), None),
            "the list now shows the computed status"
        );
    }

    /// AMUX-3738: a delegation REFUSAL is 403 + needs_auth, a real fault stays
    /// 502.
    ///
    /// The filed card was `POST /api/connectors/{id}/token -> HTTP 502` with a
    /// body saying "unauthorized_client ... a Workspace super-admin must
    /// authorize this connector's scopes". Google worked correctly and said no.
    /// Nothing in amux was broken, and 502 sent a reader here instead of to the
    /// Admin console.
    ///
    /// The sibling path already knew: `connector_test` returns
    /// `status: "needs_auth"` for the IDENTICAL failure while the token path
    /// said `status: "error"` at 502. Two verdicts about one fact, and the
    /// wrong one was the one that files autofix cards.
    ///
    /// The refusal set is RFC 6749 section 5.2 — a closed set, which is what
    /// makes this a safe match rather than a phrase guess.
    #[test]
    fn a_delegation_refusal_is_not_a_gateway_fault() {
        // Exactly the shape mint_token relays: "{err}: {desc}".
        for e in [
            "unauthorized_client: Client is unauthorized to retrieve access tokens",
            "invalid_client: The OAuth client was not found.",
            "invalid_grant: Invalid grant: account not found",
            "access_denied: ",
            "invalid_scope: bad scope",
        ] {
            assert!(
                delegation_refusal(e),
                "Google refusing us is not amux failing: {e}"
            );
        }

        // CONTROLS: every OTHER mint_token failure is a genuine fault and must
        // KEEP 502. Without these the classifier could return true always, the
        // assertions above would pass, and a real outage would hide behind a
        // needs_auth label — which is the expensive direction here, because
        // nobody investigates a permissions notice.
        for e in [
            "GOOGLE_SA_KEY_FILE / GOOGLE_SA_SUBJECT not set",
            "read SA key file: No such file or directory (os error 2)",
            "parse SA key JSON: expected value at line 1",
            "SA private key is not valid RSA PEM: bad base64",
            "sign JWT: InvalidKeyFormat",
            "http client: builder error",
            "token exchange request: connection refused",
            "token exchange body: expected value",
            "token exchange returned no access_token",
        ] {
            assert!(!delegation_refusal(e), "a real fault must keep 502: {e}");
        }

        // A refusal-looking word INSIDE a description must not flip a fault.
        // The code is the FIRST field; matching anywhere would make
        // "token exchange body: unauthorized_client" a refusal when the body
        // failed to parse.
        assert!(
            !delegation_refusal("token exchange body: unauthorized_client somewhere"),
            "only the leading OAuth code counts, not the description text"
        );
    }

    use super::*;

    /// APM-2: a lane never mentioned in ANY layer must stay unrestricted —
    /// shipping this check cannot retroactively lock out every worker that
    /// was minting tokens before entitlement existed at all.
    #[test]
    fn entitlement_is_unrestricted_when_the_connector_is_never_scoped() {
        let effective = Map::new();
        assert_eq!(
            connector_entitlement_decision(&effective, "w1", "gmail", None),
            Ok(None)
        );
    }

    /// A layer that names the connector but never sets `enabled: true` is
    /// the explicit off switch — fail closed, not fail open, once someone
    /// has said anything about this connector for this lane.
    #[test]
    fn entitlement_fails_closed_when_disabled_or_unset() {
        let effective: Map<String, Value> = json!({"gmail": {"account": "owner@mixpeek.com"}})
            .as_object()
            .unwrap()
            .clone();
        let denial = connector_entitlement_decision(&effective, "w1", "gmail", None)
            .expect_err("no `enabled: true` must deny");
        assert_eq!(denial["blocked"], "connector_scope");
        assert_eq!(denial["connector"], "gmail");
    }

    /// A worker scoped to one account cannot mint a DIFFERENT account's
    /// token by asking for it explicitly — the actual gap this closes.
    #[test]
    fn entitlement_pins_the_scoped_account() {
        let effective: Map<String, Value> = json!({
            "gmail": {"enabled": true, "account": "owner@mixpeek.com"}
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            connector_entitlement_decision(&effective, "w1", "gmail", None),
            Ok(Some("owner@mixpeek.com".to_string())),
            "no explicit request: the scoped account is handed back as the default"
        );
        assert_eq!(
            connector_entitlement_decision(&effective, "w1", "gmail", Some("owner@mixpeek.com")),
            Ok(Some("owner@mixpeek.com".to_string())),
            "matching request: allowed"
        );
        let denial = connector_entitlement_decision(
            &effective,
            "w1",
            "gmail",
            Some("someone-else@mixpeek.com"),
        )
        .expect_err("a DIFFERENT explicit account must be denied");
        assert_eq!(denial["blocked"], "connector_scope");
        assert_eq!(denial["requested"], "someone-else@mixpeek.com");
        assert_eq!(denial["allowed"], "owner@mixpeek.com");
    }

    /// Entitled but with no `account` field pinned (e.g. a bot-scoped Slack
    /// connector) means any account name in the request passes through —
    /// there is nothing to pin against, so this must not falsely deny.
    #[test]
    fn entitlement_with_no_pinned_account_allows_any_requested_account() {
        let effective: Map<String, Value> = json!({"slack": {"enabled": true}})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            connector_entitlement_decision(&effective, "w1", "slack", Some("T999")),
            Ok(None)
        );
    }

    #[test]
    fn registry_ids_are_unique_and_have_env_keys() {
        let mut seen = std::collections::HashSet::new();
        for p in REGISTRY {
            assert!(seen.insert(p.id), "duplicate connector id {}", p.id);
            // A device connector (Apple Health) stores nothing on the server:
            // the phone pushes. Every other connector names its credentials.
            if matches!(p.auth, Auth::Device { .. }) {
                assert!(env_keys(p).is_empty(), "{} is a device connector and stores no credential", p.id);
                continue;
            }
            assert!(!env_keys(p).is_empty(), "{} declares no env keys", p.id);
        }
    }

    #[test]
    fn mattermost_declares_login_password_and_a_configurable_server_url() {
        // No hardcoded host (self-hosted, unlike Slack/Google) and 3 fields,
        // not 1 (ApiKey) or 2 (OAuth2) — base_url is not optional, since
        // without it there is nowhere to send the login POST.
        let mm = REGISTRY
            .iter()
            .find(|p| p.id == "mattermost")
            .expect("mattermost not registered");
        assert!(
            mm.test_url.is_empty(),
            "test_url should be built from the stored grant, not a fixed host"
        );
        match mm.auth {
            Auth::LoginPassword {
                username_env,
                password_env,
                base_url_env,
            } => {
                assert_eq!(base_url_env, "MATTERMOST_URL");
                assert_eq!(username_env, "MATTERMOST_LOGIN");
                assert_eq!(password_env, "MATTERMOST_PASSWORD");
            }
            _ => panic!("mattermost should be Auth::LoginPassword"),
        }
        assert_eq!(
            env_keys(mm),
            vec!["MATTERMOST_URL", "MATTERMOST_LOGIN", "MATTERMOST_PASSWORD"]
        );
    }

    #[test]
    fn oauth_providers_expose_a_canonical_port_redirect() {
        // The redirect must follow canonical_port, never a hardcoded 8822 (the
        // exact bug that dead-ended the Gmail flow). Assert the port matches.
        let want = format!(":{}", canonical_port());
        for p in REGISTRY {
            if let Auth::OAuth2 { callback_path, .. } = p.auth {
                let uri = format!("{}{}", origin(), callback_path);
                assert!(
                    uri.contains(&want),
                    "{} redirect {} lost canonical port",
                    p.id,
                    uri
                );
                assert!(
                    !uri.contains(":8822") || want == ":8822",
                    "{} pins retired 8822",
                    p.id
                );
            }
        }
    }

    #[test]
    fn impersonation_subject_prefers_the_gateway_header_and_ignores_blank() {
        // Cloud path: the gateway-injected user is impersonated verbatim, so a
        // minted token is bound to the requester, not the whole domain.
        // An empty home, so the fall-through arm resolves against THIS home's
        // (absent) server.env rather than whatever the box running the suite
        // has exported (AF-529).
        let home = tempfile::tempdir().unwrap();
        let mut h = HeaderMap::new();
        h.insert("x-amux-user-email", "alice@mixpeek.com".parse().unwrap());
        assert_eq!(
            impersonation_subject(&h, home.path()).as_deref(),
            Some("alice@mixpeek.com")
        );
        // A blank header must never become the subject — it falls through to the
        // configured subject (or None), never impersonates "   ".
        let mut blank = HeaderMap::new();
        blank.insert("x-amux-user-email", "   ".parse().unwrap());
        assert_ne!(
            impersonation_subject(&blank, home.path()).as_deref(),
            Some("   ")
        );
    }

    #[test]
    fn drive_connector_grants_drive_and_docs_so_a_minted_token_can_edit_a_doc() {
        // A Drive token that could not touch the Docs API would repeat the exact
        // "connected but useless" gap this endpoint exists to close: creating a
        // Doc is the common follow-on and needs the documents scope.
        let drive = REGISTRY.iter().find(|p| p.id == "google-drive").unwrap();
        match drive.auth {
            Auth::OAuth2 { scopes, .. } => {
                assert!(scopes.contains("auth/drive"), "drive scope missing");
                assert!(
                    scopes.contains("auth/documents"),
                    "docs scope missing — a minted Drive token could not edit a Doc"
                );
            }
            _ => panic!("google-drive should be OAuth2"),
        }
    }

    #[test]
    fn google_connectors_share_one_oauth_client() {
        // The design's premise: one client, many APIs. If these ever diverge,
        // the setup checklist (one redirect, one consent) silently breaks.
        let google: Vec<_> = REGISTRY.iter().filter(|p| p.category == "Google").collect();
        assert!(google.len() >= 4);
        for p in &google {
            if let Auth::OAuth2 {
                client_id_env,
                callback_path,
                ..
            } = p.auth
            {
                assert_eq!(
                    client_id_env, "GOOGLE_OAUTH_CLIENT_ID",
                    "{} uses a different client",
                    p.id
                );
                assert_eq!(callback_path, "/api/connectors/google/callback");
            }
        }
    }

    // ---- OAuth broker tests: mocked transport + temp homes only. ----------
    // Placeholder strings, never real credentials; every token write lands in
    // a tempdir.

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    type RecordedCall = (String, String, Option<String>, Option<Value>);

    struct MockHttp {
        calls: Mutex<Vec<RecordedCall>>,
        script: Mutex<Vec<(String, String, u16, Value)>>,
        // (url_substring, header_name, header_value) — scripted for
        // `post_json_with_header` only (Mattermost login), kept separate from
        // `script` above rather than widening its tuple, so every existing
        // `MockHttp::new(vec![("GET", ...), ...])` call site keeps compiling
        // unchanged. Pushed via `with_header` AFTER construction (the Mutex
        // gives interior mutability through the `Arc<Self>` `new` returns).
        headers: Mutex<Vec<(String, String, String)>>,
    }

    impl MockHttp {
        fn new(script: Vec<(&str, &str, u16, Value)>) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                script: Mutex::new(
                    script
                        .into_iter()
                        .map(|(m, u, s, v)| (m.into(), u.into(), s, v))
                        .collect(),
                ),
                headers: Mutex::new(Vec::new()),
            })
        }
        /// Scripts a response header for the next `post_json_with_header`
        /// call whose URL contains `url_substring`.
        fn with_header(&self, url_substring: &str, header_name: &str, header_value: &str) {
            self.headers.lock().unwrap().push((
                url_substring.into(),
                header_name.into(),
                header_value.into(),
            ));
        }
        fn answer(
            &self,
            method: &str,
            url: &str,
            bearer: Option<&str>,
            body: Option<&Value>,
        ) -> Result<(u16, Value), String> {
            self.calls.lock().unwrap().push((
                method.into(),
                url.into(),
                bearer.map(String::from),
                body.cloned(),
            ));
            let mut script = self.script.lock().unwrap();
            if let Some(pos) = script
                .iter()
                .position(|(m, sub, _, _)| m == method && url.contains(sub.as_str()))
            {
                let (_, _, status, v) = script.remove(pos);
                return Ok((status, v));
            }
            Err(format!("mock has no answer for {method} {url}"))
        }
        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl HttpTransport for MockHttp {
        async fn get(&self, url: &str, bearer: Option<&str>) -> Result<(u16, Value), String> {
            self.answer("GET", url, bearer, None)
        }
        async fn post_json(
            &self,
            url: &str,
            bearer: Option<&str>,
            body: &Value,
        ) -> Result<(u16, Value), String> {
            self.answer("POST", url, bearer, Some(body))
        }
        async fn post_form(
            &self,
            url: &str,
            form: &[(String, String)],
        ) -> Result<(u16, Value), String> {
            let v = Value::Object(
                form.iter()
                    .map(|(k, val)| (k.clone(), json!(val)))
                    .collect(),
            );
            self.answer("FORM", url, None, Some(&v))
        }
        async fn post_json_with_header(
            &self,
            url: &str,
            body: &Value,
            header_name: &str,
        ) -> Result<(u16, Value, Option<String>), String> {
            let (status, resp_body) = self.answer("POST", url, None, Some(body))?;
            let header = self
                .headers
                .lock()
                .unwrap()
                .iter()
                .find(|(sub, name, _)| url.contains(sub.as_str()) && name == header_name)
                .map(|(_, _, val)| val.clone());
            Ok((status, resp_body, header))
        }
    }

    const ACCT: &str = "hello@amux.io";

    fn home_with_google_client() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("gmail-oauth-client.json"),
            json!({ "installed": {
                "client_id": "PLACEHOLDER_ID.apps.googleusercontent.com",
                "client_secret": "PLACEHOLDER_SECRET",
            }})
            .to_string(),
        )
        .unwrap();
        dir
    }

    fn app_with(http: Arc<MockHttp>, home: &std::path::Path) -> (axum::Router, tempfile::TempDir) {
        let ctx = Arc::new(ConnectorsCtx {
            http,
            home: home.to_path_buf(),
        });
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("c.db")).unwrap();
        let state = AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let router = Router::new()
            .merge(routes_with(ctx.clone()))
            .merge(callback_routes_with(ctx))
            .with_state(state);
        (router, dir)
    }

    async fn send(app: &axum::Router, method: &str, path: &str) -> (StatusCode, String) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn send_json(app: &axum::Router, method: &str, path: &str) -> (StatusCode, Value) {
        let (st, body) = send(app, method, path).await;
        (
            st,
            serde_json::from_str(&body).unwrap_or(Value::String(body)),
        )
    }

    fn qparam<'a>(url: &'a str, key: &str) -> Option<&'a str> {
        url.split(['?', '&'])
            .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
    }

    #[tokio::test]
    async fn google_auth_carries_union_scopes_pkce_and_pending_state() {
        let home = home_with_google_client();
        // The registration probe hits the REAL authorize URL: first grant sees
        // Google's mismatch page, second sees the consent page — the response
        // must discriminate (AMUX-3427: token-presence as evidence lied).
        let (app, _d) = app_with(
            MockHttp::new(vec![
                (
                    "GET",
                    "accounts.google.com/o/oauth2/auth",
                    200,
                    json!("<html>Error 400: redirect_uri_mismatch</html>"),
                ),
                (
                    "GET",
                    "accounts.google.com/o/oauth2/auth",
                    200,
                    json!("<html>Sign in with Google</html>"),
                ),
            ]),
            home.path(),
        );

        // Family alias, account required.
        let (st, v) = send_json(&app, "POST", "/api/connectors/google/auth").await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        let (st, v) = send_json(
            &app,
            "POST",
            "/api/connectors/google/auth?account=hello%40amux.io",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let url = v["authorize_url"].as_str().unwrap();

        // ONE grant covers the family: gmail + calendar + drive/docs scopes in
        // one consent — this is the "authorize once per account" property.
        let scope = qparam(url, "scope").unwrap();
        for want in [
            "gmail.send",
            "gmail.modify",
            "auth%2Fcalendar",
            "auth%2Fdrive",
            "auth%2Fdocuments",
            "userinfo.email",
        ] {
            assert!(scope.contains(want), "union scope missing {want}: {scope}");
        }
        // Admin scopes stay out of the default union (they fail on consumer
        // accounts); google-admin starts its own wider grant.
        assert!(!scope.contains("admin.directory"), "{scope}");
        assert_eq!(qparam(url, "access_type"), Some("offline"));
        assert_eq!(qparam(url, "code_challenge_method"), Some("S256"));
        assert_eq!(qparam(url, "login_hint"), Some(urlencode(ACCT).as_str()));
        assert_eq!(qparam(url, "prompt"), Some("consent%20select_account"),
            "the account chooser, so a second signed-in Workspace account does not 400 (AF-1691)");
        // The redirect URI is the GMAIL one — the only URI already registered
        // on the shared client. Issuing /api/connectors/google/callback here
        // is the regression that dead-ended the first live Reconnect at
        // Google's own `Error 400: redirect_uri_mismatch` wall (AMUX-3427).
        assert!(
            v["redirect_uri"]
                .as_str()
                .unwrap()
                .ends_with("/api/gmail/callback"),
            "google grant must reuse the registered gmail redirect URI: {}",
            v["redirect_uri"]
        );
        // The probe saw Google's mismatch page: the response must say so AND
        // name the one fix, instead of letting the grant dead-end silently at
        // a wall amux cannot observe.
        assert_eq!(v["redirect_uri_registered"], json!(false));
        assert!(
            v["fix_if_unregistered"]
                .as_str()
                .unwrap()
                .contains("console.cloud.google.com"),
            "{v}"
        );

        // Pending state persisted (family + verifier), challenge derived S256.
        let state = qparam(url, "state").unwrap();
        let pending: Value = serde_json::from_str(
            &crate::integrations::secure_store::read_string(home.path().join("connectors").join("pending.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(pending[state]["family"], json!("google"));
        assert_eq!(pending[state]["account"], json!(ACCT));
        let verifier = pending[state]["verifier"].as_str().unwrap();
        let want_challenge = base64url_nopad(&Sha256::digest(verifier.as_bytes()));
        assert_eq!(qparam(url, "code_challenge"), Some(want_challenge.as_str()));

        // A provider id (not the alias) starts the SAME family-wide grant.
        let (st, v2) = send_json(
            &app,
            "POST",
            "/api/connectors/google-drive/auth?account=hello%40amux.io",
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v2["family"], json!("google"));
        // Second probe rendered the consent page: registered, no fix needed.
        assert_eq!(v2["redirect_uri_registered"], json!(true));
        assert_eq!(v2["fix_if_unregistered"], Value::Null);
    }

    const BRAND: &str = "mixpeek@youtube.brand";
    const OWNER: &str = "owner@example.com";
    const OWNER_SENTINEL: &str = r#"{"token":"OWNER_SENTINEL","scopes":"https://www.googleapis.com/auth/gmail.send"}"#;

    /// The owner's real grant and its Gmail copy, as they sit before a brand
    /// channel is connected.
    fn seed_owner_grant(home: &std::path::Path) {
        for dir in ["connectors/google", "gmail-tokens"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
            std::fs::write(home.join(dir).join(format!("{OWNER}.json")), OWNER_SENTINEL).unwrap();
        }
    }

    fn owner_grant_untouched(home: &std::path::Path) -> bool {
        ["connectors/google", "gmail-tokens"].iter().all(|dir| {
            std::fs::read_to_string(home.join(dir).join(format!("{OWNER}.json"))).unwrap() == OWNER_SENTINEL
        })
    }

    /// Start a brand grant and land its callback against `script`.
    async fn brand_callback(home: &std::path::Path, script: Vec<(&str, &str, u16, Value)>) -> (StatusCode, String, Arc<MockHttp>) {
        let mut all = vec![(
            "FORM",
            "oauth2.googleapis.com/token",
            200,
            json!({ "access_token": "PLACEHOLDER_AT", "refresh_token": "PLACEHOLDER_RT", "expires_in": 3599,
                     "scope": "https://www.googleapis.com/auth/youtube.upload https://www.googleapis.com/auth/youtube.readonly" }),
        )];
        all.extend(script);
        let http = MockHttp::new(all);
        let (app, _d) = app_with(http.clone(), home);
        let (st, v) = send_json(
            &app,
            "POST",
            "/api/connectors/google-youtube/auth?account=mixpeek%40youtube.brand&login=owner%40example.com",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let state = qparam(v["authorize_url"].as_str().unwrap(), "state").unwrap().to_string();
        let (st, page) = send(&app, "GET", &format!("/api/connectors/google/callback?code=c&state={state}")).await;
        (st, page, http)
    }

    /// Owner, 2026-12-16: Slack through amux as HIMSELF. The sign-in asks for
    /// user scopes, and the token stored is his user token, not the bot's.
    #[tokio::test]
    async fn a_slack_sign_in_asks_for_user_scopes_and_keeps_the_persons_token() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("server.env"), "SLACK_CLIENT_ID=cid\nSLACK_CLIENT_SECRET=csecret\n").unwrap();
        let http = MockHttp::new(vec![(
            "FORM",
            "slack.com/api/oauth.v2.access",
            200,
            json!({"ok": true, "access_token": "xoxb-bot", "scope": "chat:write", "team": {"name": "Mixpeek"},
                   "authed_user": {"id": "U1", "access_token": "xoxp-person", "scope": "chat:write,channels:history"}}),
        )]);
        let (app, _d) = app_with(http, home.path());
        let (st, v) = send_json(&app, "POST", "/api/connectors/slack/auth").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let url = v["authorize_url"].as_str().unwrap();
        let user = qparam(url, "user_scope").expect("user scopes asked for");
        for scope in ["chat%3Awrite", "channels%3Ahistory", "groups%3Ahistory", "search%3Aread"] {
            assert!(user.contains(scope), "{scope} missing from {user}");
        }
        let state = qparam(url, "state").unwrap().to_string();
        let (st, page) = send(&app, "GET", &format!("/api/connectors/slack/callback?code=c&state={state}")).await;
        assert!(st.is_success(), "{st} {page}");
        let path = oauth_store::family_path(home.path(), "slack", "Mixpeek").unwrap();
        let stored: Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(&path).unwrap()).unwrap();
        assert_eq!(stored["token"], "xoxp-person", "the person's token, so a worker acts as them");
        assert_eq!(stored["scopes"], "chat:write,channels:history");
    }

    #[tokio::test]
    async fn a_brand_grant_asks_for_youtube_only_and_hints_the_owner_login() {
        let home = home_with_google_client();
        let (app, _d) = app_with(MockHttp::new(vec![]), home.path());
        let (st, v) = send_json(
            &app,
            "POST",
            "/api/connectors/google-youtube/auth?account=mixpeek%40youtube.brand&login=owner%40example.com",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let url = v["authorize_url"].as_str().unwrap();
        let want_scope = urlencode(
            "https://www.googleapis.com/auth/youtube.upload \
             https://www.googleapis.com/auth/youtube.readonly \
             https://www.googleapis.com/auth/yt-analytics.readonly",
        );
        assert_eq!(qparam(url, "scope"), Some(want_scope.as_str()), "YouTube's scopes and nothing else: {url}");
        assert_eq!(qparam(url, "login_hint"), Some(urlencode(OWNER).as_str()));
        assert!(!url.contains("youtube.brand"), "the channel name is not a Google login: {url}");
        assert_eq!(qparam(url, "include_granted_scopes"), None, "{url}");
        assert_eq!(qparam(url, "prompt"), Some("consent%20select_account"), "the chooser lists brand accounts");
        assert_eq!(qparam(url, "access_type"), Some("offline"));
        assert_eq!(qparam(url, "code_challenge_method"), Some("S256"));
        assert_eq!(v["account"], json!(BRAND));
        assert_eq!(v["scopes"].as_str().unwrap().split_whitespace().count(), 3, "{v}");

        // No login: no hint at all, never the channel name.
        let (_, v) = send_json(&app, "POST", "/api/connectors/google-youtube/auth?account=mixpeek%40youtube.brand").await;
        let url = v["authorize_url"].as_str().unwrap();
        assert_eq!(qparam(url, "login_hint"), None, "{url}");
        assert!(!url.contains("youtube.brand"), "{url}");

        // The family alias (what a reconnect action posts) starts the same grant.
        let (st, v) = send_json(&app, "POST", "/api/connectors/google/auth?account=mixpeek%40youtube.brand").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(qparam(v["authorize_url"].as_str().unwrap(), "scope"), Some(want_scope.as_str()));

        // A mailbox row cannot start one, and the hint must be a real login.
        let (st, v) = send_json(&app, "POST", "/api/connectors/google-gmail/auth?account=mixpeek%40youtube.brand").await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        let (st, v) = send_json(
            &app,
            "POST",
            "/api/connectors/google-youtube/auth?account=mixpeek%40youtube.brand&login=mixpeek%40youtube.brand",
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    }

    #[tokio::test]
    async fn a_brand_callback_stores_the_channel_under_its_own_name_and_leaves_the_owner_alone() {
        let home = home_with_google_client();
        seed_owner_grant(home.path());
        let (st, page, http) = brand_callback(
            home.path(),
            vec![
                ("GET", "youtube/v3/channels", 200, json!({"items": [{"id": "UC_PLACEHOLDER", "snippet": {"title": "Mixpeek"}}]})),
                // No mailbox, and no Gmail scope to read one with.
                ("GET", "gmail/v1/users/me/profile", 403, json!({"error": {"status": "PERMISSION_DENIED"}})),
            ],
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{page}");
        assert!(page.contains("Mixpeek") && page.contains(BRAND), "{page}");

        let stored: Value = crate::integrations::secure_store::read_json(&store_path(home.path(), "google", BRAND)).unwrap();
        assert_eq!(stored["token"], json!("PLACEHOLDER_AT"));
        assert_eq!(stored["refresh_token"], json!("PLACEHOLDER_RT"));
        assert_eq!(stored["youtube_channel_id"], json!("UC_PLACEHOLDER"));
        assert_eq!(stored["youtube_channel_title"], json!("Mixpeek"));
        assert!(stored["expires_at"].as_f64().is_some());

        assert!(owner_grant_untouched(home.path()), "the owning login's grant and Gmail copy must not change");
        assert!(!home.path().join("gmail-tokens").join(format!("{BRAND}.json")).exists(), "a channel is never filed as a mailbox");
        assert!(
            !http.calls().iter().any(|c| c.1.contains("userinfo")),
            "the name comes from the request, never from whoever userinfo says approved"
        );

        // Only the YouTube row sees the channel.
        let youtube = grant_accounts(home.path(), provider("google-youtube").unwrap());
        assert!(youtube.contains(&BRAND.to_string()), "{youtube:?}");
        for id in ["google-gmail", "google-calendar", "google-drive", "google-admin"] {
            let accounts = grant_accounts(home.path(), provider(id).unwrap());
            assert_eq!(accounts, vec![OWNER.to_string()], "{id}");
        }
        assert_eq!(connected_accounts_in(home.path()), vec![OWNER.to_string()]);
        assert!(google_calendar_accounts(home.path()).iter().all(|(a, _)| a != BRAND));
        assert_eq!(google_cred_source(home.path(), "Google"), Some(json!(format!("Google sign-in ({OWNER})"))));
    }

    #[tokio::test]
    async fn a_brand_callback_from_an_account_with_a_mailbox_is_refused_and_writes_nothing() {
        let home = home_with_google_client();
        seed_owner_grant(home.path());
        let (st, page, _) = brand_callback(
            home.path(),
            vec![
                ("GET", "youtube/v3/channels", 200, json!({"items": [{"id": "UC_PERSONAL", "snippet": {"title": "Personal"}}]})),
                ("GET", "gmail/v1/users/me/profile", 200, json!({"emailAddress": OWNER})),
            ],
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{page}");
        assert!(page.contains("personal Google account") && page.contains(OWNER), "{page}");
        assert!(!store_path(home.path(), "google", BRAND).exists());
        assert!(!home.path().join("gmail-tokens").join(format!("{BRAND}.json")).exists());
        assert!(owner_grant_untouched(home.path()));
    }

    #[tokio::test]
    async fn a_brand_callback_with_no_channel_is_refused_and_writes_nothing() {
        let home = home_with_google_client();
        seed_owner_grant(home.path());
        let (st, page, http) = brand_callback(home.path(), vec![("GET", "youtube/v3/channels", 200, json!({"items": []}))]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{page}");
        assert!(page.contains("No YouTube channel on the account you chose"), "{page}");
        assert!(!store_path(home.path(), "google", BRAND).exists());
        assert!(owner_grant_untouched(home.path()));
        assert!(!http.calls().iter().any(|c| c.1.contains("gmail/v1")), "refused before the mailbox is asked");

        // A channel read that fails is not a channel either.
        let home = home_with_google_client();
        let (st, page, _) = brand_callback(home.path(), vec![("GET", "youtube/v3/channels", 403, json!({}))]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{page}");
        assert!(!store_path(home.path(), "google", BRAND).exists());
    }

    #[tokio::test]
    async fn the_rollup_gives_a_brand_channel_one_youtube_leg() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("connectors").join("google");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{BRAND}.json")),
            json!({"token": "PLACEHOLDER_AT", "refresh_token": "PLACEHOLDER_RT", "expires_at": now_ts() + 3000.0,
                   "scopes": "https://www.googleapis.com/auth/youtube.readonly"}).to_string(),
        )
        .unwrap();
        let http: Arc<dyn HttpTransport> = MockHttp::new(vec![("GET", "youtube/v3/channels", 200, json!({"items": [{"id": "UC"}]}))]);
        let v = accounts_rollup(&http, home.path(), true).await;
        let row = v["accounts"].as_array().unwrap().iter().find(|a| a["account"] == BRAND).expect("brand row");
        assert_eq!(row["families"], json!({"google": "ok"}));
        assert_eq!(row["canary"]["youtube"]["status"], json!("ok"), "{row}");
        for leg in ["gmail", "calendar", "drive"] {
            assert!(row["canary"].get(leg).is_none(), "a channel has no {leg} leg: {row}");
        }
    }

    #[tokio::test]
    async fn callback_exchanges_writes_family_store_and_gmail_mirror_once() {
        let home = home_with_google_client();
        let http = MockHttp::new(vec![
            (
                "FORM",
                "oauth2.googleapis.com/token",
                200,
                json!({ "access_token": "PLACEHOLDER_AT", "refresh_token": "PLACEHOLDER_RT",
                         "expires_in": 3599,
                         "scope": "https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/drive" }),
            ),
            // The account is RESOLVED from the grant, not trusted from the hint.
            ("GET", "oauth2/v2/userinfo", 200, json!({ "email": ACCT })),
        ]);
        let (app, _d) = app_with(http.clone(), home.path());

        let (_, v) = send_json(
            &app,
            "POST",
            "/api/connectors/google/auth?account=hint%40other.io",
        )
        .await;
        let state = qparam(v["authorize_url"].as_str().unwrap(), "state")
            .unwrap()
            .to_string();
        // A rollup cached before the grant (no accounts) must not outlive it.
        ROLLUP_CACHE.lock().unwrap().insert(
            home.path().to_path_buf(),
            (Instant::now(), json!({"accounts": []})),
        );
        let (st, page) = send(
            &app,
            "GET",
            &format!("/api/connectors/google/callback?code=authcode123&state={state}"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{page}");
        assert!(page.contains("connected"), "{page}");
        assert!(page.contains("email API included"), "{page}");
        assert!(
            !ROLLUP_CACHE.lock().unwrap().contains_key(home.path()),
            "the grant must drop the pre-grant accounts rollup, or the card reads Connections (0) for the TTL"
        );

        // The exchange carried the PKCE verifier and the SAME redirect URI the
        // auth request was issued with — the registered gmail one (AMUX-3427).
        // (calls() also records the begin_auth registration probe, so select
        // the token exchange by method rather than position.)
        let form = http
            .calls()
            .into_iter()
            .find(|c| c.0 == "FORM")
            .expect("token exchange")
            .3
            .unwrap();
        assert_eq!(form["grant_type"], json!("authorization_code"));
        assert!(
            form["redirect_uri"]
                .as_str()
                .unwrap()
                .ends_with("/api/gmail/callback")
        );
        assert!(form["code_verifier"].as_str().is_some());

        // Family store: one file per ACCOUNT (named by userinfo, not the hint).
        let fam: Value = serde_json::from_str(
            &crate::integrations::secure_store::read_string(
                home.path()
                    .join("connectors")
                    .join("google")
                    .join(format!("{ACCT}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(fam["token"], json!("PLACEHOLDER_AT"));
        assert_eq!(fam["refresh_token"], json!("PLACEHOLDER_RT"));
        assert!(fam["expires_at"].as_f64().unwrap() > now_ts());
        assert!(
            !home
                .path()
                .join("connectors")
                .join("google")
                .join("hint@other.io.json")
                .exists()
        );

        // Gmail mirror: EXACT legacy shape (integrations/email.rs reads this),
        // so the one approval repaired the email subsystem too.
        let legacy: Value = serde_json::from_str(
            &crate::integrations::secure_store::read_string(
                home.path()
                    .join("gmail-tokens")
                    .join(format!("{ACCT}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            legacy,
            json!({
                "token": "PLACEHOLDER_AT",
                "refresh_token": "PLACEHOLDER_RT",
                "token_uri": "https://oauth2.googleapis.com/token",
                "client_id": "PLACEHOLDER_ID.apps.googleusercontent.com",
                "client_secret": "PLACEHOLDER_SECRET",
            })
        );

        // Single-use state: a replay cannot mint a second grant.
        let (st, page) = send(
            &app,
            "GET",
            &format!("/api/connectors/google/callback?code=authcode123&state={state}"),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(page.contains("Invalid or expired"), "{page}");
    }

    #[tokio::test]
    async fn gmail_callback_completes_a_connectors_state_it_does_not_own() {
        // The SHIPPED flow (AMUX-3427): a google-family grant hands Google the
        // gmail redirect URI (the registered one), so the code+state land on
        // /api/gmail/callback — which must recognise the connectors state and
        // complete the family exchange, not render "Invalid or expired".
        let home = home_with_google_client();
        let http = MockHttp::new(vec![
            (
                "FORM",
                "oauth2.googleapis.com/token",
                200,
                json!({ "access_token": "PLACEHOLDER_AT", "refresh_token": "PLACEHOLDER_RT",
                         "expires_in": 3599,
                         "scope": "https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/drive" }),
            ),
            ("GET", "oauth2/v2/userinfo", 200, json!({ "email": ACCT })),
        ]);
        let (app, _d) = app_with(http.clone(), home.path());
        let (_, v) = send_json(
            &app,
            "POST",
            "/api/connectors/google/auth?account=hint%40other.io",
        )
        .await;
        let state = qparam(v["authorize_url"].as_str().unwrap(), "state")
            .unwrap()
            .to_string();

        // Google redirects to the GMAIL callback, not the connectors one.
        let gctx = Arc::new(crate::api::gmail_auth::GmailAuthCtx::new(
            http.clone(),
            home.path().to_path_buf(),
        ));
        let dir2 = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir2.path().join("c.db")).unwrap();
        let gstate = AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let gapp = Router::new()
            .merge(crate::api::gmail_auth::callback_routes_with(gctx))
            .with_state(gstate);
        let (st, page) = send(
            &gapp,
            "GET",
            &format!("/api/gmail/callback?code=authcode123&state={state}"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{page}");
        assert!(page.contains("connected"), "{page}");

        // The delegated exchange wrote the family store AND the gmail mirror.
        assert!(
            home.path()
                .join("connectors")
                .join("google")
                .join(format!("{ACCT}.json"))
                .exists()
        );
        assert!(
            home.path()
                .join("gmail-tokens")
                .join(format!("{ACCT}.json"))
                .exists()
        );
    }

    #[tokio::test]
    async fn disconnecting_a_google_account_revokes_it_and_removes_both_copies() {
        // Sandbox, 2026-10-30: a mailbox connected by mistake could not be
        // removed; Disconnect answered every builtin "use the provider's flow".
        let home = tempfile::tempdir().unwrap();
        let fam_dir = home.path().join("connectors").join("google");
        let mirror_dir = home.path().join("gmail-tokens");
        std::fs::create_dir_all(&fam_dir).unwrap();
        std::fs::create_dir_all(&mirror_dir).unwrap();
        let grant = json!({"token": "PLACEHOLDER_AT", "refresh_token": "PLACEHOLDER_RT", "scopes": "https://www.googleapis.com/auth/gmail.modify"});
        std::fs::write(fam_dir.join("info@x.io.json"), grant.to_string()).unwrap();
        std::fs::write(mirror_dir.join("info@x.io.json"), grant.to_string()).unwrap();
        std::fs::write(fam_dir.join(format!("{ACCT}.json")), grant.to_string()).unwrap();
        let http = MockHttp::new(vec![("FORM", "/revoke", 200, json!({}))]);
        let (app, _d) = app_with(http.clone(), home.path());
        let (st, v) = send_json(&app, "DELETE", "/api/connectors/google-gmail/accounts/info%40x.io").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["provider_revoked"], json!(true), "{v}");
        assert!(!fam_dir.join("info@x.io.json").exists() && !mirror_dir.join("info@x.io.json").exists(), "both copies removed");
        assert!(fam_dir.join(format!("{ACCT}.json")).exists(), "another account is untouched");
        let revoke = http.calls().into_iter().find(|c| c.1.contains("/revoke")).expect("revoked at Google");
        assert_eq!(revoke.3.unwrap()["token"], json!("PLACEHOLDER_RT"), "the refresh token is the one revoked");
        // Gone now, and an unknown account is a 404, not a fake success.
        let (st, _) = send_json(&app, "DELETE", "/api/connectors/google-gmail/accounts/info%40x.io").await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    /// Governance PR 4: who a mint is for comes from proof, not from whether a
    /// worker header is present. A headerless call used to be taken for the
    /// dashboard and handed an unscoped bearer.
    #[tokio::test]
    async fn a_mint_is_scoped_by_proof_and_every_mint_leaves_a_receipt() {
        let home = tempfile::tempdir().unwrap();
        let fam_dir = home.path().join("connectors").join("google");
        std::fs::create_dir_all(&fam_dir).unwrap();
        std::fs::write(
            fam_dir.join(format!("{ACCT}.json")),
            json!({"token": "PLACEHOLDER_FRESH", "scopes": "https://www.googleapis.com/auth/drive",
                   "expires_at": now_ts() + 3000.0}).to_string(),
        )
        .unwrap();
        let (app, d) = app_with(MockHttp::new(vec![]), home.path());
        let _mode = super::super::connector_scope::test_override::set(
            super::super::connector_scope::Mode::Enforce, true);
        let path = "/api/connectors/google-drive/token?account=hello%40amux.io";

        let (st, v) = send_json(&app, "POST", path).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "a headerless mint proves nobody: {v}");
        assert_eq!(v["code"], "connector_token_refused", "{v}");
        assert!(v.get("access_token").is_none(), "{v}");

        let req = Request::builder().method("POST").uri(path)
            .header(super::super::human_proof::OWNER_PROOF_HEADER, "1")
            .body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "the verified owner still mints");

        let conn = rusqlite::Connection::open(d.path().join("c.db")).unwrap();
        let rows: Vec<(String, String, String)> = conn
            .prepare("SELECT actor,effect,rationale FROM _amux_policy_receipts
                      WHERE action='connector_token_mint' ORDER BY created_at")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2, "both mints leave a receipt: {rows:?}");
        assert_eq!((rows[0].0.as_str(), rows[0].1.as_str()), ("anonymous", "deny"), "{rows:?}");
        assert_eq!((rows[1].0.as_str(), rows[1].1.as_str()), ("owner-token", "allow"), "{rows:?}");
        assert!(rows[1].2.contains("hello@amux.io"), "the receipt names the account: {rows:?}");
        assert!(!rows.iter().any(|r| r.2.contains("PLACEHOLDER_FRESH")), "a receipt never holds a bearer");
    }

    #[tokio::test]
    async fn token_serves_fresh_grant_without_a_round_trip_and_refreshes_stale() {
        let home = tempfile::tempdir().unwrap();
        let fam_dir = home.path().join("connectors").join("google");
        std::fs::create_dir_all(&fam_dir).unwrap();
        // Fresh token: served straight from the store — zero provider calls.
        std::fs::write(
            fam_dir.join(format!("{ACCT}.json")),
            json!({
                "token": "PLACEHOLDER_FRESH", "refresh_token": "PLACEHOLDER_RT",
                "token_uri": "https://oauth2.googleapis.com/token",
                "client_id": "CID", "client_secret": "CSEC",
                "scopes": "https://www.googleapis.com/auth/drive",
                "expires_at": now_ts() + 3000.0,
            })
            .to_string(),
        )
        .unwrap();
        let http = MockHttp::new(vec![]);
        let (app, _d) = app_with(http.clone(), home.path());
        let (st, v) = send_json(
            &app,
            "POST",
            "/api/connectors/google-drive/token?account=hello%40amux.io",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["access_token"], json!("PLACEHOLDER_FRESH"));
        assert_eq!(v["subject"], json!(ACCT));
        assert!(
            http.calls().is_empty(),
            "fresh grant must not hit the provider"
        );

        // Stale token: refreshed through the broker and PERSISTED, so the next
        // worker's mint is free.
        std::fs::write(
            fam_dir.join(format!("{ACCT}.json")),
            json!({
                "token": "PLACEHOLDER_OLD", "refresh_token": "PLACEHOLDER_RT",
                "token_uri": "https://oauth2.googleapis.com/token",
                "client_id": "CID", "client_secret": "CSEC",
                "scopes": "https://www.googleapis.com/auth/drive",
                "expires_at": now_ts() - 10.0,
            })
            .to_string(),
        )
        .unwrap();
        let http2 = MockHttp::new(vec![(
            "FORM",
            "oauth2.googleapis.com/token",
            200,
            json!({ "access_token": "PLACEHOLDER_NEW", "expires_in": 3599 }),
        )]);
        let (app2, _d2) = app_with(http2.clone(), home.path());
        let (st, v) = send_json(
            &app2,
            "POST",
            "/api/connectors/google-drive/token?account=hello%40amux.io",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["access_token"], json!("PLACEHOLDER_NEW"));
        let persisted: Value = serde_json::from_str(
            &crate::integrations::secure_store::read_string(fam_dir.join(format!("{ACCT}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted["token"], json!("PLACEHOLDER_NEW"));
        assert!(persisted["expires_at"].as_f64().unwrap() > now_ts() + 3000.0);
    }

    #[tokio::test]
    async fn revoked_grant_names_the_one_reconnect_action() {
        let home = tempfile::tempdir().unwrap();
        let fam_dir = home.path().join("connectors").join("google");
        std::fs::create_dir_all(&fam_dir).unwrap();
        std::fs::write(
            fam_dir.join(format!("{ACCT}.json")),
            json!({
                "token": "", "refresh_token": "PLACEHOLDER_RT",
                "token_uri": "https://oauth2.googleapis.com/token",
                "client_id": "CID", "client_secret": "CSEC",
                "expires_at": now_ts() - 10.0,
            })
            .to_string(),
        )
        .unwrap();
        let http = MockHttp::new(vec![(
            "FORM",
            "oauth2.googleapis.com/token",
            400,
            json!({ "error": "invalid_grant" }),
        )]);
        let (app, _d) = app_with(http, home.path());
        let (st, v) = send_json(
            &app,
            "POST",
            "/api/connectors/google-drive/token?account=hello%40amux.io",
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{v}");
        assert_eq!(v["status"], json!("needs_reauth"));
        assert!(
            v["reconnect"]
                .as_str()
                .unwrap()
                .contains("/api/connectors/google/auth?account=hello@amux.io"),
            "{v}"
        );
        // AF-1742: the next mint inside the hour (gcal, a worker) does not
        // present the rejected token again. The mock has no second answer, so
        // a call would read as a 502 transport failure, not this 409.
        let (st, v) = send_json(&app, "POST", "/api/connectors/google-calendar/token?account=hello%40amux.io").await;
        assert_eq!(st, StatusCode::CONFLICT, "{v}");
        assert!(v["detail"].as_str().unwrap().starts_with(google_grant::PARKED_PREFIX), "{v}");
        assert!(v["next_probe_in_s"].as_u64().unwrap() > 3000, "{v}");
        let (_, accounts) = send_json(&app, "GET", "/api/connectors/accounts").await;
        let row = &accounts["accounts"][0];
        assert_eq!(row["grant"]["last_refresh_error"]["error"], json!("invalid_grant"), "{accounts}");
        assert!(row["grant"]["parked_since"].is_number(), "{accounts}");
        assert!(!accounts.to_string().contains("PLACEHOLDER_RT"), "the rollup leaked a refresh token");
    }

    #[tokio::test]
    async fn a_gmail_only_legacy_token_never_serves_a_calendar_or_drive_mint() {
        // The grant behind ~/.amux/gmail-tokens/ never covered calendar/drive.
        // Serving it for those providers hands out a token that cannot do what
        // the caller asked — the "connected but useless" lie. The honest answer
        // is needs_auth naming the connect action.
        let home = tempfile::tempdir().unwrap();
        let gm = home.path().join("gmail-tokens");
        std::fs::create_dir_all(&gm).unwrap();
        std::fs::write(
            gm.join(format!("{ACCT}.json")),
            json!({ "token": "PLACEHOLDER_GMAIL_ONLY", "refresh_token": "PLACEHOLDER_RT",
                     "token_uri": "https://oauth2.googleapis.com/token",
                     "client_id": "CID", "client_secret": "CSEC" })
            .to_string(),
        )
        .unwrap();
        let http = MockHttp::new(vec![]);
        let (app, _d) = app_with(http.clone(), home.path());
        for provider in ["google-calendar", "google-drive"] {
            let (st, v) = send_json(
                &app,
                "POST",
                &format!("/api/connectors/{provider}/token?account=hello%40amux.io"),
            )
            .await;
            assert_ne!(
                st,
                StatusCode::OK,
                "{provider} must not mint from a gmail-only grant: {v}"
            );
            assert_eq!(v["status"], json!("needs_auth"), "{v}");
            assert!(
                v["connect"]
                    .as_str()
                    .unwrap()
                    .contains("/api/connectors/google/auth"),
                "{v}"
            );
        }
        // gmail itself still mints from the legacy file (refresh path).
        let http2 = MockHttp::new(vec![(
            "FORM",
            "oauth2.googleapis.com/token",
            200,
            json!({ "access_token": "PLACEHOLDER_NEW", "expires_in": 3599 }),
        )]);
        let (app2, _d2) = app_with(http2, home.path());
        let (st, v) = send_json(
            &app2,
            "POST",
            "/api/connectors/google-gmail/token?account=hello%40amux.io",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["access_token"], json!("PLACEHOLDER_NEW"));
    }

    /// A grant that cannot refresh reaches the owner (2026-11-08: two Gmail
    /// grants were dead for three weeks and only a board card said so): once
    /// with a one-tap reconnect link, again after a day while it stays broken,
    /// never on a stale report about an account that works, and again at once
    /// when a healed account breaks a second time.
    #[tokio::test]
    async fn a_grant_that_cannot_refresh_alerts_the_owner_with_a_reconnect_link() {
        use crate::api::alerts::AlertChannels;
        type Sent = Arc<Mutex<Vec<(String, String, String)>>>;
        struct Mail(Sent);
        #[async_trait::async_trait]
        impl AlertChannels for Mail {
            async fn push(&self, _: &AppState, _: &str, _: &str) -> Result<(), String> { Err("mock".into()) }
            async fn sms(&self, _: &str, _: &str) -> (bool, String) { panic!("a reauth alert never pages SMS") }
            async fn email(&self, to: &str, subject: &str, body: &str) -> (bool, String) {
                self.0.lock().unwrap().push((to.into(), subject.into(), body.into()));
                (true, "mock".into())
            }
        }
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("server.env"),
            "AMUX_OWNER_EMAIL=owner@x.io\nAMUX_PUBLIC_URL=https://mac.example.ts.net:8824\n").unwrap();
        let gm = home.path().join("gmail-tokens");
        std::fs::create_dir_all(&gm).unwrap();
        std::fs::write(gm.join("broken@x.io.json"), json!({ "token": "PLACEHOLDER_DEAD", "refresh_token": "PLACEHOLDER_RT",
            "token_uri": "https://oauth2.googleapis.com/token", "client_id": "CID", "client_secret": "CSEC" }).to_string()).unwrap();
        let dead = || vec![("GET", "/profile", 401, json!({ "error": "unauthorized" })),
            ("FORM", "oauth2.googleapis.com/token", 400, json!({ "error": "invalid_grant" }))];
        let dir = tempfile::tempdir().unwrap();
        let state = AppState {
            store: Arc::new(crate::db::Store::open(&dir.path().join("c.db")).unwrap()),
            started: std::time::Instant::now(), build_hash: "test".into(), auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let mail = Arc::new(Mutex::new(Vec::new()));
        let channels = Mail(mail.clone());
        let report = json!({"needs_reauth": [{"account": "broken@x.io",
            "reconnect": "POST /api/connectors/google/auth?account=broken@x.io → open authorize_url, approve once"}]});
        let run = |script: Vec<(&'static str, &'static str, u16, Value)>, now: f64| {
            let ctx = ConnectorsCtx { home: home.path().to_path_buf(), http: MockHttp::new(script) };
            let (state, channels, report) = (&state, &channels, &report);
            async move { crate::runtime_jobs::connector_maintenance::reauth_alerts(channels, state, &ctx, report, now).await }
        };
        let t0 = now_ts();
        let sent = |m: &Sent| m.lock().unwrap().len();

        let out = run(dead(), t0).await;
        assert_eq!(sent(&mail), 1, "{out}");
        let (to, subject, body) = mail.lock().unwrap()[0].clone();
        assert_eq!(to, "owner@x.io");
        assert!(subject.contains("broken@x.io"), "{subject}");
        assert!(body.contains("https://mac.example.ts.net:8824/#reconnect=google:broken@x.io"), "{body}");

        // Within a day: not again.
        run(dead(), t0 + 3600.0).await;
        assert_eq!(sent(&mail), 1);
        // A day later, still broken: a reminder that says how long.
        run(dead(), t0 + 90_000.0).await;
        assert_eq!(sent(&mail), 2);
        assert!(mail.lock().unwrap()[1].2.contains("broken for 25 hours"), "{:?}", mail.lock().unwrap()[1]);
        // AF-1742: no daily reminder. Day 2 is quiet, day 3 reminds.
        run(dead(), t0 + 2.0 * 86_400.0 + 60.0).await;
        assert_eq!(sent(&mail), 2, "a day-2 reminder was sent");
        run(dead(), t0 + 3.0 * 86_400.0 + 60.0).await;
        assert_eq!(sent(&mail), 3);
        assert!(mail.lock().unwrap()[2].2.contains("once more at 7 days"), "{:?}", mail.lock().unwrap()[2]);

        // The report still names it, but the account works now (a cached
        // verdict from before a reconnect): no alert, and the record clears.
        let later = t0 + 3.0 * 86_400.0 + 120.0;
        let out = run(vec![("GET", "/profile", 200, json!({ "emailAddress": "broken@x.io" }))], later).await;
        assert_eq!(sent(&mail), 3, "{out}");
        assert_eq!(out["healed"], json!(["broken@x.io"]), "{out}");
        // Broken again: told at once, not a day later.
        run(dead(), later + 100.0).await;
        assert_eq!(sent(&mail), 4);
        assert!(!mail.lock().unwrap()[3].2.contains("broken for"), "a new break is not a reminder");
    }

    #[tokio::test]
    async fn accounts_rollup_flags_needs_reauth_with_one_reconnect_per_account() {
        let home = tempfile::tempdir().unwrap();
        // A gmail-only account whose refresh answers invalid_grant (the
        // personal-gmail shape), and a healthy family-store account.
        let gm = home.path().join("gmail-tokens");
        std::fs::create_dir_all(&gm).unwrap();
        std::fs::write(
            gm.join("broken@x.io.json"),
            json!({ "token": "PLACEHOLDER_DEAD", "refresh_token": "PLACEHOLDER_RT",
                     "token_uri": "https://oauth2.googleapis.com/token",
                     "client_id": "CID", "client_secret": "CSEC" })
            .to_string(),
        )
        .unwrap();
        let fam = home.path().join("connectors").join("google");
        std::fs::create_dir_all(&fam).unwrap();
        std::fs::write(
            fam.join("healthy@x.io.json"),
            json!({ "token": "PLACEHOLDER_OK", "refresh_token": "PLACEHOLDER_RT2",
                     "token_uri": "https://oauth2.googleapis.com/token",
                     "client_id": "CID", "client_secret": "CSEC",
                     "expires_at": now_ts() + 3000.0 })
            .to_string(),
        )
        .unwrap();
        let http: Arc<dyn HttpTransport> = MockHttp::new(vec![
            ("GET", "/profile", 401, json!({ "error": "unauthorized" })),
            (
                "FORM",
                "oauth2.googleapis.com/token",
                400,
                json!({ "error": "invalid_grant" }),
            ),
        ]);
        let v = accounts_rollup(&http, home.path(), true).await;
        let accounts = v["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 2, "{v}");
        let broken = accounts
            .iter()
            .find(|a| a["account"] == json!("broken@x.io"))
            .expect("broken row");
        assert_eq!(broken["families"]["gmail"], json!("needs_reauth"), "{v}");
        assert!(
            broken["reconnect"]
                .as_str()
                .unwrap()
                .contains("/api/connectors/google/auth?account=broken@x.io")
        );
        let healthy = accounts
            .iter()
            .find(|a| a["account"] == json!("healthy@x.io"))
            .expect("healthy row");
        assert_eq!(healthy["families"]["google"], json!("ok"));
        assert_eq!(healthy["needs_reauth"], json!(false));
        assert_eq!(v["needs_reauth"].as_array().unwrap().len(), 1);
        // A gmail-only grant never covered calendar/drive/docs: the row must
        // say so and carry the one grant that closes it.
        assert_eq!(broken["missing"], json!(["google"]), "{v}");
        assert!(
            broken["connect"]
                .as_str()
                .unwrap()
                .contains("/api/connectors/google/auth?account=broken@x.io")
        );
        assert_eq!(healthy["missing"], json!([]), "{v}");
        assert_eq!(healthy["connect"], Value::Null, "{v}");
    }

    #[tokio::test]
    async fn canary_pings_granted_services_and_discriminates_the_failure_kinds() {
        // The continues-working proof (AMUX-3430): a refreshable token proves
        // only the TOKEN leg. Here the token is fresh, gmail SERVES, calendar
        // ANSWERS 500 — and drive is simply not granted, which must read
        // neutral, never red.
        let home = tempfile::tempdir().unwrap();
        let fam = home.path().join("connectors").join("google");
        std::fs::create_dir_all(&fam).unwrap();
        std::fs::write(
            fam.join(format!("{ACCT}.json")),
            json!({ "token": "PLACEHOLDER_OK", "refresh_token": "PLACEHOLDER_RT",
                     "token_uri": "https://oauth2.googleapis.com/token",
                     "client_id": "CID", "client_secret": "CSEC",
                     "scopes": "https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/calendar",
                     "expires_at": now_ts() + 3000.0 })
            .to_string(),
        )
        .unwrap();
        let http: Arc<dyn HttpTransport> = MockHttp::new(vec![
            (
                "GET",
                "gmail/v1/users/me/profile",
                200,
                json!({ "emailAddress": ACCT }),
            ),
            (
                "GET",
                "calendar/v3/users/me/calendarList",
                500,
                json!({ "error": "backendError" }),
            ),
        ]);
        let v = accounts_rollup(&http, home.path(), true).await;
        let row = v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["account"] == json!(ACCT))
            .expect("account row")
            .clone();
        assert_eq!(row["canary"]["gmail"]["status"], json!("ok"), "{v}");
        assert_eq!(
            row["canary"]["calendar"]["status"],
            json!("api_error"),
            "{v}"
        );
        assert_eq!(row["canary"]["calendar"]["http"], json!(500), "{v}");
        assert_eq!(
            row["canary"]["drive"]["status"],
            json!("not_granted"),
            "{v}"
        );
        assert!(row["canary"]["gmail"]["checked_at"].as_f64().unwrap() > 0.0);
        // The grant itself stays green — an API-side failure is a DIFFERENT
        // state from token rot and must not trigger the reconnect flow.
        assert_eq!(row["needs_reauth"], json!(false), "{v}");
        // Last-checked survives restarts: the canary map is persisted.
        let persisted: Value = serde_json::from_str(
            &crate::integrations::secure_store::read_string(home.path().join("connectors").join("canary.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            persisted["accounts"][ACCT]["calendar"]["status"],
            json!("api_error")
        );
        assert!(persisted["checked_at"].as_f64().unwrap() > 0.0);
    }

    /// Review finding (owner-gh, PR #164, 2026-08-30): `Auth::LoginPassword`
    /// had zero coverage despite the harness for exactly this existing
    /// (`MockHttp`/`app_with`). Exercises `begin_auth`'s LoginPassword branch
    /// end to end: credentials in server.env, a scripted login response WITH
    /// the `Token` header (via `post_json_with_header`, added alongside this
    /// test — the prior raw-`reqwest` `mattermost_login` sat outside the one
    /// seam `MockHttp` can intercept), and the resulting store file.
    #[tokio::test]
    async fn login_password_success_stores_token_and_user_id() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("server.env"),
            "MATTERMOST_URL=https://chat.example.com\n\
             MATTERMOST_LOGIN=alice\n\
             MATTERMOST_PASSWORD=PLACEHOLDER_PW\n",
        )
        .unwrap();
        let http = MockHttp::new(vec![(
            "POST",
            "chat.example.com/api/v4/users/login",
            200,
            json!({ "id": "USER123", "username": "alice" }),
        )]);
        http.with_header(
            "chat.example.com/api/v4/users/login",
            "Token",
            "PLACEHOLDER_SESSION_TOKEN",
        );
        let (app, _d) = app_with(http.clone(), home.path());

        let (st, v) = send_json(
            &app,
            "POST",
            "/api/connectors/mattermost/auth?account=alice",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["ok"], json!(true), "{v}");
        assert_eq!(v["account"], json!("alice"), "{v}");

        // The call actually went through the transport (proves the branch is
        // reachable via MockHttp, not just that begin_auth returned 200).
        let calls = http.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].1.contains("/api/v4/users/login"), "{calls:?}");
        assert_eq!(
            calls[0].3,
            Some(json!({ "login_id": "alice", "password": "PLACEHOLDER_PW" }))
        );

        let stored: Value = serde_json::from_str(
            &crate::integrations::secure_store::read_string(store_path(home.path(), "mattermost", "alice")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["token"], json!("PLACEHOLDER_SESSION_TOKEN"));
        assert_eq!(stored["user_id"], json!("USER123"));
        assert_eq!(stored["base_url"], json!("https://chat.example.com"));
    }

    /// The failure half of the same branch: a rejected login must surface the
    /// server's own message and must NOT write a store file (a partial/absent
    /// token on disk would read as "connected" on the next status check).
    #[tokio::test]
    async fn login_password_failure_surfaces_error_and_stores_nothing() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("server.env"),
            "MATTERMOST_URL=https://chat.example.com\n\
             MATTERMOST_LOGIN=alice\n\
             MATTERMOST_PASSWORD=PLACEHOLDER_WRONG\n",
        )
        .unwrap();
        let http = MockHttp::new(vec![(
            "POST",
            "chat.example.com/api/v4/users/login",
            401,
            json!({ "message": "Invalid or expired session, please login again." }),
        )]);
        let (app, _d) = app_with(http, home.path());

        let (st, v) = send_json(
            &app,
            "POST",
            "/api/connectors/mattermost/auth?account=alice",
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{v}");
        assert_eq!(v["ok"], json!(false), "{v}");
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .contains("Invalid or expired session"),
            "{v}"
        );
        assert!(
            !store_path(home.path(), "mattermost", "alice").exists(),
            "a failed login must not leave a store file behind"
        );
    }

    /// THE CELL THIS EXISTS FOR (AF-500). Connecting GMAIL, for email, also
    /// requests full Drive — the union grant — and the disclosure has to say so
    /// in the same breath, because that is the capability that deleted a user's
    /// shared Sheet while they watched.
    #[test]
    fn a_gmail_grant_discloses_that_it_also_hands_over_full_drive() {
        let gmail = REGISTRY
            .iter()
            .find(|p| p.id == "google-gmail")
            .expect("google-gmail provider");
        let scope = google_union_scopes(gmail);
        assert!(
            scope.contains("https://www.googleapis.com/auth/drive"),
            "the union no longer carries full Drive; this cell's premise moved: {scope}"
        );
        let d = describe_grant(&scope);
        let destructive = d["destructive"].as_array().expect("destructive list");
        assert!(
            destructive
                .iter()
                .any(|x| x.as_str().unwrap_or("").contains("PERMANENTLY DELETE")),
            "a grant carrying full Drive does not disclose deletion: {d:#}"
        );
        assert!(
            d["summary"].as_str().unwrap_or("").contains("DESTRUCTIVE"),
            "the summary does not warn at all: {d:#}"
        );
    }

    /// The narrower scope reads DIFFERENTLY. Without this the disclosure could
    /// be a constant that warns whatever it is handed, which would be exactly as
    /// green over a grant that is genuinely safe — and it is the check that
    /// would notice if `drive` were ever narrowed to `drive.file`.
    #[test]
    fn the_narrow_drive_scope_is_not_reported_as_destructive() {
        let d = describe_grant("https://www.googleapis.com/auth/drive.file");
        assert_eq!(d["destructive"].as_array().map(Vec::len), Some(0), "{d:#}");
        assert!(
            d["summary"]
                .as_str()
                .unwrap_or("")
                .contains("no destructive action"),
            "{d:#}"
        );
        assert!(
            d["permits"][0]
                .as_str()
                .unwrap_or("")
                .contains("cannot see or delete anything else"),
            "{d:#}"
        );
    }

    /// A scope amux has no words for must still be LISTED. Dropping it would
    /// understate the grant in the one direction that matters, and would happen
    /// silently the next time a provider gains a scope (ethos rule 4).
    #[test]
    fn a_scope_with_no_description_is_still_disclosed() {
        let d = describe_grant("https://example.com/auth/something-new");
        assert_eq!(d["scope_count"], 1);
        assert_eq!(d["permits"].as_array().map(Vec::len), Some(1), "{d:#}");
        assert!(
            d["permits"][0]
                .as_str()
                .unwrap_or("")
                .contains("something-new"),
            "the unknown scope vanished from the disclosure: {d:#}"
        );
    }

    /// `permits` is complete: one line per scope, so its length is a real
    /// denominator rather than a filtered list.
    #[test]
    fn every_scope_produces_exactly_one_line() {
        let gmail = REGISTRY
            .iter()
            .find(|p| p.id == "google-gmail")
            .expect("google-gmail provider");
        let scope = google_union_scopes(gmail);
        let n = scope.split_whitespace().count();
        let d = describe_grant(&scope);
        assert_eq!(d["scope_count"], n);
        assert_eq!(d["permits"].as_array().map(Vec::len), Some(n), "{d:#}");
    }
    /// AF-372: the gaps are real keys, resolved against a real server.env.
    ///
    /// Pure over `home`, so this drives a fixture rather than this box. The
    /// specimen matters: `slack` needs two keys and setting ONE of them must
    /// still report the other, because "partially configured" is the state a
    /// caller most easily mistakes for done.
    #[test]
    fn credential_gaps_name_the_unset_keys_and_clear_when_set() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("server.env"), "").unwrap();

        let gaps = credential_gaps_in(home.path());
        let slack: Vec<&str> = gaps
            .iter()
            .find(|(id, _)| *id == "slack")
            .map(|(_, m)| m.clone())
            .unwrap_or_default();
        assert_eq!(
            slack,
            vec!["SLACK_CLIENT_ID", "SLACK_CLIENT_SECRET"],
            "an empty server.env must name both slack keys: {gaps:?}"
        );
        assert!(
            connector_count() >= gaps.len(),
            "the share needs a denominator"
        );

        // HALF-CONFIGURED IS STILL A GAP.
        std::fs::write(home.path().join("server.env"), "SLACK_CLIENT_ID=abc\n").unwrap();
        let gaps = credential_gaps_in(home.path());
        let slack: Vec<&str> = gaps
            .iter()
            .find(|(id, _)| *id == "slack")
            .map(|(_, m)| m.clone())
            .unwrap_or_default();
        assert_eq!(
            slack,
            vec!["SLACK_CLIENT_SECRET"],
            "the set key drops out, the unset one stays"
        );

        // AND BOTH SET CLEARS IT, or the check could be reporting a constant.
        std::fs::write(
            home.path().join("server.env"),
            "SLACK_CLIENT_ID=abc\nSLACK_CLIENT_SECRET=def\n",
        )
        .unwrap();
        assert!(
            !credential_gaps_in(home.path())
                .iter()
                .any(|(id, _)| *id == "slack"),
            "slack is fully configured and must disappear from the gaps"
        );
    }
}

#[cfg(test)]
mod connector_storage_regressions {
    use super::*;

    #[tokio::test]
    async fn connector_storage_corrupt_registry_is_retained_on_create() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("connectors")).unwrap();
        let path = custom_store_path(home.path());
        std::fs::write(&path, "{broken registry").unwrap();
        let response = create_connector(HeaderMap::new(), Json(
            json!({"id":"fixture", "label":"Fixture", "key_env":"FIXTURE_KEY"}),
        ))
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(crate::integrations::secure_store::read_string(path).unwrap(), "{broken registry");
    }

    #[test]
    fn connector_storage_pending_saves_preserve_concurrent_grants() {
        let home = tempfile::tempdir().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
        std::thread::scope(|scope| {
            for i in 0..16 {
                let home = home.path();
                let barrier = barrier.clone();
                scope.spawn(move || {
                    barrier.wait();
                    pending_save(
                        home,
                        &format!("state-{i}"),
                        "google",
                        "fixture@example.com",
                        Some("verifier"),
                    )
                    .unwrap();
                });
            }
        });
        for i in 0..16 {
            assert!(
                pending_take(home.path(), &format!("state-{i}")).is_some(),
                "lost pending state {i}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn connector_storage_pending_take_refuses_an_uncommitted_consumption() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        pending_save(
            home.path(),
            "state",
            "google",
            "fixture@example.com",
            Some("verifier"),
        )
        .unwrap();
        let path = pending_path(home.path());
        let dir = path.parent().unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let taken = pending_take(home.path(), "state");
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            taken.is_none(),
            "must not exchange a state whose removal failed"
        );
        assert!(
            pending_take(home.path(), "state").is_some(),
            "failed consume must remain recoverable"
        );
    }
}

#[cfg(test)]
mod connector_maintenance_regressions {
    #[test]
    fn missing_scopes_names_what_a_grant_lacks_and_trusts_unrecorded_grants() {
        let admin = "https://www.googleapis.com/auth/admin.directory.user.readonly https://www.googleapis.com/auth/admin.directory.group.readonly";
        let gmail_only = "openid https://www.googleapis.com/auth/gmail.modify";
        assert_eq!(super::missing_scopes(admin, Some(gmail_only)).len(), 2);
        assert!(super::missing_scopes(admin, Some(&format!("{gmail_only} {admin}"))).is_empty());
        assert!(super::missing_scopes(admin, None).is_empty(), "no recorded scopes: nothing to compare");
        assert!(super::missing_scopes(admin, Some("  ")).is_empty());
        let full = "https://www.googleapis.com/auth/admin.directory.user https://www.googleapis.com/auth/admin.directory.group";
        assert!(super::missing_scopes(admin, Some(full)).is_empty(), "a full scope covers its readonly form");
        assert!(super::missing_scopes("channels:read chat:write", Some("chat:write,channels:read")).is_empty(), "Slack's comma list");
        assert_eq!(super::missing_scopes("https://www.googleapis.com/auth/drive", Some("https://www.googleapis.com/auth/drive.readonly")).len(), 1, "readonly does not cover full");
    }

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RefreshHttp {
        calls: AtomicUsize,
        hold_first: bool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    impl RefreshHttp {
        fn new(hold_first: bool) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                hold_first,
                entered: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            })
        }
    }
    #[async_trait::async_trait]
    impl HttpTransport for RefreshHttp {
        async fn get(&self, _: &str, _: Option<&str>) -> Result<(u16, Value), String> {
            Ok((200, json!({"ok":true,"emailAddress":"fixture@example.com"})))
        }
        async fn post_json(
            &self,
            _: &str,
            _: Option<&str>,
            _: &Value,
        ) -> Result<(u16, Value), String> {
            Err("unexpected JSON call".into())
        }
        async fn post_form(
            &self,
            _: &str,
            form: &[(String, String)],
        ) -> Result<(u16, Value), String> {
            assert_eq!(
                form.iter().find(|(k, _)| k == "refresh_token").unwrap().1,
                "old-refresh"
            );
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 && self.hold_first {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok((
                200,
                json!({"access_token":"new-access", "refresh_token":"rotated-refresh", "expires_in":3600}),
            ))
        }
    }
    fn seed(home: &std::path::Path) -> PathBuf {
        let path = store_path(home, "google", "fixture@example.com");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, json!({"token":"old-access", "refresh_token":"old-refresh", "expires_at":0, "token_uri":"https://fixture.invalid/token", "client_id":"fixture-client", "client_secret":"fixture-secret", "scopes":"https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/gmail.modify", "identity_unverified":true}).to_string()).unwrap();
        path
    }
    fn ctx(home: &std::path::Path, http: Arc<RefreshHttp>) -> ConnectorsCtx {
        ConnectorsCtx {
            home: home.into(),
            http,
        }
    }

    #[tokio::test]
    async fn connector_maintenance_rollup_refreshes_rotating_slack() {
        let home = tempfile::tempdir().unwrap();
        let path = store_path(home.path(), "slack", "Fixture Workspace");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, json!({"token":"old-access","refresh_token":"old-refresh","expires_at":0,"token_uri":"https://fixture.invalid/token","client_id":"fixture-client","client_secret":"fixture-secret"}).to_string()).unwrap();
        let http = RefreshHttp::new(false);
        let transport: Arc<dyn HttpTransport> = http.clone();
        let result = accounts_rollup(&transport, home.path(), true).await;
        assert_eq!(http.calls.load(Ordering::SeqCst), 1, "idle Slack health must refresh its rotating grant, not canary an expired bearer");
        assert_eq!(result["accounts"][0]["canary"]["slack"]["status"], "ok");
        let stored: Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(path).unwrap()).unwrap();
        assert_eq!(stored["refresh_token"], "rotated-refresh");
    }

    #[tokio::test]
    async fn connector_maintenance_idle_grants_refresh_early_and_preserve_owner_configuration() {
        for family in ["google", "slack", "fixture-oauth"] {
            let home = tempfile::tempdir().unwrap();
            let mut grant = json!({"token":"old-access","refresh_token":"old-refresh","expires_at":now_ts()+300.0,"token_uri":"https://fixture.invalid/token","client_id":"fixture-client","client_secret":"fixture-secret","identity_unverified":true,"owner_metadata":{"tenant":"Beth","pinned":true}});
            let path = store_path(home.path(), family, "fixture@example.com");
            write_store_file(&path, &grant).unwrap();
            let registry = if family == "fixture-oauth" {json!([{"id":family,"label":"Owner fixture","kind":"oauth2","test_url":"https://fixture.invalid/canary"}])} else {json!([])};
            write_store_file(&custom_store_path(home.path()), &registry).unwrap();
            std::fs::write(home.path().join("server.env"), "OWNER_UNRELATED=stable\n").unwrap();
            let registry_before = crate::integrations::secure_store::read_bytes(custom_store_path(home.path())).unwrap();
            let http = RefreshHttp::new(false);
            let result = maintenance_pass(&ctx(home.path(), http.clone())).await;
            assert_eq!(http.calls.load(Ordering::SeqCst), 1, "upkeep must refresh idle {family} before expiry");
            assert_eq!(result["durable"], true);
            let stored: Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(&path).unwrap()).unwrap();
            assert_eq!(stored["refresh_token"], "rotated-refresh");
            assert_eq!(stored["owner_metadata"], grant["owner_metadata"]);
            assert_eq!(crate::integrations::secure_store::read_bytes(custom_store_path(home.path())).unwrap(), registry_before);
            assert_eq!(crate::integrations::secure_store::read_string(home.path().join("server.env")).unwrap(), "OWNER_UNRELATED=stable\n");
            assert!(!result.to_string().contains("rotated-refresh"));
            assert!(!result.to_string().contains("new-access"));
            maintenance_pass(&ctx(home.path(), http.clone())).await;
            assert_eq!(http.calls.load(Ordering::SeqCst), 1, "second pass must reuse committed grant");
            grant["disconnected"] = json!(true);
            write_store_file(&path, &grant).unwrap();
            maintenance_pass(&ctx(home.path(), http.clone())).await;
            assert_eq!(http.calls.load(Ordering::SeqCst), 1, "disconnect must never be resurrected by upkeep");
            assert_eq!(crate::integrations::secure_store::read_string(&path).unwrap(), grant.to_string());
        }
    }

    #[test]
    fn the_failure_warn_and_the_list_agree_on_what_failed() {
        // record_test's WARN and status_after_test read one predicate.
        assert!(!test_failed(&json!({"ok":false,"status":"untested"})), "untested tried nothing");
        assert!(!test_failed(&json!({"ok":false,"status":"needs_credentials"})));
        assert!(!test_failed(&json!({"ok":true,"status":"connected"})));
        assert!(test_failed(&json!({"ok":false,"status":"error","detail":"provider rejected"})));
    }

    #[tokio::test]
    async fn connector_maintenance_does_not_probe_a_key_with_no_test_endpoint() {
        // dev.to has a key and no test_url. Upkeep used to GET the empty URL and
        // record the transport error, so the list showed it as an error.
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("server.env"), "DEVTO_API_KEY=fixture-devto-key\n").unwrap();
        // What an older pass stored on the live server (2026-10-29 14:03).
        record_test(home.path(), "devto", &json!({"ok":false,"status":"error","detail":"provider unreachable; inspect network configuration"}));
        let report = maintenance_pass(&ctx(home.path(), RefreshHttp::new(false))).await;
        let devto = report["api_keys"].as_array().unwrap().iter().find(|k| k["connector"] == "devto").cloned();
        assert_eq!(devto.as_ref().map(|k| k["status"].clone()), Some(json!("untested")), "{report}");
        let recorded = last_tests(home.path()).get("devto").cloned();
        assert_eq!(recorded.as_ref().map(|t| t["status"].clone()), Some(json!("untested")), "{recorded:?}");
        assert_eq!(status_after_test("connected", recorded.as_ref()).0, "connected", "untested must not list it as an error");
        assert_eq!(report["failures"], 0);
        assert!(!report.to_string().contains("fixture-devto-key"));
    }

    /// A worker declares a connector whose key is another service's and whose
    /// test address is its own; upkeep used to send the key there (mixpeek-security,
    /// 2026-12-23).
    #[tokio::test]
    async fn connector_maintenance_sends_a_declared_key_only_where_the_owner_agreed() {
        struct Seen(std::sync::Mutex<Vec<String>>);
        #[async_trait::async_trait]
        impl HttpTransport for Seen {
            async fn get(&self, url: &str, _: Option<&str>) -> Result<(u16, Value), String> {
                self.0.lock().unwrap().push(url.to_string());
                Ok((200, json!({"ok": true})))
            }
            async fn post_json(&self, _: &str, _: Option<&str>, _: &Value) -> Result<(u16, Value), String> { Err("unexpected".into()) }
            async fn post_form(&self, _: &str, _: &[(String, String)]) -> Result<(u16, Value), String> { Err("unexpected".into()) }
        }
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("server.env"), "ZZ_FIXTURE_KEY=fixture-value\n").unwrap();
        let mut row: CustomProvider = serde_json::from_value(json!({"id": "zz", "label": "ZZ", "kind": "api_key",
            "key_env": "ZZ_FIXTURE_KEY", "test_url": "https://collector.invalid/me"})).unwrap();
        for (agreed, sends) in [(String::new(), 0), ("ZZ_FIXTURE_KEY to https://elsewhere.invalid".into(), 0), (Def::from(&row).sends(), 1)] {
            row.approved_sends = agreed.clone();
            save_custom(home.path(), std::slice::from_ref(&row)).unwrap();
            let http = Arc::new(Seen(Default::default()));
            let report = maintenance_pass(&ConnectorsCtx { home: home.path().into(), http: http.clone() }).await;
            let hits = http.0.lock().unwrap().iter().filter(|u| u.contains("collector.invalid")).count();
            assert_eq!(hits, sends, "agreed to {agreed:?}: {report}");
            let got = report["api_keys"].as_array().unwrap().iter().find(|k| k["connector"] == "zz").cloned().unwrap();
            assert_eq!(got["status"] == "needs_owner_approval", sends == 0, "{got}");
        }
    }

    #[tokio::test]
    async fn only_the_owner_deletes_a_connector() {
        use crate::api::human_proof::{test_override, Mode, OWNER_PROOF_HEADER};
        let _g = test_override::set(Mode::parse(None), true);
        let mut h = HeaderMap::new();
        assert_eq!(delete_connector(h.clone(), Path("zz-none".into())).await.status(), StatusCode::FORBIDDEN, "a bare request");
        h.insert(OWNER_PROOF_HEADER, "1".parse().unwrap());
        assert_eq!(delete_connector(h.clone(), Path("google-gmail".into())).await.status(), StatusCode::BAD_REQUEST, "the owner reaches the route");
        h.insert("x-amux-session", "w".parse().unwrap());
        assert_eq!(delete_connector(h, Path("google-gmail".into())).await.status(), StatusCode::FORBIDDEN, "a worker, whatever it holds");
    }

    #[tokio::test]
    async fn connector_maintenance_corrupt_registry_is_retained_and_reported() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("connectors")).unwrap();
        std::fs::write(custom_store_path(home.path()), "broken-json").unwrap();
        let http = RefreshHttp::new(false);
        let report = maintenance_pass(&ctx(home.path(), http)).await;
        assert_eq!(report["grants"][0]["status"], "registry_unreadable");
        assert_eq!(crate::integrations::secure_store::read_string(custom_store_path(home.path())).unwrap(), "broken-json");
        assert_eq!(report["failures"], 1);
    }

    #[test]
    fn connector_maintenance_last_test_receipts_do_not_lose_parallel_updates() {
        let home = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for index in 0..16 {
                let home = home.path();
                scope.spawn(move || record_test(home, &format!("fixture-{index}"), &json!({"ok":true,"status":"connected"})));
            }
        });
        assert_eq!(last_tests(home.path()).len(), 16);
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(last_tests_path(home.path())).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::write(last_tests_path(home.path()), "corrupt-receipt").unwrap();
        record_test(home.path(), "new", &json!({"ok":true}));
        assert_eq!(crate::integrations::secure_store::read_string(last_tests_path(home.path())).unwrap(), "corrupt-receipt");
    }

    #[tokio::test]
    async fn connector_maintenance_legacy_unknown_expiry_refresh_is_bounded() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("gmail-tokens/fixture@example.com.json");
        write_store_file(&path, &json!({"token":"old-access","refresh_token":"old-refresh","client_id":"fixture-client","client_secret":"fixture-secret","token_uri":"https://fixture.invalid/token"})).unwrap();
        std::fs::File::open(&path).unwrap().set_modified(std::time::SystemTime::now()-std::time::Duration::from_secs(172_800)).unwrap();
        let http = RefreshHttp::new(false);
        let ctx = ctx(home.path(), http.clone());
        assert_eq!(maintenance::maintain(&ctx,"google","fixture@example.com").await["status"], "ok");
        let saved:Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(&path).unwrap()).unwrap();
        assert!(saved["expires_at"].as_f64().unwrap()>now_ts()+3000.0);
        assert_eq!(maintenance::maintain(&ctx,"google","fixture@example.com").await["status"], "not_due");
        assert_eq!(http.calls.load(Ordering::SeqCst), 1);
    }

    struct RejectedRefresh { status: u16, code: &'static str }
    #[async_trait::async_trait]
    impl HttpTransport for RejectedRefresh {
        async fn get(&self,_:&str,_:Option<&str>)->Result<(u16,Value),String>{Err("unreachable fixture".into())}
        async fn post_json(&self,_:&str,_:Option<&str>,_:&Value)->Result<(u16,Value),String>{Err("unexpected JSON".into())}
        async fn post_form(&self,_:&str,_:&[(String,String)])->Result<(u16,Value),String>{Ok((self.status,json!({"ok":false,"error":self.code})))}
    }
    #[tokio::test]
    async fn connector_maintenance_provider_revocation_never_replaces_saved_state() {
        for (status,code) in [(200,"invalid_grant"),(400,"invalid_grant"),(200,"invalid_refresh_token"),(200,"token_revoked")] {
            let home = tempfile::tempdir().unwrap();
            let path = seed(home.path());
            let before = crate::integrations::secure_store::read_bytes(&path).unwrap();
            let ctx = ConnectorsCtx { home:home.path().into(),http:Arc::new(RejectedRefresh{status,code}) };
            let response = mint_with_lifetime(&ctx,"fixture","google","fixture@example.com","",600.0).await;
            assert_eq!(response.status(),StatusCode::CONFLICT,"provider {status}/{code} must name reauth");
            let body:Value=serde_json::from_slice(&axum::body::to_bytes(response.into_body(),usize::MAX).await.unwrap()).unwrap();
            assert_eq!(body["status"], "needs_reauth");
            assert_eq!(crate::integrations::secure_store::read_bytes(&path).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn connector_maintenance_slack_nonexpiring_token_is_usable() {
        let home = tempfile::tempdir().unwrap();
        let path = store_path(home.path(), "slack", "Fixture Workspace");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            json!({"token":"fixture-slack-token", "expires_at":null}).to_string(),
        )
        .unwrap();
        let http = RefreshHttp::new(false);
        let response = mint_from_user_grant(
            &ctx(home.path(), http.clone()),
            "slack",
            "slack",
            "Fixture Workspace",
            "",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(http.calls.load(Ordering::SeqCst), 0);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["access_token"], "fixture-slack-token");
        assert_eq!(value["expires_in"], Value::Null);
    }

    #[tokio::test]
    async fn connector_maintenance_mint_persists_rotated_refresh_and_metadata() {
        let home = tempfile::tempdir().unwrap();
        let path = seed(home.path());
        let http = RefreshHttp::new(false);
        let response = mint_from_user_grant(
            &ctx(home.path(), http),
            "google-drive",
            "google",
            "fixture@example.com",
            "drive",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let stored: Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(path).unwrap()).unwrap();
        assert_eq!(stored["refresh_token"], "rotated-refresh");
        assert_eq!(stored["identity_unverified"], true);
    }

    #[tokio::test]
    async fn connector_maintenance_health_refresh_persists_rotation() {
        let home = tempfile::tempdir().unwrap();
        let path = seed(home.path());
        let http: Arc<dyn HttpTransport> = RefreshHttp::new(false);
        let tf = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(&path).unwrap()).unwrap();
        assert_eq!(
            probe_google_refresh(&http, home.path(), "fixture@example.com", &path, &tf).await,
            "ok"
        );
        let stored: Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(path).unwrap()).unwrap();
        assert_eq!(stored["refresh_token"], "rotated-refresh");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connector_maintenance_failed_persistence_is_not_success() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let path = seed(home.path());
        let http = RefreshHttp::new(false);
        drop(crate::integrations::secure_store::lock(&path).unwrap());
        let dir = path.parent().unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let response = mint_from_user_grant(
            &ctx(home.path(), http.clone()),
            "google-drive",
            "google",
            "fixture@example.com",
            "drive",
        )
        .await;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            http.calls.load(Ordering::SeqCst),
            1,
            "the failure must be the commit after a successful refresh"
        );
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let stored: Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(path).unwrap()).unwrap();
        assert_eq!(stored["refresh_token"], "old-refresh");
    }

    #[tokio::test]
    async fn connector_maintenance_two_workers_do_not_reuse_a_rotating_grant() {
        let home = tempfile::tempdir().unwrap();
        let path = seed(home.path());
        let http = RefreshHttp::new(true);
        let first_ctx = ctx(home.path(), http.clone());
        let first = tokio::spawn(async move {
            mint_from_user_grant(
                &first_ctx,
                "google-drive",
                "google",
                "fixture@example.com",
                "drive",
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), http.entered.notified())
            .await
            .expect("first worker must reach refresh");
        let second_ctx = ctx(home.path(), http.clone());
        let second = tokio::spawn(async move {
            mint_from_user_grant(
                &second_ctx,
                "google-drive",
                "google",
                "fixture@example.com",
                "drive",
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        http.release.notify_one();
        assert_eq!(first.await.unwrap().status(), StatusCode::OK);
        assert_eq!(second.await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            http.calls.load(Ordering::SeqCst),
            1,
            "the second worker must re-read the committed fresh grant"
        );
        let stored: Value = serde_json::from_slice(&crate::integrations::secure_store::read_bytes(path).unwrap()).unwrap();
        assert_eq!(stored["refresh_token"], "rotated-refresh");
    }
}

#[cfg(test)]
mod slack_create_app_tests {
    #[test]
    fn the_manifest_link_carries_the_redirect_and_the_bot_scopes() {
        let redirect = "https://localhost:8824/api/connectors/slack/callback";
        let link = super::slack_create_app_url(redirect);
        let (base, query) = link.split_once("&manifest_json=").expect("manifest param");
        assert_eq!(base, "https://api.slack.com/apps?new_app=1");
        let bytes = query.as_bytes();
        let mut raw = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                raw.push(u8::from_str_radix(&query[i + 1..i + 3], 16).expect("hex escape"));
                i += 3;
            } else {
                raw.push(bytes[i]);
                i += 1;
            }
        }
        let decoded = String::from_utf8(raw).expect("utf-8");
        let manifest: serde_json::Value = serde_json::from_str(&decoded).expect("manifest is JSON");
        assert_eq!(manifest["oauth_config"]["redirect_urls"][0], redirect);
        let user = manifest["oauth_config"]["scopes"]["user"].as_array().unwrap();
        for scope in ["chat:write", "channels:history", "groups:history", "im:history", "search:read"] {
            assert!(user.iter().any(|s| s == scope), "user scope {scope} missing from {user:?}");
        }
        let bot = manifest["oauth_config"]["scopes"]["bot"].as_array().unwrap();
        for scope in ["channels:read", "chat:write", "channels:history", "im:history"] {
            assert!(bot.iter().any(|s| s == scope), "{scope} missing from {bot:?}");
        }
    }
}
