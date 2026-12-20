#!/usr/bin/env python3
"""
amux cloud gateway — auth + per-user container orchestration
Verifies Clerk JWTs, starts/stops Docker containers per user, reverse-proxies requests.
"""

import os, json, time, sqlite3, subprocess, threading, urllib.request, urllib.error, base64
import hmac, hashlib, secrets, re, ssl, socket, queue as _queue
from html import escape as _html_escape
from http.server import HTTPServer, BaseHTTPRequestHandler, ThreadingHTTPServer

# ── Config ────────────────────────────────────────────────────────────────────
CLERK_PUBLISHABLE_KEY = os.environ["CLERK_PUBLISHABLE_KEY"]
CLERK_SECRET_KEY      = os.environ["CLERK_SECRET_KEY"]
R2_ACCESS_KEY         = os.environ["R2_ACCESS_KEY"]
R2_SECRET_KEY         = os.environ["R2_SECRET_KEY"]
CF_ACCOUNT_ID         = os.environ["CF_ACCOUNT_ID"]
R2_ENDPOINT           = f"https://{CF_ACCOUNT_ID}.r2.cloudflarestorage.com"
R2_BUCKET             = "amux-cloud-users"
COOKIE_SECRET         = os.environ.get("COOKIE_SECRET", "")
if len(COOKIE_SECRET) < 16:
    # It signs every session and opens the admin routes, so a missing or short one is replaced by a random one: people
    # sign in again after a restart, and nobody can forge a session.
    print("[config] verdict=cookie_secret_missing: using a random one until COOKIE_SECRET is set", flush=True)
    COOKIE_SECRET = secrets.token_hex(32)
ANTHROPIC_API_KEY     = os.environ.get("ANTHROPIC_API_KEY", "")
POSTHOG_KEY           = os.environ.get("POSTHOG_KEY", "")
POSTHOG_HOST          = os.environ.get("POSTHOG_HOST", "https://us.i.posthog.com")
STRIPE_SECRET_KEY       = os.environ.get("STRIPE_SECRET_KEY", "")
STRIPE_WEBHOOK_SECRET   = os.environ.get("STRIPE_WEBHOOK_SECRET", "")
STRIPE_PRO_PRICE_ID     = os.environ.get("STRIPE_PRO_PRICE_ID", "")      # monthly
STRIPE_ANNUAL_PRICE_ID  = os.environ.get("STRIPE_ANNUAL_PRICE_ID", "")   # annual
STRIPE_PLATFORM_FEE_PRICE_ID = os.environ.get("STRIPE_PLATFORM_FEE_PRICE_ID", "")  # one-time onboarding fee
STRIPE_PLATFORM_PRICE_ID = os.environ.get("STRIPE_PLATFORM_PRICE_ID", "")          # $5k/mo platform plan (the only plan shown)
# NEVER PROVISION the ids in PROVISION_DENYLIST (SP-615 / MF-816). A conceded
# fraud dispute means the customer is being made whole via the chargeback, so
# provisioning Pro on their account — no matter what a webhook replays or an
# invoice re-sends — is the worst-ordered outcome (compute granted to an account
# we just refunded for fraud). Matched against the event's customer id AND its
# client_reference_id / org id, because a checkout keys on the ref and
# invoice.paid keys on the customer. A denied provision logs loudly; the
# downgrade branches are unaffected (setting free is always safe).
#
# The VALUES are customer PII (Stripe customer/sub ids, an internal user id) and
# this repo is PUBLIC, so they live ONLY in the host gateway.env as
# PROVISION_DENYLIST=cus_x,user_y,sub_z — never hardcoded here. Empty default
# means the committed code denies no one; the host env is the source of truth.
PROVISION_DENYLIST = set(filter(None,
    os.environ.get("PROVISION_DENYLIST", "").replace(" ", "").split(",")))
TRIAL_DAYS              = int(os.environ.get("TRIAL_DAYS", "7"))
TRIAL_BUDGET_USD        = float(os.environ.get("TRIAL_BUDGET_USD", "5"))  # default spend cap for provisioned trials
REFERRAL_BONUS_DAYS     = int(os.environ.get("REFERRAL_BONUS_DAYS", "7"))

PORT          = int(os.environ.get("GATEWAY_PORT", "8080"))
COMPOSE_TPL   = os.path.join(os.path.dirname(__file__), "../docker/docker-compose.template.yml")
LITESTREAM_YML= os.path.join(os.path.dirname(__file__), "../litestream/litestream.yml")
DATA_DIR      = os.environ.get("AMUX_CLOUD_DATA", "/var/amux/users")
DB_PATH       = os.environ.get("GATEWAY_DB", "/var/amux/gateway.db")
IDLE_SECONDS  = int(os.environ.get("IDLE_TIMEOUT", "259200"))  # 3 days
PORT_BASE     = 9000
COOKIE_MAX_AGE = 86400 * 7  # 7 days
# Signup is open — no passcode required
ADMIN_EMAILS    = set(e.strip() for e in os.environ.get("ADMIN_EMAILS", "").split(",") if e.strip())
# Public origin containers use to reach the Anthropic proxy on this gateway.
PROXY_PUBLIC_BASE = os.environ.get("AMUX_PROXY_BASE", "https://cloud.amux.io")
GATEWAY_LOG     = "/var/log/amux-gateway.log"

# ── The loopback hop to a workspace container ────────────────────────────────
# The python image ran `amux-server.py --no-tls` and spoke plain HTTP on this
# hop. The RUST image cannot: the rust server always serves TLS and answers a
# plain-HTTP request with a 301 to https://localhost:8822 — which, followed from
# the HOST, points at the host's own port 8822 and not at any container. So the
# scheme has to change WITH the image.
#
# It is an explicit switch and not a probe. A probe would have to distinguish
# "python container" from "rust container" per request, and the two are
# indistinguishable until you have already made the wrong call once; a switch is
# read once, logged at startup, and flipped by the same deploy that pushes the
# image. Set CONTAINER_SCHEME=https in /etc/amux/gateway.env (deploy-cloud.yml
# does this idempotently) as part of the rust cutover. Default stays `http` so a
# gateway deployed ahead of the image keeps the existing fleet working.
#
# Certificate verification is OFF on this hop by design: the cert is self-signed,
# minted per container into its own volume, and the connection never leaves
# loopback. The trust boundary is this gateway, which is also why the container
# runs with AMUX_AUTH_TOKEN=none.
CONTAINER_SCHEME = os.environ.get("CONTAINER_SCHEME", "http").strip().lower()
_CTR_SSL = ssl._create_unverified_context() if CONTAINER_SCHEME == "https" else None


def _ctr_url(port, path=""):
    """Base URL for a workspace container on the loopback hop."""
    return f"{CONTAINER_SCHEME}://127.0.0.1:{port}{path}"

# ── Starting HTML (shown while container boots) ──────────────────────────────
_STARTING_HTML = """<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Starting — amux cloud</title>
  <style>
    *, *::before, *::after { box-sizing: border-box; margin: 0; padding: 0; }
    body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
      background: #0a0a0a; color: #e5e5e5;
      min-height: 100vh; display: flex; align-items: center; justify-content: center;
      flex-direction: column; gap: 24px; }
    .logo { font-size: 1.4rem; font-weight: 700; color: #fff; }
    .logo span { color: #555; font-weight: 400; }
    .spinner { width: 32px; height: 32px; border: 3px solid #333; border-top-color: #888;
      border-radius: 50%; animation: spin 0.8s linear infinite; }
    @keyframes spin { to { transform: rotate(360deg); } }
    .msg { color: #888; font-size: 0.92rem; }
    .sub { color: #555; font-size: 0.78rem; }
  </style>
</head>
<body>
  <div class="logo">amux <span>cloud</span></div>
  <div class="spinner"></div>
  <div class="msg">Starting your workspace…</div>
  <div class="sub">This usually takes 10–20 seconds</div>
  <script>
    let checks = 0;
    (function poll() {
      checks++;
      if (checks > 60) {
        document.querySelector('.msg').textContent = 'Taking longer than expected…';
        document.querySelector('.sub').innerHTML = '<a href="/" style="color:#a78bfa;">Retry</a>';
        return;
      }
      setTimeout(() => {
        fetch('/api/sessions', { credentials: 'same-origin' })
          .then(r => { if (r.ok) location.reload(); else poll(); })
          .catch(() => poll());
      }, 3000);
    })();
  </script>
</body>
</html>"""

# ── Login HTML ─────────────────────────────────────────────────────────────────
_LOGIN_HTML = """<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>amux cloud</title>
  <style>
    *, *::before, *::after { box-sizing: border-box; margin: 0; padding: 0; }
    body {
      font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
      background: #0a0a0a; color: #e5e5e5;
      min-height: 100vh; display: flex; flex-direction: column;
      align-items: center; justify-content: center; gap: 28px;
    }
    .logo { font-size: 1.4rem; font-weight: 700; letter-spacing: -0.5px; color: #fff; }
    .logo span { color: #999; font-weight: 400; }
    #clerk-root { min-width: 320px; }
    #status { color: #bbb; font-size: 0.85rem; min-height: 1.2em; text-align: center; }
    #status.error { color: #f87171; }
    .spinner {
      width: 18px; height: 18px;
      border: 2px solid #333; border-top-color: #aaa;
      border-radius: 50%; animation: spin 0.7s linear infinite;
      margin: 0 auto;
    }
    @keyframes spin { to { transform: rotate(360deg); } }
    .retry-btn {
      background: #333; color: #e5e5e5; border: 1px solid #555; border-radius: 8px;
      padding: 8px 20px; font-size: 0.85rem; cursor: pointer; margin-top: 12px;
    }
    .retry-btn:hover { background: #444; }
    .promo-toggle { color: #aaa; font-size: 0.82rem; cursor: pointer; text-decoration: underline; text-decoration-color: #555; text-underline-offset: 3px; }
    .promo-toggle:hover { color: #ccc; }
    .promo-box { display: none; margin-top: 4px; }
    .promo-box.open { display: flex; }
    .promo-input {
      background: #1a1a1a; border: 1px solid #333; border-radius: 8px; color: #e5e5e5;
      padding: 8px 12px; font-size: 0.85rem; flex: 1; outline: none;
    }
    .promo-input:focus { border-color: #555; }
    .promo-input::placeholder { color: #555; }
    .promo-apply {
      background: #333; color: #e5e5e5; border: 1px solid #555; border-radius: 8px;
      padding: 8px 14px; font-size: 0.85rem; cursor: pointer; margin-left: 6px; white-space: nowrap;
    }
    .promo-apply:hover { background: #444; }
    .promo-msg { font-size: 0.8rem; margin-top: 4px; min-height: 1.2em; }
    .promo-msg.ok { color: #34d399; }
    .promo-msg.err { color: #f87171; }
    /* Clerk contrast overrides */
    .cl-card { border: 1px solid #666 !important; background: #1e1e38 !important; box-shadow: 0 0 40px rgba(100,90,180,0.08) !important; }
    .cl-socialButtonsBlockButton { color: #fff !important; border-color: #666 !important; }
    .cl-socialButtonsBlockButtonText { color: #fff !important; }
    .cl-socialButtonsBlockButtonArrow { color: #fff !important; }
    .cl-headerTitle { color: #fff !important; }
    .cl-headerSubtitle { color: #ddd !important; }
    .cl-dividerText { color: #ccc !important; }
    .cl-dividerLine { border-color: #555 !important; }
    .cl-formFieldLabel { color: #f0f0f0 !important; }
    .cl-formFieldHintText { color: #bbb !important; }
    .cl-formFieldInput { background: #141430 !important; color: #f0f0f0 !important; border-color: #555 !important; }
    .cl-formFieldInput::placeholder { color: #999 !important; }
    .cl-footerActionText { color: #ddd !important; }
    .cl-footerActionLink { color: #b5a8f5 !important; }
    .cl-footerPages { color: #ccc !important; }
    .cl-footerPagesLink { color: #ccc !important; }
  </style>
</head>
<body>
  <div class="logo">amux <span>cloud</span></div>
  <div id="clerk-root"></div>
  <div id="passcode-root" style="display:none;"></div>
  <div id="status"></div>
  <div style="margin-top:12px;text-align:center;">
    <span class="promo-toggle" onclick="document.getElementById('promo-box').classList.toggle('open')">Have a promo code?</span>
    <div id="promo-box" class="promo-box" style="gap:6px;align-items:center;max-width:320px;margin:8px auto 0;">
      <input id="promo-input" class="promo-input" type="text" placeholder="Enter promo code" autocomplete="off">
      <button class="promo-apply" onclick="applyPromo()">Apply</button>
    </div>
    <div id="promo-msg" class="promo-msg"></div>
  </div>
  <a href="https://apps.apple.com/us/app/amux-agent-multiplexer/id6760410435" target="_blank" rel="noopener" style="display:inline-flex;align-items:center;gap:6px;color:#aaa;font-size:0.82rem;text-decoration:none;margin-top:8px;">
    <svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor"><path d="M18.71 19.5c-.83 1.24-1.71 2.45-3.05 2.47-1.34.03-1.77-.79-3.29-.79-1.53 0-2 .77-3.27.82-1.31.05-2.3-1.32-3.14-2.53C4.25 17 2.94 12.45 4.7 9.39c.87-1.52 2.43-2.48 4.12-2.51 1.28-.02 2.5.87 3.29.87.78 0 2.26-1.07 3.8-.91.65.03 2.47.26 3.64 1.98-.09.06-2.17 1.28-2.15 3.81.03 3.02 2.65 4.03 2.68 4.04-.03.07-.42 1.44-1.38 2.83M13 3.5c.73-.83 1.94-1.46 2.94-1.5.13 1.17-.34 2.35-1.04 3.19-.69.85-1.83 1.51-2.95 1.42-.15-1.15.41-2.35 1.05-3.11z"/></svg>
    Get the iOS App
  </a>
  <div id="self-host-back" style="display:none;margin-top:24px;">
    <a href="#" id="self-host-link" style="color:#aaa;font-size:0.82rem;text-decoration:underline;text-decoration-color:#555;text-underline-offset:3px;">Back to self-hosted</a>
  </div>
  <script>
    // Show "back to self-hosted" if user has amux_connections in localStorage
    try {
      const conns = JSON.parse(localStorage.getItem('amux_connections') || '[]');
      const selfHosted = conns.find(c => c.url && !c.url.includes('cloud.amux.io'));
      if (selfHosted) {
        const el = document.getElementById('self-host-back');
        const link = document.getElementById('self-host-link');
        el.style.display = '';
        link.href = selfHosted.url;
        link.textContent = 'Back to ' + (selfHosted.name || selfHosted.url);
      }
    } catch(e) {}
  </script>
  <script>
    const PK = '__CLERK_PK__';
    let exchanging = false;
    const POST_LOGIN_REDIRECT = '__POST_LOGIN_REDIRECT__';

    function setStatus(msg, isError) {
      const el = document.getElementById('status');
      el.className = isError ? 'error' : '';
      el.textContent = msg;
    }

    function showError(msg) {
      const clerkEl = document.getElementById('clerk-root');
      clerkEl.innerHTML = '';
      setStatus(msg, true);
      // Show retry button
      let btn = document.getElementById('retry-btn');
      if (!btn) {
        btn = document.createElement('button');
        btn.id = 'retry-btn';
        btn.className = 'retry-btn';
        btn.textContent = 'Try Again';
        btn.onclick = () => { window.location.reload(); };
        document.getElementById('status').after(btn);
      }
      btn.style.display = '';
    }

    function hideRetry() {
      const btn = document.getElementById('retry-btn');
      if (btn) btn.style.display = 'none';
    }

    async function applyPromo() {
      const input = document.getElementById('promo-input');
      const msg = document.getElementById('promo-msg');
      const code = input.value.trim();
      if (!code) { msg.className = 'promo-msg err'; msg.textContent = 'Enter a code'; return; }
      // If user is logged in, apply immediately; otherwise store for after login
      try {
        const res = await fetch('/api/gateway/promo', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ code })
        });
        if (res.status === 401) {
          // Not logged in yet — save for after login
          localStorage.setItem('amux_promo', code);
          msg.className = 'promo-msg ok';
          msg.textContent = 'Code saved \\u2014 it will be applied after you sign in.';
          return;
        }
        const d = await res.json().catch(() => ({}));
        if (res.ok) {
          msg.className = 'promo-msg ok';
          msg.textContent = 'Applied! +' + d.bonus_days + ' bonus days added.';
          localStorage.removeItem('amux_promo');
        } else {
          msg.className = 'promo-msg err';
          msg.textContent = d.error || 'Failed to apply code';
        }
      } catch(e) {
        msg.className = 'promo-msg err';
        msg.textContent = 'Network error \\u2014 try again';
      }
    }
    // Enter key applies promo
    document.getElementById('promo-input').addEventListener('keydown', e => { if (e.key === 'Enter') applyPromo(); });
    // Pre-fill from URL param ?promo=CODE
    (function() {
      const p = new URLSearchParams(location.search).get('promo');
      if (p) {
        document.getElementById('promo-box').classList.add('open');
        document.getElementById('promo-input').value = p;
      }
    })();

    async function exchangeAndRedirect() {
      if (exchanging) return;
      exchanging = true;
      hideRetry();
      const clerkEl = document.getElementById('clerk-root');
      clerkEl.innerHTML = '<div class="spinner"></div>';
      setStatus('Starting your workspace\u2026');
      try {
        const token = await window.Clerk.session.getToken();
        if (!token) throw new Error('No session token \u2014 please sign in again.');
        const email = window.Clerk.user?.primaryEmailAddress?.emailAddress || '';
        const res = await fetch('/api/cloud-auth', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ token, email })
        });
        if (res.ok) {
          // Apply pending promo code after login
          const pending = localStorage.getItem('amux_promo');
          if (pending) {
            localStorage.removeItem('amux_promo');
            try {
              const pr = await fetch('/api/gateway/promo', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ code: pending })
              });
              const pd = await pr.json().catch(() => ({}));
              if (pr.ok) console.log('[promo] applied ' + pending + ': +' + pd.bonus_days + ' days');
            } catch(_) {}
          }
          window.location.replace(POST_LOGIN_REDIRECT || '/');
        } else {
          const d = await res.json().catch(() => ({}));
          exchanging = false;
          showError('Auth failed: ' + (d.error || 'status ' + res.status));
        }
      } catch (e) {
        exchanging = false;
        showError(e.message || 'Connection error');
      }
    }

    // In WKWebView/PWA, window.open popups silently fail (Clerk OAuth uses popups).
    // Override to navigate in-place — OAuth callback will redirect back here.
    // Also hide Google OAuth button — Google blocks sign-in from embedded webviews.
    (function() {
      const isNative = /AmuxApp/.test(navigator.userAgent);
      const isStandalone = window.navigator.standalone === true || window.matchMedia('(display-mode: standalone)').matches;
      const isIOSWebView = /iPhone|iPad/.test(navigator.userAgent) && !/Safari\//.test(navigator.userAgent);
      if (isNative || isStandalone || isIOSWebView) {
        window._origOpen = window.open;
        window.open = function(url) {
          if (url) window.location.href = url;
          return null;
        };
        // Hide Google OAuth (blocked in embedded webviews by Google policy)
        const style = document.createElement('style');
        style.textContent = '.cl-socialButtonsIconButton__google, .cl-socialButtonsBlockButton__google { display: none !important; }';
        document.head.appendChild(style);
      }
    })();

    const _clerkAppearance = {
      variables: {
        colorBackground: '#1c1c2e',
        colorText: '#f5f5f5',
        colorTextSecondary: '#d4d4d4',
        colorPrimary: '#a99cf0',
        colorInputBackground: '#14142a',
        colorInputText: '#f5f5f5',
        borderRadius: '8px',
      },
      elements: {
        socialButtonsBlockButton: { color: '#e0e0e0', borderColor: '#3a3a5c' },
        headerSubtitle: { color: '#d4d4d4' },
        dividerText: { color: '#bbb' },
        dividerLine: { borderColor: '#3a3a5c' },
        footerActionText: { color: '#ccc' },
        footerActionLink: { color: '#a99cf0' },
        formFieldLabel: { color: '#e0e0e0' },
        card: { borderColor: '#3a3a5c', border: '1px solid #3a3a5c' },
      },
    };

    function mountSignIn() {
      const isSignUp = location.pathname.startsWith('/sign-up');
      if (isSignUp) {
        window.Clerk.mountSignUp(document.getElementById('clerk-root'), {
          routing: 'path', path: '/sign-up',
          signInUrl: '/sign-in',
          appearance: _clerkAppearance,
        });
      } else {
        window.Clerk.mountSignIn(document.getElementById('clerk-root'), {
          routing: 'path', path: '/sign-in',
          signUpUrl: '/sign-up',
          appearance: _clerkAppearance,
        });
      }
      window.Clerk.addListener(({ user }) => {
        if (user && !exchanging) exchangeAndRedirect();
      });
    }

    const s = document.createElement('script');
    s.setAttribute('data-clerk-publishable-key', PK);
    s.src = 'https://cdn.jsdelivr.net/npm/@clerk/clerk-js@5/dist/clerk.browser.js';
    s.onerror = () => showError('Failed to load auth library. Check your connection.');
    s.onload = async () => {
      try {
        if (!window.Clerk) { showError('Auth library failed to initialize.'); return; }
        await window.Clerk.load({ signInUrl: '/sign-in', signUpUrl: '/sign-up' });
        hideRetry();
        setStatus('');
        // If redirected from logout, sign out of Clerk too
        if (new URLSearchParams(location.search).has('logout') && window.Clerk.user) {
          await window.Clerk.signOut();
        }
        if (window.Clerk.user) { await exchangeAndRedirect(); return; }
        mountSignIn();
      } catch(e) {
        console.warn('[clerk] init error:', e.message);
        // Clerk throws authorization_invalid when session is stale —
        // clear local state and retry with a fresh sign-in form.
        try { await window.Clerk.signOut(); } catch(_) {}
        try {
          mountSignIn();
          setStatus('Session expired \u2014 please sign in again.', true);
        } catch(e2) {
          showError('Sign-in failed: ' + (e.message || 'unknown error'));
        }
      }
    };
    document.head.appendChild(s);
  </script>
</body>
</html>"""

# ── Upgrade HTML (trial expired) ───────────────────────────────────────────────
_UPGRADE_HTML = """<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Upgrade — amux cloud</title>
  <style>
    *, *::before, *::after { box-sizing: border-box; margin: 0; padding: 0; }
    body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
      background: #0a0a0a; color: #e5e5e5;
      min-height: 100vh; display: flex; align-items: center; justify-content: center; }
    .wrap { max-width: 480px; width: 90%; text-align: center; }
    .logo { font-size: 1.4rem; font-weight: 700; color: #fff; margin-bottom: 32px; }
    .logo span { color: #555; font-weight: 400; }
    h1 { font-size: 1.3rem; margin-bottom: 8px; }
    p { color: #888; font-size: 0.88rem; margin-bottom: 28px; line-height: 1.5; }
    .plans { display: flex; flex-direction: column; gap: 12px; margin-bottom: 24px; }
    .plan { background: #1a1a1a; border: 1px solid #333; border-radius: 12px; padding: 20px;
      text-align: left; }
    .plan.featured { border-color: #7c6fcd; }
    .plan h3 { font-size: 1rem; margin-bottom: 4px; }
    .plan .price { color: #aaa; font-size: 0.82rem; margin-bottom: 12px; }
    .plan .save { color: #3fb950; font-size: 0.75rem; font-weight: 600; }
    .plan .features { color: #888; font-size: 0.78rem; margin-bottom: 14px; }
    .btn { display: inline-block; background: #7c6fcd; color: #fff; border: none;
      border-radius: 8px; padding: 10px 24px; font-size: 0.9rem; font-weight: 600;
      cursor: pointer; width: 100%; }
    .btn:hover { background: #9b8ee0; }
    .logout { color: #555; font-size: 0.78rem; margin-top: 16px; }
    .logout a { color: #888; text-decoration: underline; text-underline-offset: 3px; }
    #error { color: #f87171; font-size: 0.82rem; margin-top: 8px; min-height: 1.2em; }
  </style>
</head>
<body>
  <div class="wrap">
    <div class="logo">amux <span>cloud</span></div>
    <h1>Your free trial has ended</h1>
    <p>Subscribe to keep using your workspace. All your sessions and data are safe.</p>
    <div class="plans">
      <div class="plan featured">
        <h3>amux Platform</h3>
        <div class="price">$5,000/month</div>
        <div class="features">
          Production-grade sessions &middot; Dedicated isolated machine<br>
          Support &amp; maintenance &middot; Ongoing workflow creation and teaching
        </div>
        <button class="btn" onclick="checkout('platform')">Talk to us &amp; get started</button>
      </div>
    </div>
    <div id="error"></div>
    <div class="logout"><a href="/api/cloud-logout">Log out</a></div>
  </div>
  <script>
    let _checkingOut = false;
    async function checkout(billing) {
      if (_checkingOut) return;   // in-flight guard: a rapid double-click or retry
      _checkingOut = true;        // loop otherwise fires N POSTs -> N Stripe sessions
      document.getElementById('error').textContent = '';
      try {
        const r = await fetch('/api/stripe/checkout', {
          method: 'POST', headers: {'Content-Type':'application/json'},
          body: JSON.stringify({ billing })
        });
        const d = await r.json();
        if (d.url) { location.href = d.url; return; }  // success navigates away; leave guard set
        document.getElementById('error').textContent = d.error || 'Failed to start checkout';
      } catch(e) { document.getElementById('error').textContent = 'Connection error'; }
      _checkingOut = false;       // reset only on failure, so the user can retry
    }
  </script>
</body>
</html>"""

# ── Budget exceeded HTML (trial spend cap hit) ────────────────────────────────
_BUDGET_HTML = """<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Upgrade — amux cloud</title>
  <style>
    *, *::before, *::after { box-sizing: border-box; margin: 0; padding: 0; }
    body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
      background: #0a0a0a; color: #e5e5e5;
      min-height: 100vh; display: flex; align-items: center; justify-content: center; }
    .wrap { max-width: 520px; width: 90%; text-align: center; padding: 32px 0; }
    .logo { font-size: 1.4rem; font-weight: 700; color: #fff; margin-bottom: 28px; }
    .logo span { color: #555; font-weight: 400; }
    h1 { font-size: 1.3rem; margin-bottom: 8px; }
    .meter { background: #1a1a1a; border: 1px solid #333; border-radius: 10px;
      padding: 14px 18px; margin: 0 auto 20px; max-width: 340px; }
    .meter .nums { font-size: 1.3rem; font-weight: 700; color: #f0b429; }
    .meter .lbl { color: #888; font-size: 0.78rem; margin-top: 2px; }
    p.sub { color: #888; font-size: 0.88rem; margin-bottom: 24px; line-height: 1.5; }
    .pitch { background: #14142a; border: 1px solid #3a3a5c; border-radius: 12px;
      padding: 20px; text-align: left; margin-bottom: 20px; }
    .pitch h3 { font-size: 0.95rem; margin-bottom: 10px; color: #c4b5fd; }
    .pitch ul { list-style: none; }
    .pitch li { color: #bbb; font-size: 0.84rem; padding: 5px 0 5px 24px; position: relative; }
    .pitch li::before { content: '✓'; position: absolute; left: 4px; color: #3fb950; font-weight: 700; }
    .btn { display: inline-block; background: #7c6fcd; color: #fff; border: none;
      border-radius: 8px; padding: 12px 24px; font-size: 0.95rem; font-weight: 600;
      cursor: pointer; width: 100%; margin-bottom: 10px; min-height: 44px; }
    .btn:hover { background: #9b8ee0; }
    .btn.alt { background: #26263e; border: 1px solid #3a3a5c; }
    .btn.alt:hover { background: #32324e; }
    .fee-note { color: #666; font-size: 0.75rem; margin-top: 6px; }
    .logout { color: #555; font-size: 0.78rem; margin-top: 16px; }
    .logout a { color: #888; text-decoration: underline; text-underline-offset: 3px; }
    #error { color: #f87171; font-size: 0.82rem; margin-top: 8px; min-height: 1.2em; }
  </style>
</head>
<body>
  <div class="wrap">
    <div class="logo">amux <span>cloud</span></div>
    <h1>Your trial budget is used up</h1>
    <div class="meter">
      <div class="nums">$__SPENT__ of $__BUDGET__</div>
      <div class="lbl">agent usage this trial</div>
    </div>
    <p class="sub">Your workspace and all your sessions are safe. Upgrade to keep your agents running.</p>
    <div class="pitch">
      <h3>What you get when you upgrade</h3>
      <ul>
        <li>Your sessions made production-grade, with our team onboarding you</li>
        <li>A dedicated, isolated machine for your workloads</li>
        <li>Support and maintenance from the amux team</li>
        <li>Ongoing workflow creation, tuning, and teaching</li>
      </ul>
    </div>
    <div class="meter" style="margin-bottom:18px;">
      <div class="nums">$5,000/month</div>
      <div class="lbl">amux Platform</div>
    </div>
    <button class="btn" onclick="checkout('platform')">Talk to us &amp; get started</button>
    <div class="fee-note">Includes a one-time implementation &amp; enablement engagement.</div>
    <div id="error"></div>
    <div class="logout"><a href="/api/cloud-logout">Log out</a></div>
  </div>
  <script>
    let _checkingOut = false;
    async function checkout(billing) {
      if (_checkingOut) return;   // in-flight guard: a rapid double-click or retry
      _checkingOut = true;        // loop otherwise fires N POSTs -> N Stripe sessions
      document.getElementById('error').textContent = '';
      try {
        const r = await fetch('/api/stripe/checkout', {
          method: 'POST', headers: {'Content-Type':'application/json'},
          body: JSON.stringify({ billing: billing, platform_fee: true })
        });
        const d = await r.json();
        if (d.url) { location.href = d.url; return; }  // success navigates away; leave guard set
        document.getElementById('error').textContent = d.error || 'Failed to start checkout';
      } catch(e) { document.getElementById('error').textContent = 'Connection error'; }
      _checkingOut = false;       // reset only on failure, so the user can retry
    }
  </script>
</body>
</html>"""

# ── Referral page HTML ─────────────────────────────────────────────────────────
_REFERRAL_HTML = """<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Refer & Earn — amux cloud</title>
  <style>
    *, *::before, *::after { box-sizing: border-box; margin: 0; padding: 0; }
    body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
      background: #0a0a0a; color: #e5e5e5;
      min-height: 100vh; display: flex; align-items: center; justify-content: center; }
    .wrap { max-width: 520px; width: 90%; }
    .logo { font-size: 1.4rem; font-weight: 700; color: #fff; margin-bottom: 32px; text-align: center; }
    .logo span { color: #555; font-weight: 400; }
    h1 { font-size: 1.5rem; margin-bottom: 8px; text-align: center; }
    .sub { color: #888; font-size: 0.88rem; margin-bottom: 32px; line-height: 1.5; text-align: center; }
    .reward { background: #1a1a2e; border: 1px solid #333; border-radius: 12px; padding: 20px;
      text-align: center; margin-bottom: 24px; }
    .reward .big { font-size: 2rem; font-weight: 700; color: #a78bfa; }
    .reward .label { color: #888; font-size: 0.82rem; margin-top: 4px; }
    .link-box { background: #111; border: 1px solid #333; border-radius: 8px; padding: 12px 14px;
      display: flex; align-items: center; gap: 10px; margin-bottom: 24px; }
    .link-box input { flex: 1; background: none; border: none; color: #e5e5e5; font-size: 0.88rem;
      font-family: monospace; outline: none; }
    .link-box button { background: #7c6fcd; color: #fff; border: none; border-radius: 6px;
      padding: 8px 16px; font-size: 0.82rem; font-weight: 600; cursor: pointer; white-space: nowrap; }
    .link-box button:hover { background: #9b8ee0; }
    .stats { display: flex; gap: 16px; margin-bottom: 24px; }
    .stat { flex: 1; background: #111; border: 1px solid #222; border-radius: 8px; padding: 14px;
      text-align: center; }
    .stat .num { font-size: 1.4rem; font-weight: 700; color: #fff; }
    .stat .lbl { color: #666; font-size: 0.75rem; margin-top: 2px; }
    .referrals-list { margin-top: 16px; }
    .referrals-list h3 { font-size: 0.9rem; color: #888; margin-bottom: 10px; }
    .ref-row { display: flex; justify-content: space-between; padding: 8px 0;
      border-bottom: 1px solid #1a1a1a; font-size: 0.82rem; }
    .ref-email { color: #ccc; }
    .ref-date { color: #555; }
    .back { text-align: center; margin-top: 20px; }
    .back a { color: #888; font-size: 0.82rem; text-decoration: underline; text-underline-offset: 3px; }
  </style>
</head>
<body>
  <div class="wrap">
    <div class="logo">amux <span>cloud</span></div>
    <h1>Refer friends, earn free days</h1>
    <div class="sub">Share your link. When someone signs up, you both get <strong>__BONUS_DAYS__ extra days</strong> of free cloud usage.</div>
    <div class="reward">
      <div class="big" id="bonus-days">—</div>
      <div class="label">bonus days earned</div>
    </div>
    <div class="link-box">
      <input id="ref-url" readonly value="loading...">
      <button onclick="copy()">Copy link</button>
    </div>
    <div class="stats">
      <div class="stat"><div class="num" id="ref-count">—</div><div class="lbl">referrals</div></div>
      <div class="stat"><div class="num" id="bonus-per">__BONUS_DAYS__</div><div class="lbl">days per referral</div></div>
    </div>
    <div class="referrals-list" id="ref-list"></div>
    <div class="back"><a href="/">← Back to dashboard</a></div>
  </div>
  <script>
    fetch('/api/gateway/referral').then(r=>r.json()).then(d=>{
      document.getElementById('ref-url').value = d.referral_url || '';
      document.getElementById('ref-count').textContent = d.referrals_count;
      document.getElementById('bonus-days').textContent = d.bonus_days_earned;
    });
    fetch('/api/gateway/referrals').then(r=>r.json()).then(d=>{
      if (!d.referrals || !d.referrals.length) return;
      var h = '<h3>Your referrals</h3>';
      d.referrals.forEach(function(r) {
        var dt = new Date(r.created_at * 1000).toLocaleDateString();
        h += '<div class="ref-row"><span class="ref-email">' + (r.email||'user') + '</span><span class="ref-date">' + dt + '</span></div>';
      });
      document.getElementById('ref-list').innerHTML = h;
    });
    function copy() {
      var inp = document.getElementById('ref-url');
      inp.select(); navigator.clipboard.writeText(inp.value).then(function(){
        var btn = inp.nextElementSibling;
        btn.textContent = 'Copied!'; setTimeout(function(){ btn.textContent = 'Copy link'; }, 1500);
      });
    }
  </script>
</body>
</html>"""

# ── Invite accept HTML ─────────────────────────────────────────────────────────
_INVITE_ACCEPT_HTML = """<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Join workspace — amux</title>
  <style>
    *, *::before, *::after { box-sizing: border-box; margin: 0; padding: 0; }
    body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
      background: #0a0a0a; color: #e5e5e5;
      min-height: 100vh; display: flex; align-items: center; justify-content: center; }
    .card { background: #1a1a1a; border: 1px solid #333; border-radius: 12px;
      padding: 40px; max-width: 420px; width: 90%; text-align: center; }
    h1 { font-size: 1.3rem; margin-bottom: 8px; }
    .owner { color: #a78bfa; font-weight: 600; font-size: 1.1rem; margin-bottom: 14px; }
    p { color: #888; font-size: 0.88rem; margin-bottom: 28px; line-height: 1.5; }
    .btn { display: inline-block; background: #a78bfa; color: #000; border: none;
      border-radius: 8px; padding: 12px 32px; font-size: 1rem; font-weight: 600;
      cursor: pointer; width: 100%; }
    .btn:hover { background: #c4b5fd; }
    .note { font-size: 0.72rem; color: #555; margin-top: 14px; }
    form { margin: 0; }
  </style>
</head>
<body>
  <div class="card">
    <h1>You've been invited to</h1>
    <div class="owner">__OWNER_EMAIL__</div>
    <p>Accept to view their sessions, board, and files.<br>
       You can switch back to your own workspace anytime from Settings.</p>
    <form action="/api/gateway/invite/__TOKEN__/accept" method="POST">
      <button class="btn" type="submit">Accept Invitation</button>
    </form>
    <div class="note">This invite expires in 7 days.</div>
  </div>
</body>
</html>"""

# ── DB ────────────────────────────────────────────────────────────────────────
_db_lock = threading.Lock()

def get_db():
    conn = sqlite3.connect(DB_PATH, check_same_thread=False)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA journal_mode=WAL")
    conn.executescript("""
        CREATE TABLE IF NOT EXISTS users (
            id          TEXT PRIMARY KEY,
            email       TEXT,
            plan        TEXT NOT NULL DEFAULT 'free',
            port        INTEGER UNIQUE,
            created_at  INTEGER NOT NULL,
            last_seen   INTEGER NOT NULL,
            stripe_customer_id TEXT,
            stripe_subscription_id TEXT
        );
    """)
    # Migrate: add stripe columns if missing
    try:
        conn.execute("SELECT stripe_customer_id FROM users LIMIT 1")
    except sqlite3.OperationalError:
        conn.execute("ALTER TABLE users ADD COLUMN stripe_customer_id TEXT")
        conn.execute("ALTER TABLE users ADD COLUMN stripe_subscription_id TEXT")
        conn.commit()
    try:
        conn.execute("SELECT trial_ends_at FROM users LIMIT 1")
    except sqlite3.OperationalError:
        conn.execute("ALTER TABLE users ADD COLUMN trial_ends_at INTEGER")
        conn.commit()
    conn.executescript("""
        CREATE TABLE IF NOT EXISTS waitlist (
            id    INTEGER PRIMARY KEY AUTOINCREMENT,
            email TEXT NOT NULL UNIQUE,
            ts    INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS orgs (
            id              TEXT PRIMARY KEY,
            name            TEXT NOT NULL,
            slug            TEXT UNIQUE,
            owner_id        TEXT NOT NULL,
            port            INTEGER UNIQUE,
            plan            TEXT NOT NULL DEFAULT 'free',
            stripe_customer_id TEXT,
            stripe_subscription_id TEXT,
            trial_ends_at   INTEGER,
            api_key         TEXT,
            created_at      INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS org_memberships (
            org_id      TEXT NOT NULL,
            user_id     TEXT NOT NULL,
            role        TEXT NOT NULL DEFAULT 'member',
            joined_at   INTEGER NOT NULL,
            PRIMARY KEY (org_id, user_id)
        );
        CREATE TABLE IF NOT EXISTS org_invites (
            token       TEXT PRIMARY KEY,
            org_id      TEXT NOT NULL,
            email       TEXT,
            role        TEXT NOT NULL DEFAULT 'member',
            created_at  INTEGER NOT NULL,
            expires_at  INTEGER NOT NULL,
            used_at     INTEGER,
            used_by     TEXT
        );
        CREATE TABLE IF NOT EXISTS tunnel_tokens (
            token       TEXT PRIMARY KEY,
            org_id      TEXT NOT NULL,
            email       TEXT,
            label       TEXT,
            created_at  INTEGER NOT NULL,
            last_used   INTEGER
        );
    """)
    # ── Migrate: user-as-org → proper orgs table ──
    # If users still have port column and orgs table is empty, migrate
    try:
        has_port = conn.execute("SELECT port FROM users LIMIT 1").fetchone()
    except sqlite3.OperationalError:
        has_port = None
    if has_port is not None:
        org_count = conn.execute("SELECT COUNT(*) FROM orgs").fetchone()[0]
        if org_count == 0:
            # Migrate each user to a personal org (org.id = user.id)
            rows = conn.execute("SELECT id, email, plan, port, created_at, stripe_customer_id, stripe_subscription_id, trial_ends_at FROM users WHERE port IS NOT NULL").fetchall()
            for r in rows:
                conn.execute(
                    "INSERT OR IGNORE INTO orgs (id, name, slug, owner_id, port, plan, stripe_customer_id, stripe_subscription_id, trial_ends_at, created_at) "
                    "VALUES (?,?,?,?,?,?,?,?,?,?)",
                    (r["id"], r["email"] or r["id"], None, r["id"], r["port"], r["plan"],
                     r["stripe_customer_id"], r["stripe_subscription_id"],
                     r["trial_ends_at"], r["created_at"]))
                conn.execute(
                    "INSERT OR IGNORE INTO org_memberships (org_id, user_id, role, joined_at) VALUES (?,?,?,?)",
                    (r["id"], r["id"], "owner", r["created_at"]))
            # Migrate old org_members → org_memberships
            try:
                old_members = conn.execute("SELECT owner_id, member_id, joined_at FROM org_members").fetchall()
                for m in old_members:
                    conn.execute(
                        "INSERT OR IGNORE INTO org_memberships (org_id, user_id, role, joined_at) VALUES (?,?,?,?)",
                        (m["owner_id"], m["member_id"], "member", m["joined_at"]))
            except sqlite3.OperationalError:
                pass  # org_members table doesn't exist
            # Migrate old org_invites: owner_id → org_id
            try:
                old_invites = conn.execute("SELECT token, owner_id, email, created_at, expires_at, used_at, used_by FROM org_invites WHERE 1").fetchall()
                # Re-insert with org_id field (already created with new schema, but may have old data)
                for inv in old_invites:
                    try:
                        conn.execute("UPDATE org_invites SET org_id=? WHERE token=?", (inv["owner_id"], inv["token"]))
                    except sqlite3.OperationalError:
                        pass
            except (sqlite3.OperationalError, KeyError):
                pass
            conn.commit()
            print(f"[db] migrated {len(rows)} users to orgs table", flush=True)
    # Migrate: add api_key column if missing
    try:
        conn.execute("SELECT api_key FROM orgs LIMIT 1")
    except sqlite3.OperationalError:
        conn.execute("ALTER TABLE orgs ADD COLUMN api_key TEXT")
        conn.commit()
    # Migrate: budget columns (spend caps for provisioned trials)
    try:
        conn.execute("SELECT budget_usd FROM orgs LIMIT 1")
    except sqlite3.OperationalError:
        conn.execute("ALTER TABLE orgs ADD COLUMN budget_usd REAL")
        conn.execute("ALTER TABLE orgs ADD COLUMN spend_usd REAL NOT NULL DEFAULT 0")
        conn.execute("ALTER TABLE orgs ADD COLUMN spend_checked_at INTEGER")
        conn.commit()
    # Migrate: add org_id + role columns to org_invites if missing (old schema had owner_id)
    try:
        conn.execute("SELECT org_id FROM org_invites LIMIT 1")
    except sqlite3.OperationalError:
        try:
            conn.execute("ALTER TABLE org_invites ADD COLUMN org_id TEXT NOT NULL DEFAULT ''")
        except sqlite3.OperationalError:
            pass
        try:
            conn.execute("ALTER TABLE org_invites ADD COLUMN role TEXT NOT NULL DEFAULT 'member'")
        except sqlite3.OperationalError:
            pass
        # Backfill org_id from owner_id
        try:
            conn.execute("UPDATE org_invites SET org_id = owner_id WHERE org_id = ''")
        except sqlite3.OperationalError:
            pass
        conn.commit()
    # Backfill trial_ends_at for existing free orgs that don't have one
    conn.execute(
        "UPDATE orgs SET trial_ends_at = created_at + ? WHERE plan = 'free' AND trial_ends_at IS NULL",
        (TRIAL_DAYS * 86400,))
    conn.execute(
        "UPDATE users SET trial_ends_at = created_at + ? WHERE plan = 'free' AND trial_ends_at IS NULL",
        (TRIAL_DAYS * 86400,))
    conn.commit()
    # ── Referral program ──
    conn.execute("""
        CREATE TABLE IF NOT EXISTS referrals (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            referrer_id TEXT NOT NULL,
            referee_id  TEXT NOT NULL UNIQUE,
            code        TEXT NOT NULL,
            created_at  INTEGER NOT NULL,
            rewarded_at INTEGER
        )
    """)
    try:
        conn.execute("SELECT referral_code FROM users LIMIT 1")
    except sqlite3.OperationalError:
        conn.execute("ALTER TABLE users ADD COLUMN referral_code TEXT")
        conn.commit()
    # Backfill referral codes for existing users
    import secrets as _secrets
    for row in conn.execute("SELECT id FROM users WHERE referral_code IS NULL"):
        conn.execute("UPDATE users SET referral_code=? WHERE id=?",
                     (_secrets.token_urlsafe(6), row["id"]))
    conn.commit()
    # ── Promo codes ──
    conn.execute("""
        CREATE TABLE IF NOT EXISTS promo_codes (
            code        TEXT PRIMARY KEY,
            bonus_days  INTEGER NOT NULL DEFAULT 7,
            max_uses    INTEGER DEFAULT NULL,
            used_count  INTEGER NOT NULL DEFAULT 0,
            expires_at  INTEGER DEFAULT NULL,
            created_at  INTEGER NOT NULL
        )
    """)
    conn.execute("""
        CREATE TABLE IF NOT EXISTS promo_redemptions (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            code        TEXT NOT NULL,
            user_id     TEXT NOT NULL,
            created_at  INTEGER NOT NULL,
            UNIQUE(code, user_id)
        )
    """)
    conn.commit()
    return conn

# ── Port allocation ────────────────────────────────────────────────────────────
def _host_port_free(port):
    """True if nothing on the host is bound to this TCP port.

    AC-345 (spec 3): a ZOMBIE container whose org row was deleted still PUBLISHES
    its port, but that port is gone from the DB `used` set below — so alloc_port
    would hand the live port to a new org and the gateway would route that org
    straight into the zombie. A plain bind() is the authoritative host-level check:
    docker-proxy holds a published port, so bind() raises EADDRINUSE while it is
    taken. Conservative on error (treat as taken) — skipping a maybe-free port just
    picks the next one, whereas assigning a taken port is the bug we are fixing."""
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s.bind(("0.0.0.0", port))
        return True
    except OSError:
        return False
    finally:
        s.close()

def alloc_port(db):
    used = {r[0] for r in db.execute("SELECT port FROM orgs WHERE port IS NOT NULL")}
    # Also check legacy users table for transition period
    try:
        used |= {r[0] for r in db.execute("SELECT port FROM users WHERE port IS NOT NULL")}
    except sqlite3.OperationalError:
        pass
    p = PORT_BASE
    # Skip DB-assigned ports AND ports actually BOUND on the host. Checking only
    # the DB let a zombie container's reused port be handed to a new org (AC-345):
    # its row is gone from `used`, but the port is still live on the host.
    while p in used or not _host_port_free(p):
        p += 1
    return p

# ── Docker helpers ─────────────────────────────────────────────────────────────
def _compose_dir(user_id):
    d = os.path.join(DATA_DIR, user_id)
    os.makedirs(d, exist_ok=True)
    return d

def _write_compose(user_id, port):
    tpl = open(COMPOSE_TPL).read()
    yml = open(LITESTREAM_YML).read()
    compose = (tpl
        .replace("${USER_ID}", user_id)
        .replace("${USER_PORT}", str(port))
        .replace("${CF_ACCOUNT_ID}", CF_ACCOUNT_ID)
        .replace("${R2_ENDPOINT}", R2_ENDPOINT)
        .replace("${R2_ACCESS_KEY}", R2_ACCESS_KEY)
        .replace("${R2_SECRET_KEY}", R2_SECRET_KEY)
        .replace("${POSTHOG_KEY}", POSTHOG_KEY)
        .replace("${POSTHOG_HOST}", POSTHOG_HOST))
    d = _compose_dir(user_id)
    open(os.path.join(d, "docker-compose.yml"), "w").write(compose)
    open(os.path.join(d, "litestream.yml"), "w").write(
        yml.replace("${USER_ID}", user_id))

def _resolve_ctr(user_id):
    """The workspace container's ACTUAL name, which is not always the expected one.

    docker renames a container to `<shorthash>_<name>` when it recreates one whose
    name is still held by another container. The prefix then sticks. On 2026-08-06
    the admin workspace was running as
    `3dabeb9214a6_amux-user-user_3AP4n5hreSZdTsJbhIt22Xv6LDh` and was perfectly
    healthy, but `docker inspect amux-user-<id>` matched nothing, so
    container_healthy() returned False on an empty stdout and the gateway served
    the "Starting" page on every request, forever. Nothing recovers from that on
    its own: the wake path starts a container that is already up, the health check
    keeps missing it, and the user sees Starting or 502 indefinitely.

    Falling back to a suffix match costs one extra subprocess ONLY on the path
    where the exact name already failed — i.e. only when we are otherwise about to
    be wrong. The suffix must be the full `amux-user-<id>` so sidecars
    (`amux-litestream-user_<id>`, `amux-sync-…`, `amux-watchdog-…`) cannot match.
    """
    exact = f"amux-user-{user_id}"
    r = subprocess.run(["docker", "inspect", "-f", "{{.State.Status}}", exact],
                       capture_output=True, text=True)
    if r.returncode == 0 and r.stdout.strip():
        return exact
    r = subprocess.run(["docker", "ps", "-a", "--filter", f"name={exact}",
                        "--format", "{{.Names}}"], capture_output=True, text=True)
    for n in r.stdout.split():
        if n == exact or n.endswith("_" + exact):
            return n
    return exact

def container_running(user_id):
    r = subprocess.run(
        ["docker", "inspect", "-f", "{{.State.Running}}", _resolve_ctr(user_id)],
        capture_output=True, text=True)
    return r.stdout.strip() == "true"

def container_healthy(user_id):
    r = subprocess.run(
        ["docker", "inspect", "-f", "{{.State.Health.Status}}", _resolve_ctr(user_id)],
        capture_output=True, text=True)
    return r.stdout.strip() == "healthy"

def _restore_user_files(user_id):
    """Restore ~/.amux/ flat files from R2 on every startup (safe: sync only adds/updates)."""
    vol = f"amux-data-{user_id}"
    r2_prefix = f"s3://{R2_BUCKET}/users/{user_id}/files/"
    try:
        subprocess.run(
            ["docker", "run", "--rm",
             "-v", f"{vol}:/root/.amux",
             "-e", f"AWS_ACCESS_KEY_ID={R2_ACCESS_KEY}",
             "-e", f"AWS_SECRET_ACCESS_KEY={R2_SECRET_KEY}",
             "amazon/aws-cli:latest",
             "aws", "s3", "sync", r2_prefix, "/root/.amux/",
             "--endpoint-url", R2_ENDPOINT,
             "--exclude", "amux.db", "--exclude", "amux.db-shm", "--exclude", "amux.db-wal",
             "--quiet"],
            capture_output=True, timeout=60)
    except subprocess.TimeoutExpired:
        print(f"[docker] R2 restore timed out for {user_id} — continuing without restore", flush=True)

def _api_key_ok(api_key):
    """An empty value, or one key: server.env is line-based, so a newline would set any variable in the workspace."""
    return not api_key or (isinstance(api_key, str) and bool(re.fullmatch(r"[A-Za-z0-9_\-]{16,256}", api_key)))


def _push_key_to_container(ctr_name, api_key):
    """Write an API key into a single container's server.env and reload."""
    if not _api_key_ok(api_key):
        print(f"[org-key] verdict=org_key_refused container={ctr_name}: not a key", flush=True)
        return False
    try:
        r = subprocess.run(
            ["docker", "exec", ctr_name, "cat", "/root/.amux/server.env"],
            capture_output=True, text=True)
        lines = r.stdout.splitlines() if r.returncode == 0 else []
        found = False
        for i, line in enumerate(lines):
            if line.startswith("ANTHROPIC_API_KEY="):
                lines[i] = f"ANTHROPIC_API_KEY={api_key}" if api_key else ""
                found = True
                break
        if not found and api_key:
            lines.append(f"ANTHROPIC_API_KEY={api_key}")
        content = "\n".join(l for l in lines if l.strip()) + "\n"
        subprocess.run(
            ["docker", "exec", "-i", ctr_name, "sh", "-c", "cat > /root/.amux/server.env"],
            input=content.encode(), capture_output=True)
        # server.env is read into the process environment at startup and the rust
        # server binary is read-only inside the container, so the old python
        # `touch /app/amux-server.py` hot-reload did NOTHING here (AMUX-2779) — the
        # key was written and silently never applied. Restart the container so the
        # new key reaches the process, the same mechanism the admin refresh-auth
        # path uses (see /api/gateway/admin/orgs/<id>/refresh-auth).
        subprocess.run(
            ["docker", "restart", ctr_name],
            capture_output=True, timeout=90)
        return True
    except Exception:
        return False

def _push_org_api_key(org_id, api_key):
    """Write the org's shared API key into the org container AND all member containers."""
    # Push to the org's own container
    if _push_key_to_container(f"amux-user-{org_id}", api_key):
        print(f"[org] pushed API key to {org_id}", flush=True)
    else:
        print(f"[org] failed to push API key to {org_id}", flush=True)
    # Push to all member containers
    try:
        db = get_db()
        members = db.execute(
            "SELECT user_id FROM org_memberships WHERE org_id=? AND user_id!=?",
            (org_id, org_id)).fetchall()
        for m in members:
            mid = m["user_id"]
            ctr = f"amux-user-{mid}"
            if _push_key_to_container(ctr, api_key):
                print(f"[org] pushed shared key to member {mid}", flush=True)
    except Exception as e:
        print(f"[org] failed to push key to members: {e}", flush=True)

def _resolve_api_key(db, user_id):
    """Find an API key for this user: own org first, then any org they belong to."""
    own = db.execute("SELECT api_key FROM orgs WHERE id=?", (user_id,)).fetchone()
    if own and own["api_key"]:
        return own["api_key"]
    # Check orgs the user is a member of
    row = db.execute("""
        SELECT o.api_key FROM org_memberships m
        JOIN orgs o ON o.id = m.org_id
        WHERE m.user_id=? AND o.api_key IS NOT NULL AND o.api_key != ''
        LIMIT 1
    """, (user_id,)).fetchone()
    return row["api_key"] if row else None

def _is_admin_email(email):
    """God mode gate: emails listed in ADMIN_EMAILS get full access to every workspace."""
    return bool(ADMIN_EMAILS) and (email or "").strip().lower() in {a.lower() for a in ADMIN_EMAILS}

def _container_api(port, path, method="GET", timeout=10):
    """Call a user container's local API. Returns parsed JSON or None."""
    try:
        req = urllib.request.Request(_ctr_url(port, path), method=method)
        resp = urllib.request.urlopen(req, timeout=timeout, context=_CTR_SSL)
        return json.loads(resp.read())
    except Exception:
        return None

def _refresh_org_spend(db, org_id, port):
    """Read the org container's cost ledger and cache total spend. Returns spend or None."""
    data = _container_api(port, "/api/observability?days=365", timeout=20)
    if not isinstance(data, dict):
        return None
    spend = float(data.get("total_cost") or 0)
    # MONOTONIC: never lower a recorded spend. Two meters feed this column — the
    # proxy (exact, per request) and this transcript rollup (approximate, and 0
    # when Claude's JSONL is not where the ledger looks). A plain assignment let
    # the poller erase real proxy-metered spend back to $0, which silently
    # disabled the budget cap. Taking the max means neither source can undo the
    # other, and enforcement only ever cares about crossing the threshold.
    with _db_lock:
        db.execute(
            "UPDATE orgs SET spend_usd = MAX(COALESCE(spend_usd, 0), ?), spend_checked_at=? WHERE id=?",
            (spend, int(time.time()), org_id))
        db.commit()
        row = db.execute("SELECT spend_usd FROM orgs WHERE id=?", (org_id,)).fetchone()
    return float(row["spend_usd"] or 0) if row else spend

def _stop_org_sessions(port):
    """Stop every session in a container. Budget enforcement must halt token burn
    even when nobody is looking at the dashboard."""
    sessions = _container_api(port, "/api/sessions", timeout=15) or []
    stopped = []
    for s in sessions:
        name = s.get("name") if isinstance(s, dict) else None
        if not name:
            continue
        _container_api(port, f"/api/sessions/{name}/stop", method="POST", timeout=20)
        stopped.append(name)
    return stopped

def _clerk_send_invitation(email, redirect_url, notify=True):
    """Create a Clerk email invitation. Returns (ok, id_or_error)."""
    body = json.dumps({
        "email_address": email,
        "redirect_url": redirect_url,
        "notify": bool(notify),
        "ignore_existing": True,
    }).encode()
    req = urllib.request.Request(
        "https://api.clerk.com/v1/invitations", data=body, method="POST",
        # UA required: Cloudflare blocks urllib's default agent (error 1010)
        headers={"Authorization": f"Bearer {CLERK_SECRET_KEY}",
                 "Content-Type": "application/json",
                 "User-Agent": "amux-gateway/1.0"})
    try:
        resp = urllib.request.urlopen(req, timeout=10)
        return True, json.loads(resp.read()).get("id", "")
    except urllib.error.HTTPError as e:
        return False, e.read().decode()[:300]
    except Exception as e:
        return False, str(e)

BUDGET_POLL_SECONDS  = int(os.environ.get("BUDGET_POLL_SECONDS", "30"))
BUDGET_NEAR_FRACTION = float(os.environ.get("BUDGET_NEAR_FRACTION", "0.6"))


def _enforce_budget(db, org_row, spend):
    """Stop every session once spend crosses the cap. Returns True if enforced."""
    budget = org_row["budget_usd"]
    if budget is None or org_row["plan"] == "pro" or spend < budget:
        return False
    stopped = _stop_org_sessions(org_row["port"])
    print(f"[budget] org {org_row['id']} over cap (${spend:.2f} >= ${budget:.2f}) "
          f"— stopped sessions: {stopped}", flush=True)
    return True


def _org_proxy_token(org_id):
    """Deterministic per-org token for the Anthropic proxy. Derived from
    COOKIE_SECRET so it needs no storage and rotates with the secret."""
    return hmac.new(COOKIE_SECRET.encode(), f"anthropic-proxy:{org_id}".encode(),
                    hashlib.sha256).hexdigest()[:40]


def _org_for_proxy_token(db, token):
    """Reverse a proxy token to its org. Linear over orgs, which is fine at this
    scale and avoids storing a second credential."""
    for r in db.execute("SELECT id, port, plan, budget_usd, spend_usd FROM orgs").fetchall():
        if hmac.compare_digest(_org_proxy_token(r["id"]), token):
            return r
    return None


_PROXY_PRICES = {  # USD per 1M tokens (input, cache_write, cache_read, output)
    "opus":   (15.0, 18.75, 1.50, 75.0),
    "sonnet": (3.0,  3.75,  0.30, 15.0),
    "haiku":  (0.80, 1.00,  0.08, 4.0),
}


def _proxy_cost_usd(model, usage):
    m = (model or "").lower()
    tier = "opus" if "opus" in m else ("haiku" if "haiku" in m else "sonnet")
    pi, pcw, pcr, po = _PROXY_PRICES[tier]
    return ((usage.get("input_tokens", 0) or 0) * pi
            + (usage.get("cache_creation_input_tokens", 0) or 0) * pcw
            + (usage.get("cache_read_input_tokens", 0) or 0) * pcr
            + (usage.get("output_tokens", 0) or 0) * po) / 1_000_000.0


def _record_proxy_spend(org_id, cost):
    """Add a request's cost to the org's running spend. This is exact and
    immediate — no transcript parsing, no polling lag."""
    if cost <= 0:
        return
    try:
        db = get_db()
        with _db_lock:
            db.execute("UPDATE orgs SET spend_usd = COALESCE(spend_usd,0) + ?, spend_checked_at=? WHERE id=?",
                       (cost, int(time.time()), org_id))
            db.commit()
    except Exception as e:
        print(f"[proxy] spend record failed for {org_id}: {e}", flush=True)


def _handle_anthropic_proxy(handler, path, qs):
    """Forward /anthropic/<token>/<upstream path> to api.anthropic.com with the
    house key injected server-side.

    Containers get ANTHROPIC_BASE_URL pointed here plus a per-org token, so the
    real key never exists inside a workspace a trial user can read. Every reply
    is metered, so the budget is enforced per request rather than on a poll.
    """
    rest = path[len("/anthropic/"):]
    token, _, upstream = rest.partition("/")
    if not token:
        return handler._json({"error": "missing proxy token"}, 401)
    db = get_db()
    org = _org_for_proxy_token(db, token)
    if not org:
        return handler._json({"error": "invalid proxy token"}, 403)
    if not ANTHROPIC_API_KEY:
        return handler._json({"type": "error", "error": {"type": "api_error",
                              "message": "amux cloud has no upstream API key configured"}}, 503)
    # Budget gate — refuse before spending anything more.
    if (org["budget_usd"] is not None and org["plan"] != "pro"
            and (org["spend_usd"] or 0) >= org["budget_usd"]):
        return handler._json({"type": "error", "error": {"type": "budget_exceeded",
                              "message": f"amux trial budget exhausted "
                                         f"(${org['spend_usd']:.2f} of ${org['budget_usd']:.2f}). "
                                         f"Upgrade at https://cloud.amux.io to continue."}}, 402)

    length = int(handler.headers.get("Content-Length", 0))
    body = handler.rfile.read(length) if length else None
    url = "https://api.anthropic.com/" + upstream
    if qs:
        url += "?" + qs
    # accept-encoding is dropped so upstream replies uncompressed. We rewrite the
    # response headers (stripping content-encoding), so forwarding a gzip request
    # produced compressed bytes labelled as plain JSON — the client then failed
    # with "API Error: Failed to parse JSON". Requesting identity keeps the body
    # and the headers we emit consistent.
    skip = {"host", "content-length", "authorization", "x-api-key", "cookie",
            "connection", "accept-encoding"}
    fwd = {k: v for k, v in handler.headers.items() if k.lower() not in skip}
    fwd["accept-encoding"] = "identity"
    fwd["x-api-key"] = ANTHROPIC_API_KEY
    fwd.setdefault("anthropic-version", "2023-06-01")
    req = urllib.request.Request(url, data=body, method=handler.command, headers=fwd)
    try:
        resp = urllib.request.urlopen(req, timeout=600)
    except urllib.error.HTTPError as e:
        payload = e.read()
        handler.send_response(e.code)
        handler.send_header("Content-Type", e.headers.get("Content-Type", "application/json"))
        handler.send_header("Content-Length", str(len(payload)))
        handler.end_headers()
        try:
            handler.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            pass
        return
    except Exception as e:
        return handler._json({"type": "error",
                              "error": {"type": "api_error", "message": str(e)}}, 502)

    ctype = resp.headers.get("Content-Type", "")
    handler.send_response(resp.status)
    for k, v in resp.headers.items():
        if k.lower() not in ("transfer-encoding", "content-encoding", "connection", "content-length"):
            handler.send_header(k, v)
    is_stream = "text/event-stream" in ctype
    model_seen, usage_acc = "", {}
    if is_stream:
        handler.end_headers()
        buf = b""
        try:
            while True:
                chunk = resp.read(1024)
                if not chunk:
                    break
                handler.wfile.write(chunk)
                handler.wfile.flush()
                buf += chunk
                # Meter from the SSE frames without disturbing the byte stream.
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    if not line.startswith(b"data: "):
                        continue
                    try:
                        ev = json.loads(line[6:].decode())
                    except Exception:
                        continue
                    if ev.get("type") == "message_start":
                        msg = ev.get("message", {})
                        model_seen = msg.get("model", model_seen)
                        for k, v in (msg.get("usage") or {}).items():
                            if isinstance(v, int):
                                usage_acc[k] = usage_acc.get(k, 0) + v
                    elif ev.get("type") == "message_delta":
                        for k, v in (ev.get("usage") or {}).items():
                            if isinstance(v, int):
                                usage_acc[k] = usage_acc.get(k, 0) + v
        except (BrokenPipeError, ConnectionResetError):
            pass
    else:
        payload = resp.read()
        handler.send_header("Content-Length", str(len(payload)))
        handler.end_headers()
        try:
            handler.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            pass
        try:
            d = json.loads(payload)
            model_seen = d.get("model", "")
            usage_acc = d.get("usage") or {}
        except Exception:
            pass

    if usage_acc:
        cost = _proxy_cost_usd(model_seen, usage_acc)
        _record_proxy_spend(org["id"], cost)
        # Crossing the cap mid-conversation stops the fleet immediately rather
        # than waiting for the next poll.
        try:
            fresh = get_db().execute(
                "SELECT id, port, plan, budget_usd, spend_usd FROM orgs WHERE id=?",
                (org["id"],)).fetchone()
            if (fresh and fresh["budget_usd"] is not None and fresh["plan"] != "pro"
                    and (fresh["spend_usd"] or 0) >= fresh["budget_usd"]):
                threading.Thread(target=_stop_org_sessions, args=(fresh["port"],),
                                 daemon=True).start()
                print(f"[proxy] org {org['id']} hit cap "
                      f"(${fresh['spend_usd']:.2f}/${fresh['budget_usd']:.2f}) — stopping sessions", flush=True)
        except Exception:
            pass


def _budget_poller():
    """Refresh cached spend for budget-capped orgs and stop sessions the moment a
    cap is crossed — running agents burn tokens whether or not anyone is watching.

    Orgs near their cap are checked every cycle; the rest every 4th cycle, so the
    common case stays cheap while the expensive case (about to overspend) is tight.
    Worst-case overshoot is one cycle of burn instead of one coarse poll interval."""
    cycle = 0
    while True:
        time.sleep(BUDGET_POLL_SECONDS)
        cycle += 1
        try:
            db = get_db()
            rows = db.execute(
                "SELECT id, port, budget_usd, spend_usd, plan FROM orgs "
                "WHERE budget_usd IS NOT NULL AND plan != 'pro' AND port IS NOT NULL"
            ).fetchall()
            for r in rows:
                near = (r["spend_usd"] or 0) >= (r["budget_usd"] or 0) * BUDGET_NEAR_FRACTION
                if not near and cycle % 4 != 0:
                    continue
                if not container_running(r["id"]):
                    continue
                spend = _refresh_org_spend(db, r["id"], r["port"])
                if spend is not None:
                    _enforce_budget(db, r, spend)
        except Exception as e:
            print(f"[budget] poller error: {e}", flush=True)

threading.Thread(target=_budget_poller, daemon=True).start()

_starting_containers = set()
_starting_lock = threading.Lock()

def _ensure_container_starting(user_id, port):
    """Kick off container startup in a background thread (idempotent)."""
    with _starting_lock:
        if user_id in _starting_containers:
            return
        _starting_containers.add(user_id)
    def _run():
        try:
            start_container(user_id, port)
        except Exception as e:
            print(f"[docker] background start failed for {user_id}: {e}", flush=True)
        finally:
            with _starting_lock:
                _starting_containers.discard(user_id)
    threading.Thread(target=_run, daemon=True).start()

def _write_proxy_env(user_id):
    """Point the container's Claude Code at our proxy instead of handing it a key.

    ANTHROPIC_BASE_URL + ANTHROPIC_AUTH_TOKEN are all Claude Code needs; the
    token only works through our gateway, is scoped to this one org, and is
    worthless if a trial user copies it out. The real key stays on the host.
    """
    if not ANTHROPIC_API_KEY:
        return False
    base = f"{PROXY_PUBLIC_BASE}/anthropic/{_org_proxy_token(user_id)}"
    vol = f"amux-data-{user_id}"
    script = (
        'ENV=/root/.amux/server.env; touch "$ENV"; '
        'grep -v -e "^ANTHROPIC_BASE_URL=" -e "^ANTHROPIC_AUTH_TOKEN=" -e "^ANTHROPIC_API_KEY=" '
        '  "$ENV" > "$ENV.tmp" 2>/dev/null || true; mv "$ENV.tmp" "$ENV"; '
        'printf "ANTHROPIC_BASE_URL=%s\\nANTHROPIC_AUTH_TOKEN=%s\\n" "$1" "$2" >> "$ENV"'
    )
    try:
        subprocess.run(
            ["docker", "run", "--rm", "-v", f"{vol}:/root/.amux", "alpine:latest",
             "sh", "-c", script, "--", base, _org_proxy_token(user_id)],
            capture_output=True, timeout=30)
        return True
    except Exception as e:
        print(f"[proxy] failed to write proxy env for {user_id}: {e}", flush=True)
        return False


def start_container(user_id, port):
    # AMUX_AUTOSTART_SESSIONS lives in the IMAGE (cloud/docker/Dockerfile), not
    # here. A per-container write in this function reaches only containers the
    # gateway itself starts, and the deploy path never calls it —
    # deploy-cloud.yml runs `docker compose up -d --no-recreate` directly. That
    # is why the first live test found every session still down on a container
    # that already had the autostart code.
    _write_compose(user_id, port)
    _restore_user_files(user_id)
    # Preferred path: route through our proxy so no key lands in the container.
    _proxied = _write_proxy_env(user_id)
    # Fallback (self-supplied or per-org key) only when there is no house key.
    try:
        db = get_db()
        api_key = None if _proxied else _resolve_api_key(db, user_id)
        if api_key:
            vol = f"amux-data-{user_id}"
            subprocess.run(
                ["docker", "run", "--rm", "-i", "-v", f"{vol}:/root/.amux",
                 "alpine:latest", "sh", "-c", """
                    # Merge org key into server.env without overwriting user keys
                    ENV=/root/.amux/server.env
                    if [ -f "$ENV" ] && grep -q "^ANTHROPIC_API_KEY=" "$ENV"; then
                        true  # user already has a key, don't override
                    else
                        echo "ANTHROPIC_API_KEY=$1" >> "$ENV"
                    fi
                 """, "--", api_key],
                capture_output=True, timeout=30)
    except Exception as e:
        print(f"[org] failed to inject API key for {user_id}: {e}", flush=True)
    d = _compose_dir(user_id)
    r = subprocess.run(["docker", "compose", "up", "-d"], cwd=d,
                       capture_output=True, text=True, timeout=120)
    if r.returncode != 0:
        err = (r.stderr or r.stdout or "unknown error").strip()
        print(f"[docker] compose up failed for {user_id}: {err}", flush=True)
        raise subprocess.CalledProcessError(r.returncode, r.args, r.stdout, r.stderr)
    # Wait for healthy (amux-server.py ready), not just running
    for _ in range(40):
        time.sleep(1)
        if container_healthy(user_id):
            break

def stop_container(user_id):
    d = _compose_dir(user_id)
    if os.path.isdir(d):
        subprocess.run(["docker", "compose", "down", "--remove-orphans"], cwd=d, capture_output=True)
    for prefix in ("amux-user-", "amux-watchdog-", "amux-litestream-", "amux-sync-"):
        ctr = f"{prefix}{user_id}"
        subprocess.run(["docker", "rm", "-f", ctr], capture_output=True)
    net = f"{user_id}_default".lower()
    subprocess.run(["docker", "network", "rm", net], capture_output=True)

def _migrate_and_stop_member_container(member_id, owner_id):
    """Migrate session/memory files from member's container to owner's, then stop member's."""
    member_ctr = f"amux-user-{member_id}"
    owner_ctr = f"amux-user-{owner_id}"
    # Check if member container exists and has data
    r = subprocess.run(["docker", "inspect", member_ctr], capture_output=True)
    if r.returncode != 0:
        return  # no container to migrate from
    # Ensure owner container is running
    if not container_running(owner_id):
        return
    # Copy session files
    tmp = f"/tmp/amux-migrate-{member_id}"
    os.makedirs(tmp, exist_ok=True)
    for subdir in ["sessions", "memory"]:
        src = f"{member_ctr}:/root/.amux/{subdir}/."
        dst = os.path.join(tmp, subdir)
        os.makedirs(dst, exist_ok=True)
        subprocess.run(["docker", "cp", src, dst], capture_output=True)
        # Copy into owner container
        for fname in os.listdir(dst):
            fpath = os.path.join(dst, fname)
            if os.path.isfile(fpath) and not fname.startswith("_global"):
                subprocess.run(
                    ["docker", "cp", fpath, f"{owner_ctr}:/root/.amux/{subdir}/{fname}"],
                    capture_output=True)
    # Clean up temp
    import shutil
    shutil.rmtree(tmp, ignore_errors=True)
    # Stop member's container stack
    stop_container(member_id)
    print(f"[invite] migrated {member_id} → {owner_id} and stopped member container", flush=True)

# ── Session cookie ─────────────────────────────────────────────────────────────
def _make_cookie(user_id):
    ts = int(time.time())
    payload = f"{user_id}|{ts}"
    sig = hmac.new(COOKIE_SECRET.encode(), payload.encode(), hashlib.sha256).hexdigest()
    return f"{payload}|{sig}"

def _verify_cookie(val):
    try:
        last = val.rfind("|")
        if last == -1:
            raise ValueError("bad format")
        payload, sig = val[:last], val[last+1:]
        expected = hmac.new(COOKIE_SECRET.encode(), payload.encode(), hashlib.sha256).hexdigest()
        if not hmac.compare_digest(sig, expected):
            raise ValueError("bad signature")
        parts = payload.split("|")
        if len(parts) != 2:
            raise ValueError("bad payload")
        uid, ts = parts
        if int(time.time()) - int(ts) > COOKIE_MAX_AGE:
            raise ValueError("expired")
        return uid
    except ValueError:
        raise
    except Exception:
        raise ValueError("invalid cookie")

def _parse_cookies(header):
    cookies = {}
    if not header:
        return cookies
    for part in header.split(";"):
        part = part.strip()
        if "=" in part:
            k, v = part.split("=", 1)
            cookies[k.strip()] = v.strip()
    return cookies

# ── Clerk JWT verification ─────────────────────────────────────────────────────
_jwks_cache = {"keys": None, "ts": 0}
_jwks_lock  = threading.Lock()

def _get_jwks():
    with _jwks_lock:
        if _jwks_cache["keys"] and time.time() - _jwks_cache["ts"] < 3600:
            return _jwks_cache["keys"]
    raw = CLERK_PUBLISHABLE_KEY.split("_", 2)[2]
    raw += "=" * (-len(raw) % 4)
    domain = base64.b64decode(raw).decode().strip("$")
    url = f"https://{domain}/.well-known/jwks.json"
    resp = urllib.request.urlopen(url, timeout=5)
    keys = json.loads(resp.read())["keys"]
    with _jwks_lock:
        _jwks_cache["keys"] = keys
        _jwks_cache["ts"] = time.time()
    return keys

def verify_clerk_token(token):
    """Verify a Clerk session JWT. Returns (user_id, email) or raises."""
    import jwt as pyjwt
    keys = _get_jwks()
    header = pyjwt.get_unverified_header(token)
    kid = header.get("kid")
    key = next((k for k in keys if k["kid"] == kid), None)
    if not key:
        raise ValueError("unknown kid")
    public_key = pyjwt.algorithms.RSAAlgorithm.from_jwk(json.dumps(key))
    payload = pyjwt.decode(token, public_key, algorithms=["RS256"],
                           options={"verify_aud": False})
    return payload["sub"], payload.get("email", "")

_clerk_email_cache = {}  # user_id -> (email, good until); '' is kept a minute, so a Clerk outage costs one slow request
CLERK_EMAIL_TTL = 3600


def _clerk_verified_email(data):
    """The primary address of a Clerk user record if Clerk verified it, else any address it verified, else ''."""
    good = [a for a in data.get("email_addresses") or []
            if (a.get("verification") or {}).get("status") == "verified" and a.get("email_address")]
    primary = data.get("primary_email_address_id")
    return next((a["email_address"] for a in good if a.get("id") == primary), good[0]["email_address"] if good else "")


def _clerk_get_email(user_id, fresh=False):
    """The user's verified email, from Clerk's API. '' on failure, or when Clerk verified none."""
    hit = _clerk_email_cache.get(user_id)
    if hit and not fresh and time.time() < hit[1]:
        return hit[0]
    email = ""
    try:
        req = urllib.request.Request(
            f"https://api.clerk.com/v1/users/{user_id}",
            # UA required: Cloudflare blocks urllib's default agent (error 1010)
            headers={"Authorization": f"Bearer {CLERK_SECRET_KEY}",
                     "User-Agent": "amux-gateway/1.0"}
        )
        email = _clerk_verified_email(json.loads(urllib.request.urlopen(req, timeout=5).read()))
    except Exception as e:
        print(f"[auth] verdict=clerk_email_unread user={user_id} error={type(e).__name__}", flush=True)
    _clerk_email_cache[user_id] = (email, time.time() + (CLERK_EMAIL_TTL if email else 60))
    return email

def _detect_zombie_containers(db):
    """LOG (do not stop) running workspace containers that no longer map to a DB
    row — AC-345 orphans. Provision writes the org row before starting the
    container (inside _db_lock), so a running amux-user-<id> with no org AND no
    user row means the org was deleted and the container is a zombie still holding
    its host port. alloc_port() now refuses a host-bound port, so a zombie can no
    longer capture a NEW org; this surfaces the existing ones for a human to reap
    in a careful window. Auto-stop is DEFERRED deliberately: a wrong stop kills a
    live workspace, so the stop step waits until this detection log has confirmed
    it only ever flags true zombies. Returns the orphan container names."""
    r = subprocess.run(
        ["docker", "ps", "--filter", "name=amux-user-", "--format", "{{.Names}}"],
        capture_output=True, text=True, timeout=10)
    names = [n for n in r.stdout.split() if n and "amux-user-" in n]
    org_ids = {row["id"] for row in db.execute("SELECT id FROM orgs")}
    try:
        user_ids = {row["id"] for row in db.execute("SELECT id FROM users")}
    except sqlite3.OperationalError:
        user_ids = set()
    orphans = []
    for name in names:
        uid = name.split("amux-user-", 1)[1]   # handles <hash>_amux-user-<id> too
        if uid in org_ids or uid in user_ids:
            continue
        orphans.append(name)
        print(f"[reaper] ZOMBIE-DETECT orphan {name!r} (id={uid}) — no org/user row, "
              f"holding its host port; reap candidate (AC-345)", flush=True)
    if names:
        print(f"[reaper] zombie-detect: {len(orphans)}/{len(names)} amux-user "
              f"container(s) are orphans", flush=True)
    return orphans

# ── Idle reaper ────────────────────────────────────────────────────────────────
def _reaper():
    while True:
        time.sleep(300)  # check every 5 minutes
        try:
            db = get_db()
            cutoff = int(time.time()) - IDLE_SECONDS
            # Find org owners whose members are still active — keep the
            # shared container alive even when the owner hasn't visited.
            active_owner_ids = set()
            try:
                active_owner_ids = {r["owner_id"] for r in
                    db.execute(
                        "SELECT DISTINCT o.owner_id FROM org_memberships m "
                        "JOIN orgs o ON o.id = m.org_id "
                        "JOIN users u ON m.user_id = u.id "
                        "WHERE u.last_seen >= ? AND o.owner_id != m.user_id",
                        (cutoff,)).fetchall()}
            except Exception:
                pass
            stale = db.execute(
                "SELECT id FROM users WHERE last_seen < ?",
                (cutoff,)).fetchall()
            for row in stale:
                uid = row["id"]
                if uid in active_owner_ids:
                    continue
                if container_running(uid):
                    print(f"[reaper] stopping idle container for {uid} (last_seen before cutoff)", flush=True)
                    stop_container(uid)
            # AC-345: surface (do not stop) orphan zombie containers each cycle.
            try:
                _detect_zombie_containers(db)
            except Exception as e:
                print(f"[reaper] zombie-detect error: {e}", flush=True)
        except Exception as e:
            print(f"[reaper] error: {e}", flush=True)

threading.Thread(target=_reaper, daemon=True).start()

# ── Share token resolver (caches token→port for 60s) ──────────────────────────
_share_cache = {}  # token → (port, expiry_time)
_share_cache_lock = threading.Lock()

def _resolve_share_token(token: str) -> int | None:
    """Find which container owns a share token. Returns port or None."""
    now = time.time()
    with _share_cache_lock:
        cached = _share_cache.get(token)
        if cached and cached[1] > now:
            return cached[0]
    # Query all running containers
    db = get_db()
    rows = db.execute("SELECT id, port FROM orgs WHERE port IS NOT NULL").fetchall()
    for row in rows:
        port = row["port"]
        try:
            resp = urllib.request.urlopen(
                _ctr_url(port, f"/api/share/{token}/info"), timeout=3, context=_CTR_SSL)
            if resp.status == 200:
                with _share_cache_lock:
                    _share_cache[token] = (port, now + 60)
                return port
        except Exception:
            continue
    return None


# ── amux tunnel (ngrok-style reverse proxy) ─────────────────────────────────────
# A paid, authenticated user's LOCAL amux server dials out and holds a long-poll
# loop; the gateway relays public requests hitting /t/<tid>/... down to it. This
# exposes any localhost service (calendar feed, dev server, …) at a public HTTPS
# URL on cloud.amux.io — no inbound port opened on the user's machine, and gated
# on an active (pro/trial) amux-cloud subscription.
_tunnels: dict = {}          # tid -> {"org_id", "q": Queue, "last_seen", "created"}
_tunnel_pending: dict = {}   # rid -> {"ev": Event, "resp": dict|None}
_tunnel_lock = threading.Lock()


def _tunnel_gate_ok(org_row) -> bool:
    """True if the org may use tunnels (pro or still in trial). Mirrors the container gate."""
    if not org_row:
        return False
    if org_row["plan"] == "pro":
        return True
    return (org_row["trial_ends_at"] or 0) >= int(time.time())


def _tunnel_auth(handler):
    """Resolve the caller's tunnel token → active org row (or None). Token via
    Authorization: Bearer <tok> or ?token=."""
    from urllib.parse import urlparse, parse_qs
    tok = ""
    auth = handler.headers.get("Authorization", "")
    if auth.startswith("Bearer "):
        tok = auth[7:].strip()
    if not tok:
        tok = parse_qs(urlparse(handler.path).query).get("token", [""])[0]
    if not tok:
        return None
    db = get_db()
    row = db.execute("SELECT org_id FROM tunnel_tokens WHERE token=?", (tok,)).fetchone()
    if not row:
        return None
    try:
        db.execute("UPDATE tunnel_tokens SET last_used=? WHERE token=?", (int(time.time()), tok))
        db.commit()
    except Exception:
        pass
    org = db.execute("SELECT id, plan, trial_ends_at FROM orgs WHERE id=?", (row["org_id"],)).fetchone()
    return org if _tunnel_gate_ok(org) else None


TUNNEL_DOMAIN = os.environ.get("AMUX_TUNNEL_DOMAIN", "t.amux.io")
_TUNNEL_HOST_RE = re.compile(r"^([0-9a-f]{6,64})\." + re.escape(TUNNEL_DOMAIN) + r"$", re.I)


def _tunnel_tid_from_host(handler):
    """Return the tid when this request arrived on <tid>.t.amux.io, else None.

    Subdomains (rather than /t/<tid>/ path prefixes) keep a tunneled app's
    root-absolute paths — fetch("/api/x"), <script src="/app.js"> — inside the
    tunnel instead of escaping to the gateway. Only the Host header is trusted;
    nginx routes by server_name, so a spoofed Host can't reach this from the
    cloud.amux.io vhost. Tunnels are public by design, so there is nothing to
    escalate to in any case.
    """
    host = (handler.headers.get("Host") or "").split(":")[0].strip().lower()
    m = _TUNNEL_HOST_RE.match(host)
    return m.group(1).lower() if m else None


def _tunnel_relay(tid, method, path, qs, headers, body, org_id=None, timeout=35):
    """Send one request down tunnel `tid` and wait for the local amux's reply.
    Returns (status, headers, body bytes). Raises LookupError when the tunnel
    is not registered, or (org_id given) is registered to a different org,
    and TimeoutError when the local side does not answer.

    The pending entry remembers its tid, so /tunnel/reply only accepts the
    answer from the org that owns that tunnel (see _tunnel_routes)."""
    with _tunnel_lock:
        tun = _tunnels.get(tid)
    if not tun:
        raise LookupError("tunnel not registered")
    if org_id is not None and tun["org_id"] != org_id:
        print(f"[tunnel] verdict=tunnel_org_mismatch tid={tid} want_org={org_id}", flush=True)
        raise LookupError("tunnel belongs to another org")
    rid = secrets.token_urlsafe(10)
    ev = threading.Event()
    with _tunnel_lock:
        _tunnel_pending[rid] = {"ev": ev, "resp": None, "tid": tid}
    skip = {"host", "content-length", "connection"}
    fwd = {k: v for k, v in (headers or {}).items() if k.lower() not in skip}
    tun["q"].put({
        "rid": rid, "method": method, "path": path, "qs": qs or "",
        "headers": fwd, "body": base64.b64encode(body or b"").decode(),
    })
    got = ev.wait(timeout=timeout)
    with _tunnel_lock:
        pend = _tunnel_pending.pop(rid, None)
    if not got or not pend or not pend["resp"]:
        raise TimeoutError("local amux not responding")
    resp = pend["resp"]
    rbody = base64.b64decode(resp.get("body", "")) if resp.get("body") else b""
    return int(resp.get("status", 200)), (resp.get("headers") or {}), rbody


# Cookies that sign a person in to the gateway: ours, and the ones Clerk's script sets.
_GATEWAY_COOKIE_RE = re.compile(r"^(?:__Host-|__Secure-)?(?:amux|__session|__client|__clerk|clerk)", re.I)


def _tunnel_request_headers(headers, own_host):
    """What a tunnel's owner may see of a visitor's request: never a gateway cookie, and no cookie at all on the
    gateway's own host, where every one of them is the gateway's."""
    out = {}
    for k, v in headers.items():
        if k.lower() == "cookie":
            kept = [] if not own_host else [
                c.strip() for c in v.split(";")
                if c.strip() and not _GATEWAY_COOKIE_RE.match(c.strip().split("=", 1)[0].strip())]
            if not kept:
                continue
            v = "; ".join(kept)
        out[k] = v
    return out


_HEADER_NAME_RE = re.compile(r"[A-Za-z0-9!#$%&'*+.^_`|~-]+")
_HEADER_BAD_VALUE_RE = re.compile(r"[\r\n\x00]")
# On the gateway's own host (/t/<tid>/) a tunnel's page shares an origin with every signed-in visitor, so only
# headers that describe the content pass (Mythos 12-20 F1).
_GATEWAY_HOST_REPLY_HEADERS = frozenset({
    "content-type", "cache-control", "etag", "last-modified", "content-disposition", "content-language",
    "content-encoding", "expires", "vary", "location", "accept-ranges", "content-range"})


def _tunnel_reply_header_refusal(name, value, own_host):
    """Why a tunnel's reply header does not reach the visitor, or None when it does. Its name is an HTTP token and
    neither name nor value holds CR, LF or NUL: http.server writes both raw, so a line break would add headers of the
    tunnel's choosing (a gateway cookie) or end the headers early and drop the sandbox below into the body (Mythos
    12-20 F1). It sets no cookie beyond its own host, no gateway cookie, and on the gateway's host only a content
    header, never a cookie or a service worker, and a Location only to a path."""
    if not _HEADER_NAME_RE.fullmatch(name):
        return "bad_name"
    if _HEADER_BAD_VALUE_RE.search(value):
        return "crlf_or_nul_in_value"
    name = name.lower()
    if not own_host:
        if name not in _GATEWAY_HOST_REPLY_HEADERS:
            return "not_allowed_on_gateway_host"
        if name == "location":
            v = value.strip()
            # A path, relative or absolute, never another site: no scheme, no "//", no backslash.
            if v.startswith("//") or "\\" in v or ":" in v.split("/", 1)[0]:
                return "offsite_location"
        return None
    if name != "set-cookie":
        return None
    if _GATEWAY_COOKIE_RE.match(value.split("=", 1)[0].strip()):
        return "gateway_cookie"
    if any(a.split("=", 1)[0].strip().lower() == "domain" for a in value.split(";")[1:]):
        return "cookie_domain"
    return None


def _tunnel_reply_header_ok(name, value, own_host):
    return _tunnel_reply_header_refusal(name, value, own_host) is None


def _tunnel_serve_public(handler, tid, path, qs, own_host=False):
    """Relay a public tunnel request and return the reply. own_host: it arrived on <tid>.t.amux.io; /t/<tid>/ is on
    the gateway's own host, so its page is sandboxed there and cannot act as the visitor."""
    length = int(handler.headers.get("Content-Length", 0))
    body = handler.rfile.read(length) if length else b""
    try:
        status, rheaders, rbody = _tunnel_relay(tid, handler.command, path, qs,
                                                _tunnel_request_headers(handler.headers, own_host), body)
    except LookupError:
        return handler._json({"error": "tunnel not found"}, 404)
    except TimeoutError:
        return handler._json({"error": "tunnel timeout — local amux not responding"}, 504)
    upstream_cl = None
    handler.send_response(status)
    for k, v in rheaders.items():
        if k.lower() == "content-length":
            upstream_cl = v
        if k.lower() in ("transfer-encoding", "connection", "content-length"):
            continue
        why = _tunnel_reply_header_refusal(str(k), str(v), own_host)
        if why:
            # The name only, printable and cut short; never the value (A4).
            shown = "".join(c if c.isprintable() else "?" for c in str(k))[:64]
            print(f"[tunnel] verdict=tunnel_reply_header_dropped tid={tid} header={shown!r} why={why}", flush=True)
            continue
        handler.send_header(k, v)
    if not own_host:
        handler.send_header("Content-Security-Policy",
                            "sandbox allow-scripts allow-forms allow-popups allow-downloads")
        handler.send_header("X-Content-Type-Options", "nosniff")
    # A HEAD carries no body, so len(rbody) is 0 — but Content-Length must still
    # describe what a GET would return (RFC 9110 §9.3.2).
    if handler.command == "HEAD" and upstream_cl is not None:
        handler.send_header("Content-Length", upstream_cl)
    else:
        handler.send_header("Content-Length", str(len(rbody)))
    handler.end_headers()
    try:
        handler.wfile.write(rbody)
    except (BrokenPipeError, ConnectionResetError):
        pass


def _tunnel_label(tok):
    try:
        r = get_db().execute("SELECT label, email FROM tunnel_tokens WHERE token=?", (tok,)).fetchone()
        return (r["label"] or r["email"] or "") if r else ""
    except Exception:
        return ""


def _tunnel_routes(handler, path, qs):
    """Handle /t/<tid>/… (public) and /tunnel/{register,poll,reply} (token-authed).
    Returns True if the request was handled."""
    from urllib.parse import parse_qs
    if path.startswith("/t/"):
        tid, _, tail = path[3:].partition("/")
        if tid:
            _tunnel_serve_public(handler, tid, "/" + tail, qs)
            return True
    if path == "/tunnel/register" and handler.command == "POST":
        org = _tunnel_auth(handler)
        if not org:
            handler._json({"error": "unauthorized or no active subscription"}, 402)
            return True
        # Stable tid derived from the token → the public URL persists across
        # restarts/reconnects (essential for calendar subscriptions).
        from urllib.parse import urlparse as _up
        _auth = handler.headers.get("Authorization", "")
        _tok = _auth[7:].strip() if _auth.startswith("Bearer ") else parse_qs(_up(handler.path).query).get("token", [""])[0]
        tid = hashlib.sha256(("amux-tunnel:" + _tok).encode()).hexdigest()[:16]
        with _tunnel_lock:
            _tunnels[tid] = {"org_id": org["id"], "q": _queue.Queue(),
                             "last_seen": time.time(), "created": time.time(),
                             "label": _tunnel_label(_tok)}
        base = f"https://{handler.headers.get('Host', 'cloud.amux.io')}"
        # Subdomain is the primary URL — root-absolute paths in the tunneled app
        # stay inside the tunnel. The /t/<tid>/ path URL keeps working for anything
        # already pointed at it (e.g. an existing calendar subscription).
        handler._json({"tid": tid,
                       "url": f"https://{tid}.{TUNNEL_DOMAIN}/",
                       "path_url": f"{base}/t/{tid}/"})
        return True
    if path == "/tunnel/poll" and handler.command == "GET":
        org = _tunnel_auth(handler)
        if not org:
            handler._json({"error": "unauthorized"}, 402)
            return True
        tid = parse_qs(qs).get("tid", [""])[0]
        with _tunnel_lock:
            tun = _tunnels.get(tid)
        if not tun or tun["org_id"] != org["id"]:
            handler._json({"error": "tunnel not registered — re-register"}, 409)
            return True
        tun["last_seen"] = time.time()
        try:
            item = tun["q"].get(timeout=25)
            handler._json(item)
        except _queue.Empty:
            handler._json({"idle": True})
        return True
    if path == "/tunnel/reply" and handler.command == "POST":
        org = _tunnel_auth(handler)
        if not org:
            handler._json({"error": "unauthorized"}, 402)
            return True
        rid = parse_qs(qs).get("rid", [""])[0]
        length = int(handler.headers.get("Content-Length", 0))
        data = json.loads(handler.rfile.read(length)) if length else {}
        with _tunnel_lock:
            pend = _tunnel_pending.get(rid)
            owner = (_tunnels.get(pend["tid"]) or {}).get("org_id") if pend else None
        if pend and owner != org["id"]:
            # Only the org whose tunnel carried the request may answer it. Before
            # this check any paying org could reply to another tenant's pending
            # rid; with /mcp relayed through tunnels that would be a forged tool
            # result in someone else's ChatGPT.
            print(f"[tunnel] verdict=tunnel_reply_wrong_org rid={rid} org={org['id']}", flush=True)
            handler._json({"error": "not your request"}, 403)
            return True
        if pend:
            pend["resp"] = data
            pend["ev"].set()
        handler._json({"ok": True})
        return True
    return False


# ── ChatGPT front door (AMUX-5397) ────────────────────────────────────────────
# One public origin for every user's amux; the design and the tenant rule are
# in chatgpt_front.py's docstring. This block only supplies what it needs from
# the gateway: identity, the user's reachable workspaces, and the two hops
# (container loopback, tunnel relay), each refusing a workspace that does not
# belong to the grant's org.
import sys as _sys
_sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import chatgpt_front  # noqa: E402

TUNNEL_LIVE_S = 90  # a tunnel that has not long-polled this recently is not offered


class _FrontEnv(chatgpt_front.Env):
    origin = os.environ.get("AMUX_FRONT_DOOR_ORIGIN", "https://cloud.amux.io").rstrip("/")
    redirect_extra = os.environ.get("AMUX_FRONT_REDIRECT_ALLOW", "")
    _local = threading.local()

    def db(self):
        c = getattr(self._local, "db", None)
        if c is None:
            c = get_db()
            chatgpt_front.ensure_schema(c)
            self._local.db = c
        return c

    def identify(self, handler):
        val = _parse_cookies(handler.headers.get("Cookie", "")).get("amux_session", "")
        if not val:
            return None
        try:
            return _verify_cookie(val)
        except ValueError:
            return None

    def login(self, handler, return_to):
        handler._serve_login(post_login_redirect=return_to)

    def workspaces(self, user_id):
        db = self.db()
        mem = db.execute(
            "SELECT o.id, o.name, o.port, m.role FROM org_memberships m JOIN orgs o ON o.id = m.org_id "
            "WHERE m.user_id=?", (user_id,)).fetchall()
        roles = {r["id"]: r["role"] for r in mem}
        out = [{"kind": "container", "ref": r["id"], "org_id": r["id"], "role": r["role"],
                "label": f"{r['name'] or r['id']} (cloud)"} for r in mem if r["port"]]
        now = time.time()
        with _tunnel_lock:
            tuns = [(tid, t) for tid, t in _tunnels.items()
                    if t["org_id"] in roles and now - t.get("last_seen", 0) < TUNNEL_LIVE_S]
        out += [{"kind": "tunnel", "ref": tid, "org_id": t["org_id"], "role": roles[t["org_id"]],
                 "label": t.get("label") or f"machine {tid[:6]}"} for tid, t in tuns]
        return out

    def ws_fetch(self, kind, ref, org_id, method, path, headers, body):
        p, _, q = path.partition("?")
        if kind == "tunnel":
            try:
                return _tunnel_relay(ref, method, p, q, headers, body, org_id=org_id, timeout=30)
            except TimeoutError as e:
                raise LookupError(str(e))
        if kind != "container" or ref != org_id:
            raise LookupError("unknown workspace kind")
        row = get_db().execute("SELECT port FROM orgs WHERE id=?", (org_id,)).fetchone()
        if not row or not row["port"]:
            raise LookupError("workspace has no container")
        # Direct loopback hop, no X-Forwarded-*: the workspace treats this as
        # its trusted gateway, which is what the container trust model says.
        req = urllib.request.Request(_ctr_url(row["port"], path), data=body, method=method, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=30, context=_CTR_SSL) as r:
                return r.status, dict(r.headers.items()), r.read()
        except urllib.error.HTTPError as e:
            return e.code, dict(e.headers.items()), e.read()
        except urllib.error.URLError as e:
            raise LookupError(f"workspace not running: {e.reason}")


_FRONT = _FrontEnv()


# ── Proxy helper ───────────────────────────────────────────────────────────────
def proxy(handler, port, path, qs, user_email="", user_id=None):
    url = _ctr_url(port, path)
    if qs:
        url += "?" + qs
    length = int(handler.headers.get("Content-Length", 0))
    body = handler.rfile.read(length) if length else None
    # Strip auth headers so container doesn't see them. accept-encoding joins
    # them (AC-342): without forcing identity the container gzips its reply, we
    # re-emit those bytes but strip content-encoding on the response below, and
    # the client gets gzip labelled as plain — "API Error: Failed to parse JSON"
    # on a proxied error body. Same fix and same reason as the Anthropic proxy
    # path (~line 1250); the container path simply never got it.
    skip = {"host", "content-length", "authorization", "cookie", "accept-encoding"}
    # SECURITY (sole-writer of X-Amux-*): the container trusts X-Amux-User-Email as the
    # authenticated identity — the connectors DWD token mint binds impersonation to it —
    # so a client must NEVER be able to supply it. Overwriting X-Amux-User-Email only when
    # user_email is truthy was not enough: any inbound X-Amux-* not in `skip` was copied
    # verbatim, so an unauthenticated path (user_email="") passed a forged X-Amux-User-Email
    # straight through, and X-Amux-Session/Worker/etc. always did. STRIP every inbound
    # X-Amux-* here; the gateway is the only writer. A stripped header is a forgery attempt,
    # so log it (WARN) — the next attempt then shows up in server.log without a repro.
    inbound_amux = [k for k in handler.headers.keys() if k.lower().startswith("x-amux-")]
    if inbound_amux:
        print(f"[proxy] WARN stripped inbound X-Amux-* (forgery guard): {inbound_amux} "
              f"path={path} identity={user_email or '<unauth>'}", flush=True)
    fwd = {k: v for k, v in handler.headers.items()
           if k.lower() not in skip and not k.lower().startswith("x-amux-")}
    fwd["accept-encoding"] = "identity"
    if user_email:
        fwd["X-Amux-User-Email"] = user_email
    is_sse = handler.headers.get("Accept", "") == "text/event-stream"
    req = urllib.request.Request(url, data=body, method=handler.command, headers=fwd)
    try:
        resp = urllib.request.urlopen(req, timeout=None if is_sse else 60, context=_CTR_SSL)
        handler.send_response(resp.status)
        for k, v in resp.headers.items():
            # content-encoding stripped alongside transfer-encoding (AC-342):
            # we forced identity upstream so the body is uncompressed, and
            # re-emitting a stale content-encoding: gzip would relabel plain
            # bytes as compressed — the exact garbling this card is about.
            if k.lower() not in ("transfer-encoding", "content-encoding"):
                handler.send_header(k, v)
        handler.end_headers()
        if is_sse:
            # Stream SSE chunk-by-chunk; refresh last_seen every 60s so
            # the reaper doesn't kill containers with active SSE connections.
            last_touch = time.time()
            try:
                while True:
                    chunk = resp.read(4096)
                    if not chunk:
                        break
                    handler.wfile.write(chunk)
                    handler.wfile.flush()
                    if user_id and time.time() - last_touch > 60:
                        try:
                            db = get_db()
                            db.execute("UPDATE users SET last_seen=? WHERE id=?",
                                       (int(time.time()), user_id))
                            db.commit()
                        except Exception:
                            pass
                        last_touch = time.time()
            except (BrokenPipeError, ConnectionResetError):
                pass
        else:
            try:
                handler.wfile.write(resp.read())
            except (BrokenPipeError, ConnectionResetError):
                pass
    except urllib.error.HTTPError as e:
        try:
            handler.send_response(e.code)
            handler.end_headers()
            handler.wfile.write(e.read())
        except (BrokenPipeError, ConnectionResetError):
            pass
    except urllib.error.URLError as e:
        try:
            accept = handler.headers.get("Accept", "")
            if "text/html" in accept or not path.startswith("/api/"):
                handler.send_response(200)
                handler.send_header("Content-Type", "text/html; charset=utf-8")
                body = _STARTING_HTML.encode()
                handler.send_header("Content-Length", str(len(body)))
                handler.end_headers()
                handler.wfile.write(body)
            else:
                handler.send_response(502)
                handler.end_headers()
                handler.wfile.write(f"Bad Gateway: {e.reason}".encode())
        except (BrokenPipeError, ConnectionResetError):
            pass

# ── Request handler ────────────────────────────────────────────────────────────
class _HeadSink:
    """Passes the status line + headers through, then swallows the body (HEAD)."""
    def __init__(self, real):
        self.real = real
        self.drop = False

    def write(self, b):
        if not self.drop:
            return self.real.write(b)

    def flush(self):
        return self.real.flush()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        import sys
        sys.stderr.write(f"[gateway] {self.client_address[0]} {fmt % args}\n")
        sys.stderr.flush()

    def _json(self, d, code=200, extra_cookies=None):
        body = json.dumps(d).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Access-Control-Allow-Origin", "*")
        for cookie in (extra_cookies or []):
            self.send_header("Set-Cookie", cookie)
        self.end_headers()
        self.wfile.write(body)

    def _html(self, body_str, code=200):
        body = body_str.encode() if isinstance(body_str, str) else body_str
        self.send_response(code)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _redirect(self, location, extra_cookies=None):
        self.send_response(302)
        self.send_header("Location", location)
        for cookie in (extra_cookies or []):
            self.send_header("Set-Cookie", cookie)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def _serve_login(self, post_login_redirect="/"):
        from urllib.parse import urlparse, urlencode, quote
        req_path = urlparse(self.path).path
        # Sanitize redirect: must be a relative path, no protocol/external URLs
        if post_login_redirect:
            parsed_redir = urlparse(post_login_redirect)
            if parsed_redir.scheme or parsed_redir.netloc:
                post_login_redirect = "/"
            else:
                post_login_redirect = parsed_redir.path + ("?" + parsed_redir.query if parsed_redir.query else "")
        # Clerk path routing: sign-in/sign-up render on their respective paths.
        # Redirect anything else so Clerk mounts properly.
        if not req_path.startswith("/sign-in") and not req_path.startswith("/sign-up"):
            redir = "/sign-in"
            if post_login_redirect and post_login_redirect != "/":
                redir += "?redirect=" + quote(post_login_redirect, safe="")
            return self._redirect(redir)
        # Escape for JS string context to prevent XSS
        safe_redirect = (post_login_redirect
            .replace("\\", "\\\\").replace("'", "\\'")
            .replace('"', '\\"').replace("<", "\\x3c")
            .replace(">", "\\x3e").replace("\n", "").replace("\r", ""))
        html = (_LOGIN_HTML
                .replace("__CLERK_PK__", CLERK_PUBLISHABLE_KEY)
                .replace("__POST_LOGIN_REDIRECT__", safe_redirect))
        self._html(html)

    def _serve_invite_accept(self, token, owner_email):
        html = (_INVITE_ACCEPT_HTML
                .replace("__OWNER_EMAIL__", _html_escape(owner_email or "someone"))
                .replace("__TOKEN__", _html_escape(token)))
        self._html(html)

    def _read_body(self):
        length = int(self.headers.get("Content-Length", 0))
        if not length:
            return {}
        raw = self.rfile.read(length)
        ct = self.headers.get("Content-Type", "")
        if "json" in ct:
            try:
                return json.loads(raw)
            except Exception:
                return {}
        return {}  # form posts: token is in URL, no fields needed

    def _is_https(self):
        return self.headers.get("X-Forwarded-Proto", "") == "https"

    def _base_url(self):
        scheme = "https" if self._is_https() else "http"
        host = self.headers.get("Host", f"localhost:{PORT}")
        return f"{scheme}://{host}"

    def _same_origin(self):
        """False when another site's page is using this visitor's cookie to change something or open a socket. Tunnel
        pages live on t.amux.io, which SameSite counts as this site. Browsers send Origin on both; curl sends none."""
        changes = self.command not in ("GET", "HEAD", "OPTIONS")
        if not changes and (self.headers.get("Upgrade") or "").lower() != "websocket":
            return True
        origin = self.headers.get("Origin")
        if origin is None:
            return True
        from urllib.parse import urlparse
        return urlparse(origin).netloc.lower() == (self.headers.get("Host") or "").lower()

    def _secure_cookie_flags(self):
        return "; Secure" if self._is_https() else ""

    def do_OPTIONS(self):
        self.send_response(204)
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Access-Control-Allow-Headers", "Authorization, Content-Type")
        self.send_header("Access-Control-Allow-Methods", "GET, POST, PATCH, DELETE, OPTIONS")
        self.send_header("Content-Length", "0")
        self.end_headers()

    def _handle(self):
        from urllib.parse import urlparse
        parsed = urlparse(self.path)
        path = parsed.path
        qs   = parsed.query

        # ── Public: static assets (favicon — no auth required) ──
        _ICON_PATHS = {
            "/icon.svg": ("image/svg+xml", "/opt/amux-cloud/app/icon.svg"),
            "/icon.png": ("image/png",     "/opt/amux-cloud/app/icon.png"),
            "/icon-192.png": ("image/png", "/opt/amux-cloud/app/icon-192.png"),
            "/icon-512.png": ("image/png", "/opt/amux-cloud/app/icon-512.png"),
            "/favicon.ico": ("image/png",  "/opt/amux-cloud/app/icon.png"),
        }
        if path in _ICON_PATHS and self.command == "GET":
            ct, fpath = _ICON_PATHS[path]
            try:
                data = open(fpath, "rb").read()
                self.send_response(200)
                self.send_header("Content-Type", ct)
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Cache-Control", "public, max-age=86400")
                self.end_headers()
                self.wfile.write(data)
            except FileNotFoundError:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
            return

        # ── amux tunnel: <tid>.t.amux.io/… (public, Host-routed) ──
        # Checked first: on a tunnel subdomain EVERY path belongs to the tunneled
        # app, including /t/… and /tunnel/… which must never be intercepted here.
        _sub_tid = _tunnel_tid_from_host(self)
        if _sub_tid:
            _tunnel_serve_public(self, _sub_tid, path, qs, own_host=True)
            return

        # ── Anthropic proxy: /anthropic/<org-token>/… (token-authed) ──
        # Bearer-free by design: the caller proves identity with the per-org
        # token in the path, and the house key is injected here so it never
        # exists inside a user container.
        if path.startswith("/anthropic/"):
            return _handle_anthropic_proxy(self, path, qs)

        # ── amux tunnel: /t/<tid>/… (public) + /tunnel/* (token-authed) ──
        if path.startswith("/t/") or path.startswith("/tunnel/"):
            if _tunnel_routes(self, path, qs):
                return

        # ── ChatGPT front door: /mcp, /oauth/*, /.well-known/oauth-* ──
        # Before cookie auth: each of these authenticates for itself (OAuth
        # tokens, or the signed-in cookie on the consent pages).
        if path in chatgpt_front.FRONT_PATHS:
            if chatgpt_front.handle(self, path, qs, _FRONT):
                return

        # ── Public: Clerk path-based routing (sign-in/sign-up sub-pages) ──
        if path.startswith("/sign-in") or path.startswith("/sign-up"):
            from urllib.parse import parse_qs
            redirect = parse_qs(qs).get("redirect", ["/"])[0]
            return self._serve_login(post_login_redirect=redirect)

        # ── Public: shared session links — /s/<token> and /api/share/<token>/* ──
        if path.startswith("/s/") or path.startswith("/api/share/"):
            # Extract token: /s/<token> or /api/share/<token>/...
            if path.startswith("/s/"):
                token = path[3:].split("/")[0]
            else:
                token = path[len("/api/share/"):].split("/")[0]
            if token:
                # Find which user's container has this share token by querying
                # each running container. Cache result for 60s to avoid repeated lookups.
                target_port = _resolve_share_token(token)
                if target_port:
                    return proxy(self, target_port, path, qs)
            # Fall through to 404 if token not found
            return self._json({"error": "share link not found"}, 404)

        # ── Public: waitlist signup ──
        if path == "/api/waitlist" and self.command == "POST":
            length = int(self.headers.get("Content-Length", 0))
            body = json.loads(self.rfile.read(length)) if length else {}
            email = body.get("email", "").strip().lower()
            if not email or "@" not in email:
                return self._json({"error": "invalid email"}, 400)
            db = get_db()
            try:
                db.execute("INSERT INTO waitlist (email, ts) VALUES (?,?)",
                           (email, int(time.time())))
                db.commit()
                return self._json({"ok": True})
            except sqlite3.IntegrityError:
                return self._json({"ok": True, "already": True})

        # ── Public: referral link — /ref/<CODE> ──
        if path.startswith("/ref/") and self.command == "GET":
            code = path[5:].strip("/")
            if code:
                db = get_db()
                row = db.execute("SELECT id FROM users WHERE referral_code=?", (code,)).fetchone()
                if row:
                    sec = self._secure_cookie_flags()
                    self.send_response(302)
                    self.send_header("Location", "/")
                    self.send_header("Set-Cookie",
                        f"amux_ref={code}; Path=/; Max-Age=604800; HttpOnly{sec}; SameSite=Lax")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
            return self._serve_login()

        # ── Public: Stripe webhook (signature-verified, no auth cookie needed) ──
        if path == "/api/stripe/webhook" and self.command == "POST":
            if not STRIPE_SECRET_KEY:
                return self._json({"error": "stripe not configured"}, 503)
            length = int(self.headers.get("Content-Length", 0))
            payload = self.rfile.read(length)
            sig = self.headers.get("Stripe-Signature", "")
            try:
                import stripe
                stripe.api_key = STRIPE_SECRET_KEY
                # construct_event does ONE job here: verify the signature. It raises
                # on a bad signature -> 400. We do NOT read fields off its return
                # value: stripe>=8 returns StripeObjects whose `.get()` raises
                # AttributeError('get') and whose dict() raises KeyError, which
                # crashed the handler on EVERY real event (SP-615 — the webhook was
                # never wired until now, so it never surfaced; wiring it alone would
                # have provisioned NOBODY). Read fields off the raw JSON instead.
                stripe.Webhook.construct_event(payload, sig, STRIPE_WEBHOOK_SECRET)
            except Exception as e:
                return self._json({"error": f"webhook verify failed: {e}"}, 400)
            db = get_db()
            event = json.loads(payload)            # plain dict — safe .get() below
            etype = event["type"]
            obj = event["data"]["object"]
            if etype == "checkout.session.completed":
                cust_id = obj.get("customer")
                ref_id = obj.get("client_reference_id")  # org_id (or legacy user_id)
                sub_id = obj.get("subscription")
                if PROVISION_DENYLIST & {cust_id, ref_id, sub_id}:
                    print(f"[stripe] DENYLIST: refusing to provision ref={ref_id} cust={cust_id} "
                          f"sub={sub_id} — account is on the no-provision list (conceded dispute, SP-615)", flush=True)
                    return self._json({"ok": True, "provisioned": False, "reason": "denylist"})
                if ref_id and cust_id:
                    trial_end = None
                    if sub_id:
                        try:
                            import stripe as _s
                            _s.api_key = STRIPE_SECRET_KEY
                            sub_obj = _s.Subscription.retrieve(sub_id)
                            if sub_obj.trial_end:
                                trial_end = sub_obj.trial_end
                        except Exception:
                            pass
                    with _db_lock:
                        cur = db.execute(
                            "UPDATE orgs SET plan='pro', stripe_customer_id=?, stripe_subscription_id=?, trial_ends_at=? WHERE id=?",
                            (cust_id, sub_id, trial_end, ref_id))
                        matched = cur.rowcount
                        # RESOLVE a client_reference_id that is NOT itself an org id.
                        # Runtime plan is read from orgs.plan (never users.plan), so a
                        # reference that matched no orgs row leaves the customer on free
                        # even though checkout charged them (SP-615). In the personal-org
                        # model org.id == user.id so the direct match usually works, but a
                        # team-org checkout, or any future reference shape, must resolve to
                        # the ACTUAL org(s): membership where the user is owner/admin, and
                        # any org this id owns.
                        if matched == 0:
                            org_ids = [r[0] for r in db.execute(
                                "SELECT org_id FROM org_memberships WHERE user_id=? AND role IN ('owner','admin') "
                                "UNION SELECT id FROM orgs WHERE owner_id=?",
                                (ref_id, ref_id)).fetchall()]
                            for oid in org_ids:
                                cur = db.execute(
                                    "UPDATE orgs SET plan='pro', stripe_customer_id=?, stripe_subscription_id=?, trial_ends_at=? WHERE id=?",
                                    (cust_id, sub_id, trial_end, oid))
                                matched += cur.rowcount
                        # Legacy users row too (transition), best-effort.
                        db.execute(
                            "UPDATE users SET plan='pro', stripe_customer_id=?, stripe_subscription_id=?, trial_ends_at=? WHERE id=?",
                            (cust_id, sub_id, trial_end, ref_id))
                        db.commit()
                    # Two-fixes signal: a paid checkout that provisions NOTHING must be
                    # loud, not a false "activated pro". This WARN is what a log sweep or
                    # the daily cloud health can catch — the SP-615 silence was that the
                    # handler never ran AND, had it run on a bad ref, would have lied.
                    if matched > 0:
                        print(f"[stripe] activated pro for {matched} org row(s) ref={ref_id} cust={cust_id} trial_end={trial_end}", flush=True)
                    else:
                        print(f"[stripe] WARN provisioned NOTHING for paid checkout ref={ref_id} cust={cust_id} sub={sub_id} — no orgs row matched directly or via membership/owner; customer CHARGED but on free plan", flush=True)
            elif etype == "invoice.paid":
                cust_id = obj.get("customer")
                if cust_id in PROVISION_DENYLIST:
                    print(f"[stripe] DENYLIST: refusing invoice.paid provision for cust={cust_id} "
                          f"(conceded dispute, SP-615)", flush=True)
                    return self._json({"ok": True, "provisioned": False, "reason": "denylist"})
                if cust_id:
                    with _db_lock:
                        db.execute("UPDATE orgs SET plan='pro' WHERE stripe_customer_id=?", (cust_id,))
                        db.execute("UPDATE users SET plan='pro' WHERE stripe_customer_id=?", (cust_id,))
                        db.commit()
            elif etype in ("customer.subscription.deleted", "customer.subscription.paused"):
                cust_id = obj.get("customer")
                if cust_id:
                    with _db_lock:
                        db.execute(
                            "UPDATE orgs SET plan='free', stripe_subscription_id=NULL WHERE stripe_customer_id=?",
                            (cust_id,))
                        db.execute(
                            "UPDATE users SET plan='free', stripe_subscription_id=NULL WHERE stripe_customer_id=?",
                            (cust_id,))
                        db.commit()
                    print(f"[stripe] downgraded {cust_id} to free", flush=True)
            elif etype == "invoice.payment_failed":
                cust_id = obj.get("customer")
                print(f"[stripe] payment failed for {cust_id}", flush=True)
            return self._json({"ok": True})

        # ── Public: Clerk health check ──
        if path == "/api/cloud-health" and self.command == "GET":
            health = {"clerk": "unknown", "domain": "",
                      "admin_configured": bool(ADMIN_EMAILS),
                      "stripe_configured": bool(STRIPE_SECRET_KEY),
                      "platform_fee_configured": bool(STRIPE_PLATFORM_FEE_PRICE_ID),
                      "trial_budget_default_usd": TRIAL_BUDGET_USD}
            try:
                raw = CLERK_PUBLISHABLE_KEY.split("_", 2)[2]
                raw += "=" * (-len(raw) % 4)
                domain = base64.b64decode(raw).decode().strip("$")
                health["domain"] = domain
                req = urllib.request.Request(
                    f"https://{domain}/.well-known/jwks.json", method="GET")
                resp = urllib.request.urlopen(req, timeout=5)
                keys = json.loads(resp.read()).get("keys", [])
                health["clerk"] = "ok" if keys else "no_keys"
                health["key_count"] = len(keys)
            except Exception as e:
                health["clerk"] = f"error: {e}"
                print(f"[auth-error] Clerk health check failed: {e}", flush=True)
            return self._json(health)

        # ── Public: exchange Clerk JWT for session cookie ──
        if path == "/api/cloud-logout" and self.command in ("GET", "POST"):
            sec = self._secure_cookie_flags()
            self.send_response(302)
            self.send_header("Location", "/sign-in?logout")
            self.send_header("Set-Cookie",
                f"amux_session=; HttpOnly{sec}; SameSite=Lax; Max-Age=0; Path=/")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        if path == "/api/cloud-auth" and self.command == "POST":
            length = int(self.headers.get("Content-Length", 0))
            body = json.loads(self.rfile.read(length)) if length else {}
            token = body.get("token", "")
            try:
                user_id, email = verify_clerk_token(token)
            except Exception as e:
                client_ip = self.headers.get("X-Forwarded-For", self.client_address[0])
                ua = self.headers.get("User-Agent", "")[:80]
                print(f"[auth-error] cloud-auth token verify failed: {e} ip={client_ip} ua={ua}", flush=True)
                return self._json({"error": f"invalid token: {e}"}, 401)
            # The body's "email" is the caller's word and is ignored: it made anyone an admin, or the holder of
            # another person's invite (2026-12-18). Clerk's signed claim, or Clerk's API, says who this is.
            if not email:
                email = _clerk_get_email(user_id, fresh=True)
            db = get_db()
            now = int(time.time())
            trial_end = now + TRIAL_DAYS * 86400
            import secrets as _secrets
            is_new_user = False
            with _db_lock:
                row = db.execute("SELECT id FROM users WHERE id=?", (user_id,)).fetchone()
                if not row:
                    is_new_user = True
                    # New user — open signup with free trial
                    port = alloc_port(db)
                    ref_code = _secrets.token_urlsafe(6)
                    db.execute(
                        "INSERT INTO users (id, email, plan, port, created_at, last_seen, trial_ends_at, referral_code) VALUES (?,?,?,?,?,?,?,?)",
                        (user_id, email, "free", port, now, now, trial_end, ref_code))
                    # Create personal org (id = user_id for Docker volume compat)
                    db.execute(
                        "INSERT OR IGNORE INTO orgs (id, name, slug, owner_id, port, plan, trial_ends_at, created_at) VALUES (?,?,?,?,?,?,?,?)",
                        (user_id, email or user_id, None, user_id, port, "free", trial_end, now))
                    db.execute(
                        "INSERT OR IGNORE INTO org_memberships (org_id, user_id, role, joined_at) VALUES (?,?,?,?)",
                        (user_id, user_id, "owner", now))
                    db.commit()
                    print(f"[signup] new user {email} ({user_id}) trial_ends={trial_end}", flush=True)
                else:
                    # '' means Clerk could not be read, so the stored address stays
                    db.execute("UPDATE users SET last_seen=?, email=COALESCE(NULLIF(?, ''), email) WHERE id=?",
                               (now, email, user_id))
                    db.commit()
            # Process referral if new user signed up via /ref/ link
            ref_cookie = ""
            if is_new_user:
                cookies = _parse_cookies(self.headers.get("Cookie", ""))
                ref_cookie = cookies.get("amux_ref", "")
                if ref_cookie:
                    referrer = db.execute("SELECT id FROM users WHERE referral_code=?", (ref_cookie,)).fetchone()
                    if referrer and referrer["id"] != user_id:
                        try:
                            bonus = REFERRAL_BONUS_DAYS * 86400
                            db.execute(
                                "INSERT INTO referrals (referrer_id, referee_id, code, created_at, rewarded_at) VALUES (?,?,?,?,?)",
                                (referrer["id"], user_id, ref_cookie, now, now))
                            # Extend referee's trial
                            db.execute(
                                "UPDATE orgs SET trial_ends_at = trial_ends_at + ? WHERE id=?",
                                (bonus, user_id))
                            # Extend referrer's trial
                            db.execute(
                                "UPDATE orgs SET trial_ends_at = trial_ends_at + ? WHERE id=?",
                                (bonus, referrer["id"]))
                            db.commit()
                            print(f"[referral] {email} referred by {referrer['id']} via code {ref_cookie}", flush=True)
                        except sqlite3.IntegrityError:
                            pass  # already referred
            # ── Auto-accept a pending invite addressed to this email ──────────
            # Clerk's ticket flow does not reliably land the user on
            # /invite/<token> after signup (verified: Clerk marked the
            # invitation accepted while our org invite stayed unused, so the
            # user got a personal workspace instead of the one provisioned for
            # them). Matching on the invited address makes acceptance
            # independent of wherever Clerk chooses to redirect. Only invites
            # explicitly issued to this exact address are ever accepted.
            auto_org = None
            if email:
                inv = db.execute(
                    "SELECT token, org_id, role FROM org_invites "
                    "WHERE lower(email)=? AND used_at IS NULL AND expires_at > ? "
                    "ORDER BY created_at DESC LIMIT 1",
                    (email.strip().lower(), now)).fetchone()
                if inv:
                    try:
                        with _db_lock:
                            db.execute("UPDATE org_invites SET used_at=?, used_by=? WHERE token=?",
                                       (now, user_id, inv["token"]))
                            db.execute(
                                "INSERT OR IGNORE INTO org_memberships (org_id, user_id, role, joined_at) "
                                "VALUES (?,?,?,?)",
                                (inv["org_id"], user_id, inv["role"] or "member", now))
                            db.commit()
                        auto_org = inv["org_id"]
                        print(f"[invite] auto-accepted {email} into {auto_org} at login", flush=True)
                    except Exception as e:
                        print(f"[invite] auto-accept failed for {email}: {e}", flush=True)

            cookie_val = _make_cookie(user_id)
            resp_body = json.dumps({"ok": True, "org_id": auto_org}).encode()
            sec = self._secure_cookie_flags()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(resp_body)))
            self.send_header("Set-Cookie",
                f"amux_session={cookie_val}; HttpOnly{sec}; SameSite=Lax; "
                f"Max-Age={COOKIE_MAX_AGE}; Path=/")
            if auto_org:
                self.send_header("Set-Cookie",
                    f"amux_org={auto_org}; HttpOnly{sec}; SameSite=Lax; Path=/")
            if ref_cookie:
                self.send_header("Set-Cookie",
                    f"amux_ref=; Path=/; Max-Age=0; HttpOnly{sec}; SameSite=Lax")
            self.send_header("Access-Control-Allow-Origin", "*")
            self.end_headers()
            self.wfile.write(resp_body)
            return

        # ── Unauthenticated invite: serve login with post-login redirect to invite page ──
        if path.startswith("/invite/") and self.command == "GET":
            cookies = _parse_cookies(self.headers.get("Cookie", ""))
            if not cookies.get("amux_session"):
                accept = self.headers.get("Accept", "")
                if "text/html" in accept:
                    invite_token = path[len("/invite/"):]
                    return self._serve_login(post_login_redirect=f"/invite/{invite_token}")

        # ── Resolve user: Bearer token OR session cookie ──
        # Bearer (Clerk JWT) is tried first; on failure fall through to cookie
        # so that container-injected AUTH_TOKEN headers don't block cookie auth.
        user_id = None
        email   = ""
        auth = self.headers.get("Authorization", "")
        if auth.startswith("Bearer "):
            try:
                user_id, email = verify_clerk_token(auth[7:])
            except Exception:
                pass  # fall through to cookie auth
        if not user_id:
            cookies = _parse_cookies(self.headers.get("Cookie", ""))
            session_val = cookies.get("amux_session", "")
            if session_val and not self._same_origin():
                print(f"[auth] verdict=cross_origin_refused method={self.command} path={path[:80]}", flush=True)
                return self._json({"error": "cross-origin request refused"}, 403)
            if session_val:
                try:
                    user_id = _verify_cookie(session_val)
                except ValueError as ve:
                    print(f"[auth] Cookie verify failed for {path}: {ve} cookie_len={len(session_val)}", flush=True)
                    accept = self.headers.get("Accept", "")
                    if "text/html" in accept or not path.startswith("/api/"):
                        return self._serve_login()
                    return self._json({"error": "session expired"}, 401)
        if not user_id:
            accept = self.headers.get("Accept", "")
            cookie_header = self.headers.get("Cookie", "")
            print(f"[auth] No valid auth for {path} accept={accept[:40]} cookies={cookie_header[:60]}", flush=True)
            if "text/html" in accept or not path.startswith("/api/"):
                return self._serve_login()
            return self._json({"error": "unauthorized"}, 401)

        # Upsert user
        db = get_db()
        now = int(time.time())
        trial_end_upsert = now + TRIAL_DAYS * 86400
        with _db_lock:
            row = db.execute("SELECT * FROM users WHERE id=?", (user_id,)).fetchone()
            if not row:
                import secrets as _secrets
                port = alloc_port(db)
                ref_code = _secrets.token_urlsafe(6)
                db.execute(
                    "INSERT INTO users (id, email, plan, port, created_at, last_seen, trial_ends_at, referral_code) VALUES (?,?,?,?,?,?,?,?)",
                    (user_id, email, "free", port, now, now, trial_end_upsert, ref_code))
                db.execute(
                    "INSERT OR IGNORE INTO orgs (id, name, slug, owner_id, port, plan, trial_ends_at, created_at) VALUES (?,?,?,?,?,?,?,?)",
                    (user_id, email or user_id, None, user_id, port, "free", trial_end_upsert, now))
                db.execute(
                    "INSERT OR IGNORE INTO org_memberships (org_id, user_id, role, joined_at) VALUES (?,?,?,?)",
                    (user_id, user_id, "owner", now))
                db.commit()
                row = db.execute("SELECT * FROM users WHERE id=?", (user_id,)).fetchone()
            else:
                # Backfill referral code for users created before referral program
                if not row["referral_code"]:
                    import secrets as _secrets
                    db.execute("UPDATE users SET referral_code=?, last_seen=? WHERE id=?",
                               (_secrets.token_urlsafe(6), now, user_id))
                else:
                    db.execute("UPDATE users SET last_seen=? WHERE id=?", (now, user_id))
                db.commit()
            # Ensure personal org exists (migration backfill)
            org_exists = db.execute("SELECT 1 FROM orgs WHERE id=?", (user_id,)).fetchone()
            if not org_exists and row["port"]:
                db.execute(
                    "INSERT OR IGNORE INTO orgs (id, name, slug, owner_id, port, plan, created_at) VALUES (?,?,?,?,?,?,?)",
                    (user_id, row["email"] or user_id, None, user_id, row["port"], row["plan"], row["created_at"]))
                db.execute(
                    "INSERT OR IGNORE INTO org_memberships (org_id, user_id, role, joined_at) VALUES (?,?,?,?)",
                    (user_id, user_id, "owner", row["created_at"]))
                db.commit()

        # Clerk's address, over the stored one: rows written before 2026-12-18 can hold whatever the caller typed.
        clerk_email = email or _clerk_get_email(user_id)
        user_email = clerk_email or row["email"]
        if clerk_email and clerk_email != row["email"]:
            with _db_lock:
                db.execute("UPDATE users SET email=? WHERE id=?", (clerk_email, user_id))
                db.commit()

        # ── God mode: ADMIN_EMAILS users get full access to every workspace.
        # The e2e secret (COOKIE_SECRET via X-E2E-Secret) grants the same for
        # automated tests — it already gates destructive cleanup, same trust tier.
        _e2e_hdr = self.headers.get("X-E2E-Secret", "")
        is_e2e_admin = bool(_e2e_hdr and COOKIE_SECRET
                            and hmac.compare_digest(_e2e_hdr, COOKIE_SECRET))
        is_admin = _is_admin_email(clerk_email) or is_e2e_admin  # never from the stored address

        # ── Gateway-level org/invite interceptors ─────────────────────────────

        # ── Helper: resolve org_id from cookie or default to personal ──
        def _active_org_id():
            cookies = _parse_cookies(self.headers.get("Cookie", ""))
            oid = cookies.get("amux_org", "")
            if oid:
                if is_admin and db.execute("SELECT 1 FROM orgs WHERE id=?", (oid,)).fetchone():
                    return oid  # god mode: admins may enter any workspace
                mem = db.execute("SELECT 1 FROM org_memberships WHERE org_id=? AND user_id=?", (oid, user_id)).fetchone()
                if mem:
                    return oid
            return user_id  # personal org

        # ── Helper: check if user has role in org ──
        def _has_role(org_id, *roles):
            if is_admin:
                return True  # god mode
            r = db.execute("SELECT role FROM org_memberships WHERE org_id=? AND user_id=?", (org_id, user_id)).fetchone()
            return r and r["role"] in roles

        # ── ChatGPT front door: the signed-in user's connections ──
        if path == "/api/gateway/chatgpt/grants" and self.command == "GET":
            return self._json({"grants": chatgpt_front.list_grants(_FRONT, user_id)})
        if (path.startswith("/api/gateway/chatgpt/grants/") and path.endswith("/revoke")
                and self.command == "POST" and path.count("/") == 6):
            code = chatgpt_front.revoke_for_user(_FRONT, user_id, path.split("/")[5],
                                                 lambda oid: _has_role(oid, "owner"))
            return self._json({"ok": code == 200}, code)

        # GET /invite/<token> while authenticated → show accept page
        if path.startswith("/invite/") and self.command == "GET":
            tok = path[len("/invite/"):]
            inv = db.execute(
                "SELECT org_id FROM org_invites WHERE token=? AND used_at IS NULL AND expires_at > ?",
                (tok, now)
            ).fetchone()
            if not inv:
                return self._html("<html><body style='font-family:sans-serif;background:#0a0a0a;color:#e5e5e5;display:flex;align-items:center;justify-content:center;min-height:100vh;'><div style='text-align:center'><h2 style='color:#f87171'>Invite expired or invalid</h2><p style='color:#888;margin-top:8px'>This invite link is no longer valid.</p></div></body></html>", 410)
            org = db.execute("SELECT name, owner_id FROM orgs WHERE id=?", (inv["org_id"],)).fetchone()
            org_label = org["name"] if org else "a workspace"
            if org and org["owner_id"] == user_id:
                return self._html("<html><body style='font-family:sans-serif;background:#0a0a0a;color:#e5e5e5;display:flex;align-items:center;justify-content:center;min-height:100vh;'><div style='text-align:center'><h2>That's your own invite link!</h2><p style='color:#888;margin-top:8px'>Share it with someone else.</p></div></body></html>")
            return self._serve_invite_accept(tok, org_label)

        # POST /api/gateway/invite/<token>/accept → accept invite, set amux_org, redirect
        if path.startswith("/api/gateway/invite/") and path.endswith("/accept") and self.command == "POST":
            tok = path[len("/api/gateway/invite/"):-len("/accept")]
            inv = db.execute(
                "SELECT org_id, role, email FROM org_invites WHERE token=? AND used_at IS NULL AND expires_at > ?",
                (tok, now)
            ).fetchone()
            if not inv:
                return self._json({"error": "invalid or expired invite"}, 410)
            # Email-bound invites (provisioned trials) can only be accepted by
            # the invited address — a forwarded link must not hijack the workspace.
            if inv["email"] and (user_email or "").strip().lower() != inv["email"].strip().lower():
                return self._json(
                    {"error": f"this invite was issued to {inv['email']} — sign in with that email"}, 403)
            org_id = inv["org_id"]
            role = inv["role"] or "member"
            db.execute("UPDATE org_invites SET used_at=?, used_by=? WHERE token=?",
                       (now, user_id, tok))
            db.execute(
                "INSERT OR IGNORE INTO org_memberships (org_id, user_id, role, joined_at) "
                "VALUES (?,?,?,?)", (org_id, user_id, role, now))
            db.commit()
            # Push org API key to new member's personal container
            org_row = db.execute("SELECT api_key FROM orgs WHERE id=?", (org_id,)).fetchone()
            if org_row and org_row["api_key"]:
                threading.Thread(
                    target=_push_key_to_container,
                    args=(f"amux-user-{user_id}", org_row["api_key"]),
                    daemon=True).start()
            sec = self._secure_cookie_flags()
            return self._redirect(
                self._base_url() + "/",
                extra_cookies=[f"amux_org={org_id}; HttpOnly{sec}; SameSite=Lax; Path=/"]
            )

        # POST /api/org/invites → create invite for an org
        if path == "/api/org/invites" and self.command == "POST":
            import secrets as _sec
            body = self._read_body()
            org_id = body.get("org_id", "") or _active_org_id()
            if not _has_role(org_id, "owner", "admin"):
                return self._json({"error": "must be owner or admin"}, 403)
            tok = _sec.token_urlsafe(24)
            expires = now + 7 * 86400
            db.execute(
                "INSERT INTO org_invites (token, org_id, owner_id, email, role, created_at, expires_at) "
                "VALUES (?,?,?,?,?,?,?)",
                (tok, org_id, user_id, body.get("email") or None, body.get("role", "member"), now, expires)
            )
            db.commit()
            url = f"{self._base_url()}/invite/{tok}"
            return self._json({"token": tok, "url": url, "org_id": org_id, "expires_at": expires}, 201)

        # GET /api/org/invites → list invites for orgs the user owns/admins
        if path == "/api/org/invites" and self.command == "GET":
            from urllib.parse import parse_qs
            params = parse_qs(qs)
            filter_org = params.get("org_id", [None])[0]
            if filter_org:
                owned_orgs = [filter_org] if _has_role(filter_org, "owner", "admin") else []
            else:
                owned_orgs = [r["org_id"] for r in db.execute(
                    "SELECT org_id FROM org_memberships WHERE user_id=? AND role IN ('owner','admin')", (user_id,)
                ).fetchall()]
            if not owned_orgs:
                return self._json([])
            placeholders = ",".join("?" * len(owned_orgs))
            rows = db.execute(
                f"SELECT token, org_id, email, role, created_at, expires_at, used_at, used_by "
                f"FROM org_invites WHERE org_id IN ({placeholders}) AND used_at IS NULL AND expires_at > ? "
                f"ORDER BY created_at DESC",
                (*owned_orgs, now)
            ).fetchall()
            base = self._base_url()
            return self._json([{**dict(r), "url": f"{base}/invite/{r['token']}"} for r in rows])

        # DELETE /api/org/invites/<token>
        if path.startswith("/api/org/invites/") and self.command == "DELETE":
            tok = path[len("/api/org/invites/"):]
            # Only org owner/admin can delete
            inv = db.execute("SELECT org_id FROM org_invites WHERE token=?", (tok,)).fetchone()
            if inv and _has_role(inv["org_id"], "owner", "admin"):
                db.execute("DELETE FROM org_invites WHERE token=?", (tok,))
                db.commit()
            return self._json({"ok": True})

        # ── Org CRUD ─────────────────────────────────────────────────────────

        # POST /api/gateway/orgs → create a new named org
        if path == "/api/gateway/orgs" and self.command == "POST":
            import secrets as _sec
            body = self._read_body()
            org_name = body.get("name", "").strip()
            if not org_name:
                return self._json({"error": "name is required"}, 400)
            org_id = "org_" + _sec.token_hex(8)
            org_port = alloc_port(db)
            with _db_lock:
                db.execute(
                    "INSERT INTO orgs (id, name, slug, owner_id, port, plan, created_at) VALUES (?,?,?,?,?,?,?)",
                    (org_id, org_name, body.get("slug"), user_id, org_port, "free", now))
                db.execute(
                    "INSERT INTO org_memberships (org_id, user_id, role, joined_at) VALUES (?,?,?,?)",
                    (org_id, user_id, "owner", now))
                db.commit()
            return self._json({"id": org_id, "name": org_name, "port": org_port}, 201)

        # GET /api/gateway/orgs → list orgs accessible to this user
        if path == "/api/gateway/orgs" and self.command == "GET":
            # GOD MODE LISTS EVERY WORKSPACE, NOT JUST ITS OWN MEMBERSHIPS.
            #
            # This endpoint filtered strictly on org_memberships, with no
            # is_admin branch — while GET /api/gateway/orgs/<id> twenty lines
            # below DOES check it. So an ADMIN_EMAILS user could open any org by
            # id and could not LIST them, which is the only way a human finds one
            # in the UI. hello@amux.io is a member of exactly one org (its own
            # personal workspace), so the switcher rendered a single entry and
            # god mode had nothing to switch TO.
            #
            # Reported by the owner with a screenshot: signed in on cloud.amux.io as
            # hello@amux.io and seeing only `hello-world` at /root/dev, with no
            # customer environments reachable. The switcher UI was present and
            # working the whole time (_switchOrg is in the served bundle); it was
            # being handed a one-item list.
            #
            # Read-only widening, and it matches the gate already used for org
            # DETAIL rather than inventing a second rule: same _is_admin_email /
            # is_e2e_admin predicate, no membership rows created, nothing else
            # about the request changes. Admins get role 'admin' for orgs they do
            # not belong to, and `via_god_mode` carries the actual distinction
            # from an explicit admin membership. `is_personal` stays keyed to
            # the user's OWN id so a customer's org is never mislabelled as theirs.
            # ORDERING IS LOAD-BEARING FOR ADMINS, in a way it never was for a
            # normal user with two or three orgs. Widening the list turned a
            # 1-row switcher into a 62-row one, and `ORDER BY created_at` put
            # the three customer environments at positions ~55-60, below 59
            # auto-created personal workspaces named by signup email. Every one
            # of those is a real org, so hiding them would be deciding for the
            # human what god mode may see; ordering them is not. Nothing is
            # filtered out — the customer envs are simply first.
            #
            # `o.id = o.owner_id` is exactly the personal-org test the rest of
            # this file uses (see `return user_id  # personal org`): a personal
            # org's id IS its owner's user id. It holds precisely here — 3 rows
            # with id != owner_id, and they are the 3 demo envs, nothing else.
            # So the sort is: my own workspace, then real named workspaces
            # oldest-first, then everybody's personal orgs.
            if is_admin:
                rows = db.execute(
                    "SELECT o.id, o.name, o.slug, o.owner_id, o.plan, "
                    "       COALESCE(m.role, 'admin') AS role, "
                    "       m.user_id AS membership_user_id "
                    "FROM orgs o "
                    "LEFT JOIN org_memberships m "
                    "       ON m.org_id = o.id AND m.user_id = ? "
                    "ORDER BY (o.id != ?), (o.id = o.owner_id), o.created_at",
                    (user_id, user_id)
                ).fetchall()
            else:
                rows = db.execute(
                    "SELECT o.id, o.name, o.slug, o.owner_id, o.plan, m.role, "
                    "       m.user_id AS membership_user_id "
                    "FROM org_memberships m JOIN orgs o ON m.org_id = o.id "
                    "WHERE m.user_id=? ORDER BY o.created_at",
                    (user_id,)
                ).fetchall()
            cookies = _parse_cookies(self.headers.get("Cookie", ""))
            active = cookies.get("amux_org", user_id)
            return self._json([{
                "id": r["id"], "name": r["name"], "slug": r["slug"],
                "owner_id": r["owner_id"], "plan": r["plan"], "role": r["role"],
                "is_personal": r["id"] == user_id,
                "active": r["id"] == active,
                "via_god_mode": bool(is_admin and r["membership_user_id"] is None),
            } for r in rows])

        # GET /api/gateway/orgs/<org_id> → org details
        if path.startswith("/api/gateway/orgs/") and self.command == "GET" and path.count("/") == 4 and not path.endswith("/members"):
            org_id = path.split("/")[4]
            if not is_admin and not db.execute("SELECT 1 FROM org_memberships WHERE org_id=? AND user_id=?", (org_id, user_id)).fetchone():
                return self._json({"error": "not a member"}, 403)
            org = db.execute("SELECT * FROM orgs WHERE id=?", (org_id,)).fetchone()
            if not org:
                return self._json({"error": "not found"}, 404)
            members = db.execute(
                "SELECT m.user_id, m.role, m.joined_at, u.email "
                "FROM org_memberships m JOIN users u ON m.user_id = u.id "
                "WHERE m.org_id=? ORDER BY m.joined_at", (org_id,)
            ).fetchall()
            api_key = org["api_key"] or ""
            masked_key = ("*" * (len(api_key) - 4) + api_key[-4:]) if len(api_key) > 8 else ("set" if api_key else "")
            return self._json({
                "id": org["id"], "name": org["name"], "slug": org["slug"],
                "owner_id": org["owner_id"], "plan": org["plan"],
                "has_api_key": bool(api_key),
                "api_key_hint": masked_key,
                "members": [dict(m) for m in members],
            })

        # PATCH /api/gateway/orgs/<org_id> → update org
        if path.startswith("/api/gateway/orgs/") and self.command == "PATCH" and path.count("/") == 4:
            org_id = path.split("/")[4]
            if not _has_role(org_id, "owner", "admin"):
                return self._json({"error": "must be owner or admin"}, 403)
            body = self._read_body()
            updates = []
            params = []
            if "name" in body:
                updates.append("name=?")
                params.append(body["name"])
            if "slug" in body:
                updates.append("slug=?")
                params.append(body["slug"])
            if "api_key" in body:
                if not _api_key_ok(body["api_key"]):
                    return self._json({"error": "api_key must be one key: letters, digits, _ and -"}, 400)
                updates.append("api_key=?")
                params.append(body["api_key"])
            if updates:
                params.append(org_id)
                with _db_lock:
                    db.execute(f"UPDATE orgs SET {','.join(updates)} WHERE id=?", params)
                    db.commit()
            # If API key was updated, write it into the running container's server.env
            if "api_key" in body:
                _push_org_api_key(org_id, body["api_key"])
            return self._json({"ok": True})

        # DELETE /api/gateway/orgs/<org_id> → delete org (owner only, not personal)
        if path.startswith("/api/gateway/orgs/") and self.command == "DELETE" and path.count("/") == 4:
            org_id = path.split("/")[4]
            if org_id == user_id:
                return self._json({"error": "cannot delete personal workspace"}, 400)
            if not _has_role(org_id, "owner"):
                return self._json({"error": "must be owner"}, 403)
            org = db.execute("SELECT port FROM orgs WHERE id=?", (org_id,)).fetchone()
            if org:
                try:
                    d = _compose_dir(org_id)
                    if os.path.isdir(d):
                        subprocess.run(["docker", "compose", "down", "--remove-orphans", "-v"],
                                       cwd=d, capture_output=True, timeout=30)
                        import shutil
                        shutil.rmtree(d, ignore_errors=True)
                except Exception as e:
                    print(f"[docker] failed to tear down {org_id}: {e}", flush=True)
                with _db_lock:
                    db.execute("DELETE FROM org_memberships WHERE org_id=?", (org_id,))
                    db.execute("DELETE FROM org_invites WHERE org_id=?", (org_id,))
                    db.execute("DELETE FROM orgs WHERE id=?", (org_id,))
                    db.commit()
            return self._json({"ok": True})

        # GET /api/gateway/orgs/<org_id>/members → list members
        if path.startswith("/api/gateway/orgs/") and path.endswith("/members") and self.command == "GET":
            org_id = path.split("/")[4]
            if not is_admin and not db.execute("SELECT 1 FROM org_memberships WHERE org_id=? AND user_id=?", (org_id, user_id)).fetchone():
                return self._json({"error": "not a member"}, 403)
            rows = db.execute(
                "SELECT m.user_id, m.role, m.joined_at, u.email "
                "FROM org_memberships m JOIN users u ON m.user_id = u.id "
                "WHERE m.org_id=? ORDER BY m.joined_at", (org_id,)
            ).fetchall()
            return self._json([dict(r) for r in rows])

        # DELETE /api/gateway/orgs/<org_id>/members/<user_id> → remove member
        if path.startswith("/api/gateway/orgs/") and "/members/" in path and self.command == "DELETE":
            parts = path.split("/")
            org_id = parts[4]
            target_uid = parts[6]
            if not _has_role(org_id, "owner", "admin"):
                return self._json({"error": "must be owner or admin"}, 403)
            if target_uid == user_id:
                return self._json({"error": "cannot remove yourself"}, 400)
            with _db_lock:
                db.execute("DELETE FROM org_memberships WHERE org_id=? AND user_id=?", (org_id, target_uid))
                db.commit()
            return self._json({"ok": True})

        # PATCH /api/gateway/orgs/<org_id>/members/<user_id> → change role
        if path.startswith("/api/gateway/orgs/") and "/members/" in path and self.command == "PATCH":
            parts = path.split("/")
            org_id = parts[4]
            target_uid = parts[6]
            if not _has_role(org_id, "owner"):
                return self._json({"error": "must be owner"}, 403)
            body = self._read_body()
            new_role = body.get("role", "member")
            if new_role not in ("owner", "admin", "member"):
                return self._json({"error": "invalid role"}, 400)
            with _db_lock:
                db.execute("UPDATE org_memberships SET role=? WHERE org_id=? AND user_id=?", (new_role, org_id, target_uid))
                db.commit()
            return self._json({"ok": True})

        # POST /api/gateway/switch-org → set amux_org cookie
        if path == "/api/gateway/switch-org" and self.command == "POST":
            body = self._read_body()
            org_id = body.get("org_id", "").strip()
            sec = self._secure_cookie_flags()
            wants_json = "application/json" in self.headers.get("Accept", "")

            def switched(cookie, target):
                # Browser fetch used to follow the redirect below into the
                # selected tenant container. A sleeping tenant then made this
                # CONTROL-PLANE write hang/fail, after its Set-Cookie had
                # already changed the context. JSON acknowledgement lets the
                # client reload deliberately and show the gateway's normal
                # starting screen without coupling the switch to tenant health.
                print(f"[org-switch] actor={user_email or user_id} target={target} "
                      f"verdict=switched response={'json' if wants_json else 'redirect'}",
                      flush=True)
                if wants_json:
                    return self._json(
                        {"ok": True, "org_id": target},
                        extra_cookies=[cookie],
                    )
                return self._redirect(self._base_url() + "/", extra_cookies=[cookie])

            if org_id == user_id or not org_id:
                # Switch back to personal workspace
                return switched(
                    f"amux_org=; Max-Age=0; Path=/; HttpOnly{sec}; SameSite=Lax",
                    user_id,
                )
            member_row = db.execute(
                "SELECT 1 FROM org_memberships WHERE org_id=? AND user_id=?",
                (org_id, user_id)
            ).fetchone()
            if not member_row and not (is_admin and db.execute("SELECT 1 FROM orgs WHERE id=?", (org_id,)).fetchone()):
                return self._json({"error": "not a member of this workspace"}, 403)
            return switched(
                f"amux_org={org_id}; HttpOnly{sec}; SameSite=Lax; Path=/",
                org_id,
            )

        # GET /api/gateway/members → list members of active org (backward compat)
        if path == "/api/gateway/members" and self.command == "GET":
            active_org = _active_org_id()
            rows = db.execute(
                "SELECT m.user_id AS member_id, u.email, m.role, m.joined_at "
                "FROM org_memberships m JOIN users u ON m.user_id = u.id "
                "WHERE m.org_id=? AND m.user_id != ? ORDER BY m.joined_at",
                (active_org, active_org)  # exclude the org itself for personal orgs
            ).fetchall()
            return self._json([dict(r) for r in rows])

        # DELETE /api/gateway/members/<member_id> → remove from active org (backward compat)
        if path.startswith("/api/gateway/members/") and self.command == "DELETE":
            mid = path[len("/api/gateway/members/"):]
            active_org = _active_org_id()
            if not _has_role(active_org, "owner", "admin"):
                return self._json({"error": "must be owner or admin"}, 403)
            with _db_lock:
                db.execute("DELETE FROM org_memberships WHERE org_id=? AND user_id=?", (active_org, mid))
                db.commit()
            return self._json({"ok": True})

        # ── Stripe billing (authenticated, org-scoped) ─────────────────────────
        if path == "/api/stripe/checkout" and self.command == "POST":
            if not STRIPE_SECRET_KEY or not STRIPE_PRO_PRICE_ID:
                return self._json({"error": "billing not configured"}, 503)
            body = self._read_body()
            billing = body.get("billing", "monthly")  # "monthly" or "annual"
            target_org = body.get("org_id", "") or _active_org_id()
            if not _has_role(target_org, "owner", "admin"):
                return self._json({"error": "must be owner or admin to manage billing"}, 403)
            # The UI now offers only the $5k platform plan, but monthly/annual
            # stay wired so existing links and any backend flow keep working.
            # STRIPE_PLATFORM_PRICE_ID MUST point at the real $5k price — if it
            # is unset we refuse rather than quietly charging the $20 plan to
            # someone who was shown $5,000.
            if billing == "platform":
                if not STRIPE_PLATFORM_PRICE_ID:
                    return self._json({"error": "The $5,000 platform plan is not configured yet — "
                                                "please contact hello@amux.io and we'll get you set up."}, 503)
                price_id = STRIPE_PLATFORM_PRICE_ID
            elif billing == "annual" and STRIPE_ANNUAL_PRICE_ID:
                price_id = STRIPE_ANNUAL_PRICE_ID
            else:
                price_id = STRIPE_PRO_PRICE_ID
            import stripe
            stripe.api_key = STRIPE_SECRET_KEY
            base = self._base_url()
            org_row = db.execute("SELECT stripe_customer_id, trial_ends_at FROM orgs WHERE id=?", (target_org,)).fetchone()
            has_had_trial = org_row and (org_row["stripe_customer_id"] or org_row["trial_ends_at"])
            line_items = [{"price": price_id, "quantity": 1}]
            # Trial upgrade: one-time onboarding platform fee ahead of the subscription
            if body.get("platform_fee") and STRIPE_PLATFORM_FEE_PRICE_ID:
                line_items.insert(0, {"price": STRIPE_PLATFORM_FEE_PRICE_ID, "quantity": 1})
            checkout_params = dict(
                mode="subscription",
                line_items=line_items,
                client_reference_id=target_org,  # org_id as reference
                success_url=base + "/?billing=success",
                cancel_url=base + "/?billing=cancel",
                allow_promotion_codes=True,
            )
            if org_row and org_row["stripe_customer_id"]:
                checkout_params["customer"] = org_row["stripe_customer_id"]
            else:
                checkout_params["customer_email"] = user_email
            if not has_had_trial and TRIAL_DAYS > 0:
                checkout_params["subscription_data"] = {
                    "trial_period_days": TRIAL_DAYS,
                }
            try:
                session = stripe.checkout.Session.create(**checkout_params)
            except stripe._error.InvalidRequestError as e:
                if "No such customer" in str(e):
                    db.execute("UPDATE orgs SET stripe_customer_id=NULL WHERE id=?", (target_org,))
                    db.execute("UPDATE users SET stripe_customer_id=NULL WHERE id=?", (target_org,))
                    db.commit()
                    checkout_params.pop("customer", None)
                    checkout_params["customer_email"] = user_email
                    session = stripe.checkout.Session.create(**checkout_params)
                else:
                    return self._json({"error": str(e)}, 400)
            except Exception as e:
                return self._json({"error": f"stripe error: {e}"}, 500)
            return self._json({"url": session.url})

        if path == "/api/stripe/portal" and self.command == "POST":
            if not STRIPE_SECRET_KEY:
                return self._json({"error": "billing not configured"}, 503)
            body = self._read_body()
            target_org = body.get("org_id", "") or _active_org_id()
            if not _has_role(target_org, "owner", "admin"):
                return self._json({"error": "must be owner or admin to manage billing"}, 403)
            org_row = db.execute("SELECT stripe_customer_id FROM orgs WHERE id=?", (target_org,)).fetchone()
            cust_id = org_row["stripe_customer_id"] if org_row else None
            if not cust_id:
                return self._json({"error": "no billing account"}, 404)
            import stripe
            stripe.api_key = STRIPE_SECRET_KEY
            base = self._base_url()
            ps = stripe.billing_portal.Session.create(
                customer=cust_id,
                return_url=base + "/",
            )
            return self._json({"url": ps.url})

        if path == "/api/stripe/status" and self.command == "GET":
            target_org = _active_org_id()
            org_row = db.execute(
                "SELECT plan, stripe_customer_id, trial_ends_at, budget_usd, spend_usd "
                "FROM orgs WHERE id=?", (target_org,)).fetchone()
            now_ts = int(time.time())
            trial_ends = org_row["trial_ends_at"] if org_row else None
            in_trial = bool(trial_ends and trial_ends > now_ts)
            budget = org_row["budget_usd"] if org_row else None
            spend = (org_row["spend_usd"] or 0) if org_row else 0
            return self._json({
                "plan": org_row["plan"] if org_row else "free",
                "has_billing": bool(org_row and org_row["stripe_customer_id"]),
                "stripe_configured": bool(STRIPE_SECRET_KEY),
                "trial_ends_at": trial_ends,
                "in_trial": in_trial,
                "trial_days": TRIAL_DAYS,
                "has_annual": bool(STRIPE_ANNUAL_PRICE_ID),
                "has_platform_fee": bool(STRIPE_PLATFORM_FEE_PRICE_ID),
                "budget_usd": budget,
                "spend_usd": round(spend, 4),
                "budget_remaining_usd": (round(max(0.0, budget - spend), 4)
                                         if budget is not None else None),
                "is_admin": is_admin,
                "org_id": target_org,
            })

        # ── Referral page (HTML) ──────────────────────────────────────────────
        if path == "/referrals" and self.command == "GET":
            html = _REFERRAL_HTML.replace("__BONUS_DAYS__", str(REFERRAL_BONUS_DAYS))
            return self._html(html)

        # ── Referral program ───────────────────────────────────────────────────
        if path == "/api/gateway/referral" and self.command == "GET":
            urow = db.execute("SELECT referral_code FROM users WHERE id=?", (user_id,)).fetchone()
            code = urow["referral_code"] if urow else None
            count = db.execute(
                "SELECT COUNT(*) as n FROM referrals WHERE referrer_id=?", (user_id,)
            ).fetchone()["n"]
            return self._json({
                "referral_code": code,
                "referral_url": f"{self._base_url()}/ref/{code}" if code else None,
                "referrals_count": count,
                "bonus_days_earned": count * REFERRAL_BONUS_DAYS,
                "bonus_days_per_referral": REFERRAL_BONUS_DAYS,
            })

        if path == "/api/gateway/referrals" and self.command == "GET":
            rows = db.execute(
                "SELECT r.referee_id, u.email, r.created_at, r.rewarded_at "
                "FROM referrals r JOIN users u ON r.referee_id = u.id "
                "WHERE r.referrer_id=? ORDER BY r.created_at DESC", (user_id,)
            ).fetchall()
            return self._json({"referrals": [dict(r) for r in rows], "count": len(rows)})

        # ── Promo code: redeem ───────────────────────────────────────────────
        if path == "/api/gateway/promo" and self.command == "POST":
            length = int(self.headers.get("Content-Length", 0))
            body = json.loads(self.rfile.read(length)) if length else {}
            code = body.get("code", "").strip()
            if not code:
                return self._json({"error": "code is required"}, 400)
            now = int(time.time())
            with _db_lock:
                promo = db.execute("SELECT * FROM promo_codes WHERE code=?", (code,)).fetchone()
                if not promo:
                    return self._json({"error": "invalid promo code"}, 404)
                if promo["expires_at"] and now > promo["expires_at"]:
                    return self._json({"error": "promo code has expired"}, 410)
                if promo["max_uses"] and promo["used_count"] >= promo["max_uses"]:
                    return self._json({"error": "promo code has been fully redeemed"}, 410)
                # Check if user already redeemed this code
                existing = db.execute(
                    "SELECT 1 FROM promo_redemptions WHERE code=? AND user_id=?", (code, user_id)
                ).fetchone()
                if existing:
                    return self._json({"error": "you already redeemed this code"}, 409)
                bonus = promo["bonus_days"] * 86400
                org_id = _active_org_id()
                db.execute(
                    "INSERT INTO promo_redemptions (code, user_id, created_at) VALUES (?,?,?)",
                    (code, user_id, now))
                db.execute("UPDATE promo_codes SET used_count = used_count + 1 WHERE code=?", (code,))
                db.execute("UPDATE orgs SET trial_ends_at = MAX(trial_ends_at, ?) + ? WHERE id=?",
                           (now, bonus, org_id))
                db.commit()
            print(f"[promo] {user_email} redeemed code '{code}' for +{promo['bonus_days']} days", flush=True)
            return self._json({"ok": True, "bonus_days": promo["bonus_days"]})

        # ── Admin: promo code management ─────────────────────────────────────
        if path == "/api/gateway/admin/promo" and self.command == "POST":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            length = int(self.headers.get("Content-Length", 0))
            body = json.loads(self.rfile.read(length)) if length else {}
            code = body.get("code", "").strip()
            bonus_days = int(body.get("bonus_days", 7))
            max_uses = body.get("max_uses")  # None = unlimited
            expires_at = body.get("expires_at")  # Unix timestamp or None
            if not code:
                return self._json({"error": "code is required"}, 400)
            now = int(time.time())
            try:
                db.execute(
                    "INSERT INTO promo_codes (code, bonus_days, max_uses, expires_at, created_at) VALUES (?,?,?,?,?)",
                    (code, bonus_days, max_uses, expires_at, now))
                db.commit()
            except sqlite3.IntegrityError:
                return self._json({"error": "code already exists"}, 409)
            print(f"[promo] admin created code '{code}' bonus={bonus_days}d max_uses={max_uses}", flush=True)
            return self._json({"ok": True, "code": code, "bonus_days": bonus_days})

        if path == "/api/gateway/admin/promos" and self.command == "GET":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            rows = db.execute("SELECT * FROM promo_codes ORDER BY created_at DESC").fetchall()
            return self._json({"promo_codes": [dict(r) for r in rows]})

        # ── Admin: gateway logs ───────────────────────────────────────────────
        if path.startswith("/api/gateway/logs") and self.command == "GET":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)

            from urllib.parse import parse_qs
            params = parse_qs(qs)
            lines = int(params.get("lines", ["200"])[0])
            search = params.get("search", [""])[0].lower()
            source = params.get("source", ["gateway"])[0]  # gateway | container

            if source == "container":
                org_id = params.get("org_id", [""])[0] or _active_org_id()
                # Verify user is a member of this org (admins bypass — god mode)
                with _db_lock:
                    if not is_admin and not db.execute("SELECT 1 FROM org_memberships WHERE org_id=? AND user_id=?", (org_id, user_id)).fetchone():
                        return self._json({"error": "not a member of this workspace"}, 403)
                try:
                    result = subprocess.run(
                        ["docker", "logs", "--tail", str(lines), f"amux-user-{org_id}"],
                        capture_output=True, text=True, timeout=10)
                    raw = (result.stdout + result.stderr).strip().split("\n")
                except Exception as e:
                    return self._json({"error": f"docker logs failed: {e}"}, 500)
            else:
                try:
                    with open(GATEWAY_LOG, "r") as f:
                        raw = f.readlines()
                    raw = [l.rstrip("\n") for l in raw[-max(lines, 1):]]
                except FileNotFoundError:
                    raw = []

            if search:
                raw = [l for l in raw if search in l.lower()]

            return self._json({"lines": raw[-lines:], "count": len(raw), "source": source})

        # ── Admin: list containers ────────────────────────────────────────────
        if path == "/api/gateway/admin/containers" and self.command == "GET":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            try:
                result = subprocess.run(
                    ["docker", "ps", "--filter", "name=amux-user-", "--format",
                     "{{.Names}}\t{{.Status}}\t{{.Ports}}"],
                    capture_output=True, text=True, timeout=10)
                containers = []
                for line in result.stdout.strip().split("\n"):
                    if not line.strip():
                        continue
                    parts = line.split("\t", 2)
                    containers.append({
                        "name": parts[0],
                        "status": parts[1] if len(parts) > 1 else "",
                        "ports": parts[2] if len(parts) > 2 else "",
                    })
                return self._json({"containers": containers, "count": len(containers)})
            except Exception as e:
                return self._json({"error": str(e)}, 500)

        # ── Admin: list users + orgs overview ─────────────────────────────────
        if path == "/api/gateway/admin/users" and self.command == "GET":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            rows = db.execute(
                "SELECT u.id, u.email, u.plan, u.created_at, u.last_seen, "
                "  (SELECT COUNT(*) FROM orgs WHERE owner_id=u.id) AS org_count "
                "FROM users u ORDER BY u.last_seen DESC"
            ).fetchall()
            users = [{
                "id": r["id"], "email": r["email"], "plan": r["plan"],
                "created_at": r["created_at"], "last_seen": r["last_seen"],
                "org_count": r["org_count"],
            } for r in rows]
            return self._json({"users": users, "count": len(users)})

        # ── Admin: DB query (read-only) ───────────────────────────────────────
        if path == "/api/gateway/admin/query" and self.command == "POST":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            body = self._read_body()
            sql = body.get("sql", "").strip()
            if not sql:
                return self._json({"error": "missing sql"}, 400)
            # Block writes
            first_word = sql.split()[0].upper() if sql.split() else ""
            if first_word not in ("SELECT", "PRAGMA", "EXPLAIN"):
                return self._json({"error": "read-only queries only"}, 403)
            try:
                rows = db.execute(sql).fetchall()
                result = [dict(r) for r in rows]
                return self._json({"rows": result, "count": len(result)})
            except Exception as e:
                return self._json({"error": str(e)}, 400)

        # ── Admin: provision a trial workspace by email ───────────────────────
        # Creates an org with a spend budget + trial expiry, adds all admins as
        # members (god mode also applies dynamically), emails a Clerk invitation
        # that lands on the invite-accept page, and pre-injects our API key so
        # the workspace works before the user brings any keys.
        if path == "/api/gateway/admin/provision" and self.command == "POST":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            import secrets as _sec
            body = self._read_body()
            invitee = (body.get("email") or "").strip().lower()
            if not invitee or "@" not in invitee:
                return self._json({"error": "valid email required"}, 400)
            trial_days = int(body.get("trial_days", TRIAL_DAYS))
            budget = body.get("budget_usd", TRIAL_BUDGET_USD)
            budget = float(budget) if budget is not None else None
            org_name = (body.get("name") or "").strip() or f"{invitee} (trial)"
            notify = body.get("notify", True)
            # Only store an EXPLICITLY supplied per-org key. The house key must
            # never be copied into an org row — provisioned workspaces reach
            # Anthropic through the gateway proxy, which keeps the real key on
            # the host where a trial user with shell access cannot read it.
            prov_key = (body.get("api_key") or "").strip() or None
            org_id = "org_" + _sec.token_hex(8)
            trial_end = now + trial_days * 86400
            with _db_lock:
                org_port = alloc_port(db)
                db.execute(
                    "INSERT INTO orgs (id, name, slug, owner_id, port, plan, trial_ends_at, api_key, created_at, budget_usd) "
                    "VALUES (?,?,?,?,?,?,?,?,?,?)",
                    (org_id, org_name, None, user_id, org_port, "free", trial_end, prov_key, now, budget))
                db.execute(
                    "INSERT INTO org_memberships (org_id, user_id, role, joined_at) VALUES (?,?,?,?)",
                    (org_id, user_id, "owner", now))
                if ADMIN_EMAILS:
                    ph = ",".join("?" * len(ADMIN_EMAILS))
                    for arow in db.execute(
                            f"SELECT id FROM users WHERE email IN ({ph})",
                            tuple(ADMIN_EMAILS)).fetchall():
                        db.execute(
                            "INSERT OR IGNORE INTO org_memberships (org_id, user_id, role, joined_at) VALUES (?,?,?,?)",
                            (org_id, arow["id"], "admin", now))
                tok = _sec.token_urlsafe(24)
                db.execute(
                    "INSERT INTO org_invites (token, org_id, owner_id, email, role, created_at, expires_at) "
                    "VALUES (?,?,?,?,?,?,?)",
                    (tok, org_id, user_id, invitee, "admin", now, trial_end))
                db.commit()
            invite_url = f"{self._base_url()}/invite/{tok}"
            if notify:
                sent, clerk_detail = _clerk_send_invitation(invitee, invite_url)
            else:
                sent, clerk_detail = False, "notify disabled"
            print(f"[provision] {user_email or 'e2e'} provisioned {org_id} for {invitee} "
                  f"trial={trial_days}d budget={budget} invite_sent={sent}", flush=True)
            return self._json({
                "org_id": org_id, "port": org_port, "email": invitee,
                "invite_url": invite_url, "invite_token": tok,
                "trial_ends_at": trial_end, "budget_usd": budget,
                "clerk_invitation_sent": bool(sent),
                "clerk_detail": "" if sent else clerk_detail,
                "api_key_provisioned": bool(prov_key),
                # How this workspace will talk to Claude. "proxy" = gateway holds
                # the key; "org_key" = an explicit per-org key was supplied;
                # "none" = the user must bring their own (house key unset).
                "claude_auth": ("org_key" if prov_key
                                else ("proxy" if ANTHROPIC_API_KEY else "none")),
            }, 201)

        # ── Admin: list all orgs with trial/budget/spend state ────────────────
        if path == "/api/gateway/admin/orgs" and self.command == "GET":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            rows = db.execute(
                "SELECT o.id, o.name, o.owner_id, o.plan, o.port, o.trial_ends_at, "
                "o.budget_usd, o.spend_usd, o.spend_checked_at, o.created_at, "
                "u.email AS owner_email "
                "FROM orgs o LEFT JOIN users u ON u.id = o.owner_id "
                "ORDER BY o.created_at DESC").fetchall()
            out = []
            for r in rows:
                d = dict(r)
                d["running"] = container_running(r["id"])
                d["members"] = [dict(m) for m in db.execute(
                    "SELECT m.user_id, m.role, u.email FROM org_memberships m "
                    "LEFT JOIN users u ON u.id = m.user_id WHERE m.org_id=?", (r["id"],)).fetchall()]
                # Who is this workspace FOR. owner_email cannot answer that: an
                # admin-provisioned org is owned by the acting admin, so every
                # prospect workspace reads owner@mixpeek.com and the one field
                # that distinguishes them sat in org_invites, which no endpoint
                # returned. A session trying to map orgs to prospects had to
                # hand-write SQL through /admin/query to find it.
                # invite_email is the OLDEST invite — the address the workspace
                # was provisioned for. Later invites are usually teammates added
                # afterwards, so newest-first would name the wrong person.
                invites = [dict(i) for i in db.execute(
                    "SELECT email, role, created_at FROM org_invites WHERE org_id=? "
                    "ORDER BY created_at ASC", (r["id"],)).fetchall()]
                d["invites"] = invites
                d["invite_email"] = invites[0]["email"] if invites else None
                out.append(d)
            return self._json({"orgs": out, "count": len(out)})

        # ── Admin: update an org's trial/budget/plan ──────────────────────────
        _adm_org_m = re.match(r"^/api/gateway/admin/orgs/([^/]+)$", path)
        if _adm_org_m and self.command == "PATCH":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            oid = _adm_org_m.group(1)
            if not db.execute("SELECT 1 FROM orgs WHERE id=?", (oid,)).fetchone():
                return self._json({"error": "org not found"}, 404)
            body = self._read_body()
            updates, params = [], []
            if "budget_usd" in body:
                updates.append("budget_usd=?")
                params.append(float(body["budget_usd"]) if body["budget_usd"] is not None else None)
            if "trial_days_from_now" in body:
                updates.append("trial_ends_at=?")
                params.append(now + int(body["trial_days_from_now"]) * 86400)
            elif "trial_ends_at" in body:
                updates.append("trial_ends_at=?")
                params.append(int(body["trial_ends_at"]))
            if body.get("plan") in ("free", "pro"):
                updates.append("plan=?")
                params.append(body["plan"])
            if not updates:
                return self._json({"error": "nothing to update"}, 400)
            with _db_lock:
                db.execute(f"UPDATE orgs SET {','.join(updates)} WHERE id=?", (*params, oid))
                db.commit()
            return self._json({"ok": True})

        # ── Admin: re-apply Claude auth to a RUNNING container ────────────────
        # Proxy env is written at container start, so an org booted before the
        # house key existed sits at Claude's login prompt forever. This rewrites
        # server.env and reloads the in-container server so it takes effect
        # without destroying the workspace.
        _adm_auth_m = re.match(r"^/api/gateway/admin/orgs/([^/]+)/refresh-auth$", path)
        if _adm_auth_m and self.command == "POST":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            oid = _adm_auth_m.group(1)
            org_row = db.execute("SELECT id FROM orgs WHERE id=?", (oid,)).fetchone()
            if not org_row:
                return self._json({"error": "org not found"}, 404)
            wrote = _write_proxy_env(oid)
            reloaded = False
            if wrote:
                # server.env is read into the process environment at startup, and
                # amux-server.py is bind-mounted read-only so it cannot be touched
                # from inside. Restart the container so the new credentials reach
                # the process — and therefore the tmux panes agents run in.
                r = subprocess.run(["docker", "restart", f"amux-user-{oid}"],
                                   capture_output=True, timeout=90)
                reloaded = r.returncode == 0
                if reloaded:
                    for _ in range(30):
                        time.sleep(2)
                        if container_healthy(oid):
                            break
            return self._json({"ok": True, "proxy_env_written": wrote,
                               "server_reloaded": reloaded,
                               "mode": "proxy" if wrote else ("org_key" if _resolve_api_key(db, oid) else "none"),
                               "note": "restart sessions so agents inherit the new environment"})

        # ── Admin: force a spend refresh (and enforce) for one org ────────────
        _adm_spend_m = re.match(r"^/api/gateway/admin/orgs/([^/]+)/refresh-spend$", path)
        if _adm_spend_m and self.command == "POST":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            oid = _adm_spend_m.group(1)
            org = db.execute("SELECT id, port, budget_usd, plan, spend_usd FROM orgs WHERE id=?", (oid,)).fetchone()
            if not org or not org["port"]:
                return self._json({"error": "org not found"}, 404)
            spend = _refresh_org_spend(db, oid, org["port"])
            effective = spend if spend is not None else (org["spend_usd"] or 0)
            enforced = False
            stopped = []
            if (org["budget_usd"] is not None and org["plan"] != "pro"
                    and effective >= org["budget_usd"]):
                stopped = _stop_org_sessions(org["port"])
                enforced = True
            return self._json({"ok": True, "spend_usd": effective,
                               "budget_usd": org["budget_usd"],
                               "refreshed": spend is not None,
                               "enforced": enforced, "sessions_stopped": stopped})

        # ── Admin: cleanup user container + DB records (e2e test support) ─────
        _cleanup_match = re.match(r"^/api/gateway/admin/cleanup/(.+)$", path)
        if _cleanup_match and self.command == "DELETE":
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            target_uid = _cleanup_match.group(1)
            stopped = False
            try:
                stop_container(target_uid)
                stopped = True
            except Exception as e:
                print(f"[admin] cleanup stop_container({target_uid}) failed: {e}", flush=True)
            try:
                db.execute("DELETE FROM users WHERE id=?", (target_uid,))
                db.execute("DELETE FROM orgs WHERE id=?", (target_uid,))
                db.execute("DELETE FROM org_memberships WHERE user_id=?", (target_uid,))
                db.execute("DELETE FROM org_memberships WHERE org_id=?", (target_uid,))
                db.execute("DELETE FROM org_invites WHERE org_id=?", (target_uid,))
                db.commit()
            except Exception as e:
                print(f"[admin] cleanup DB for {target_uid} failed: {e}", flush=True)
            return self._json({"ok": True, "container_stopped": stopped})

        # ── Unmatched /api/gateway/admin/* → 404, never the container proxy ───
        # AC-235: a DELETE to /api/gateway/admin/orgs/<id> (a route that does not
        # exist — org teardown is DELETE /api/gateway/orgs/<id>, no "admin") fell
        # through to the proxy below, which woke a container and answered
        # `{"error":"starting"} 503`. A 503 is health-shaped, so five identical
        # failures read as "the host is sick" and sent two rounds of diagnosis at
        # a box that was idle and answering GETs in 4s. The gateway knew the route
        # did not exist and said "service unavailable" instead.
        #
        # Anything under /api/gateway/admin/ is a control-plane call, never
        # something an org container should serve. Answer for it here and name the
        # routes, so a wrong verb or a wrong path is self-correcting rather than
        # indistinguishable from an outage.
        if path.startswith("/api/gateway/admin/"):
            if not is_admin:
                return self._json({"error": "forbidden"}, 403)
            return self._json({
                "error": "no such admin route",
                "method": self.command,
                "path": path,
                # Keep this list complete — an INCOMPLETE list is its own bug: the
                # first draft named 5 of the 11 routes, which would send a caller
                # hunting for a route that exists. Verify against the handlers above
                # when adding one.
                "routes": [
                    "POST   /api/gateway/admin/promo",
                    "GET    /api/gateway/admin/promos",
                    "GET    /api/gateway/admin/containers",
                    "GET    /api/gateway/admin/users",
                    "POST   /api/gateway/admin/query",
                    "POST   /api/gateway/admin/provision",
                    "GET    /api/gateway/admin/orgs",
                    "PATCH  /api/gateway/admin/orgs/<org_id>",
                    "POST   /api/gateway/admin/orgs/<org_id>/refresh-auth",
                    "POST   /api/gateway/admin/orgs/<org_id>/refresh-spend",
                    "DELETE /api/gateway/admin/cleanup/<user_id>",
                ],
                "hint": "to delete an org use DELETE /api/gateway/orgs/<org_id> (owner only, no 'admin' segment)",
            }, 404)

        # ── Determine target container via active org ─────────────────────────
        active_org = _active_org_id()
        org_data = db.execute(
            "SELECT id, port, plan, trial_ends_at, budget_usd, spend_usd, spend_checked_at FROM orgs WHERE id=?",
            (active_org,)).fetchone()
        if not org_data or not org_data["port"]:
            return self._json({"error": "workspace not found"}, 404)
        target_org_id = org_data["id"]
        target_port = org_data["port"]

        # ── Hard gate: block expired free-plan users ─────────────────────────
        # Allow through: pro users, users still in trial, billing/gateway API calls, admins
        if org_data["plan"] != "pro" and not is_admin:
            trial_end = org_data["trial_ends_at"] or 0
            if trial_end < now:
                # Trial expired — allow only billing and gateway endpoints
                _allowed_prefixes = ("/api/stripe/", "/api/gateway/", "/api/cloud-")
                if not any(path.startswith(p) for p in _allowed_prefixes):
                    accept = self.headers.get("Accept", "")
                    if "text/html" in accept or not path.startswith("/api/"):
                        return self._html(_UPGRADE_HTML)
                    return self._json({"error": "trial_expired", "upgrade_url": "/upgrade"}, 402)

        # ── Budget freshness: re-read spend inline when close to the cap ─────
        # The poller alone leaves a window where an org can burn past its cap
        # between cycles. Once an org is near the cap, refresh synchronously
        # (one loopback call) so the gate below decides on current numbers.
        if (org_data["budget_usd"] and org_data["plan"] != "pro" and not is_admin
                and (org_data["spend_usd"] or 0) >= org_data["budget_usd"] * BUDGET_NEAR_FRACTION
                and now - (org_data["spend_checked_at"] or 0) >= 20
                and container_running(target_org_id)):
            _fresh = _refresh_org_spend(db, target_org_id, target_port)
            if _fresh is not None:
                if _enforce_budget(db, org_data, _fresh):
                    pass  # sessions stopped; the gate below serves the upgrade path
                org_data = db.execute(
                    "SELECT id, port, plan, trial_ends_at, budget_usd, spend_usd, spend_checked_at FROM orgs WHERE id=?",
                    (target_org_id,)).fetchone()

        # ── Hard gate: budget-capped trials that used up their spend ─────────
        if (org_data["budget_usd"] is not None and org_data["plan"] != "pro"
                and not is_admin
                and (org_data["spend_usd"] or 0) >= org_data["budget_usd"]):
            _allowed_prefixes = ("/api/stripe/", "/api/gateway/", "/api/cloud-")
            if not any(path.startswith(p) for p in _allowed_prefixes):
                accept = self.headers.get("Accept", "")
                if "text/html" in accept or not path.startswith("/api/"):
                    page = (_BUDGET_HTML
                            .replace("__SPENT__", f"{(org_data['spend_usd'] or 0):.2f}")
                            .replace("__BUDGET__", f"{org_data['budget_usd']:.2f}"))
                    return self._html(page)
                return self._json({"error": "budget_exceeded",
                                   "spend_usd": round(org_data["spend_usd"] or 0, 2),
                                   "budget_usd": org_data["budget_usd"]}, 402)

        # Refresh user's last_seen
        db.execute("UPDATE users SET last_seen=? WHERE id=?", (now, user_id))
        db.commit()

        # Wake target container if needed
        if not container_healthy(target_org_id):
            _ensure_container_starting(target_org_id, target_port)
            accept = self.headers.get("Accept", "")
            if "text/html" in accept or not path.startswith("/api/"):
                return self._html(_STARTING_HTML)
            return self._json({"error": "starting", "retry_after": 3}, 503)

        proxy(self, target_port, path, qs, user_email=user_email, user_id=target_org_id)

    def end_headers(self):
        BaseHTTPRequestHandler.end_headers(self)
        sink = getattr(self, "_head_sink", None)
        if sink:
            sink.drop = True   # headers are out; suppress the body for HEAD

    def do_HEAD(self):
        # BaseHTTPRequestHandler has no do_HEAD, so every HEAD was answered with
        # 501 and never relayed down a tunnel. Run the normal GET path but drop
        # the body once headers are sent, keeping Content-Length accurate.
        real = self.wfile
        sink = _HeadSink(real)
        self._head_sink = sink
        self.wfile = sink
        try:
            self._handle()
        finally:
            self.wfile = real
            self._head_sink = None

    def do_GET(self):    self._handle()
    def do_POST(self):   self._handle()
    def do_PATCH(self):  self._handle()
    def do_DELETE(self): self._handle()
    def do_PUT(self):    self._handle()

# ── Main ───────────────────────────────────────────────────────────────────────
if __name__ == "__main__":
    os.makedirs(DATA_DIR, exist_ok=True)
    get_db()
    # flush=True ON BOTH STARTUP LINES, and it is load-bearing (AMUX-2958).
    # stdout to a systemd-redirected FILE is block-buffered, so without it
    # these lines sit in the 8KB buffer for minutes after boot. deploy-cloud's
    # flip verify waits 30s for a NEW "container hop:" line after
    # `systemctl restart` — it saw nothing, concluded the restart did not take,
    # and ROLLED BACK a healthy deploy (run 31556991526; the earlier
    # tail-1-reads-the-previous-line race amux-cloud hit on the first cutover
    # was this same buffer). Every other operational print in this file
    # already passes flush=True; these two predate the convention.
    print(f"[gateway] listening on :{PORT}", flush=True)
    # Say which scheme this process will use to reach workspaces. A gateway
    # talking http to rust containers fails as "502 / Starting page forever",
    # which reads as a container problem and sends you into docker logs; the
    # one fact that discriminates it is this line (ethos rule 4).
    print(f"[gateway] container hop: {CONTAINER_SCHEME}:// "
          f"(cert verification {'off' if _CTR_SSL else 'n/a'}) — "
          f"set CONTAINER_SCHEME in /etc/amux/gateway.env", flush=True)
    ThreadingHTTPServer(("0.0.0.0", PORT), Handler).serve_forever()
