//! Who has an app open, said so that the app can tell amux said it.
//!
//! amux names an app's viewer in `X-Amux-Viewer` (app_relay.rs) and takes off any copy a client sent. But the app listens
//! on loopback, and any program on the machine can call it there with that header (security, 2026-12-26: a sealed worker
//! and a second app were both the owner to the customer's app). So amux also signs it:
//!
//! `X-Amux-Viewer-Signature: v1;t=<unix seconds>;id=<32 hex>;mac=<64 hex>`
//!
//! `mac` is HMAC-SHA256, with the app's own key, over these lines joined by `\n`:
//!
//! ```text
//! v1
//! <t>
//! <id>
//! <METHOD>
//! <path and query as the app receives them>
//! <viewer>
//! <sha256 of the body, hex>
//! ```
//!
//! An app that checks it refuses a request with none, with two, with one more than 60 seconds from its own clock, or
//! whose `id` it has seen in that time. Then a signed request that was logged or echoed cannot be sent again, nor with
//! another body.
//!
//! **The key.** One per app, by the port it listens on, derived from a random root in `~/.amux/app-viewer.key` (0600, made
//! at first use, in no sandbox). `amux-server-rs app-viewer-key <port>`, run as a user who can read the root, prints that
//! one app's key for its installer. The root itself is never given out.
use axum::http::HeaderValue;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::path::Path;

pub(crate) const HEADER: &str = "x-amux-viewer-signature";
const FILE: &str = "app-viewer.key";
const PRINT: &str = "app-viewer-key";

fn mac(key: &[u8], text: &str) -> [u8; 32] {
    // HMAC takes a key of any length.
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).unwrap_or_else(|_| unreachable!("hmac takes any key"));
    m.update(text.as_bytes());
    m.finalize().into_bytes().into()
}

/// The root, made the first time anything asks. A file that is there and is not a key is an error, never replaced.
fn root(home: &Path) -> Result<[u8; 32], String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let at = home.join(FILE);
    let read = || match std::fs::read_to_string(&at) {
        Ok(s) => hex::decode(s.trim()).ok().and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok()).map(Some).ok_or_else(|| format!("{FILE} is not a key")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{FILE}: {e}")),
    };
    if let Some(k) = read()? {
        return Ok(k);
    }
    let mut k = [0u8; 32];
    getrandom::fill(&mut k).map_err(|e| format!("no randomness for a key: {e}"))?;
    // Written whole beside it, then linked into place: of two that make one at once, one wins and both read that one.
    let tmp = home.join(format!(".{FILE}.{}", ulid::Ulid::new()));
    let made = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)
        .and_then(|mut f| f.write_all(hex::encode(k).as_bytes()).and_then(|()| f.sync_all()))
        .and_then(|()| match std::fs::hard_link(&tmp, &at) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        });
    let cleared = std::fs::remove_file(&tmp);
    made.and(cleared).map_err(|e| format!("{FILE} could not be made: {e}"))?;
    read()?.ok_or_else(|| format!("{FILE} did not read back"))
}

/// The key of the app on `port`.
fn key(home: &Path, port: u16) -> Result<[u8; 32], String> {
    Ok(mac(&root(home)?, &format!("amux-app-viewer-v1|port:{port}")))
}

fn signed(key: &[u8], t: i64, id: &str, method: &str, tail: &str, viewer: &str, body: &[u8]) -> String {
    let body = hex::encode(Sha256::digest(body));
    format!("v1;t={t};id={id};mac={}", hex::encode(mac(key, &["v1", &t.to_string(), id, method, tail, viewer, &body].join("\n"))))
}

/// The signature for one request to the app on `port`. `None` when it could not be made: the app then sees an unsigned
/// request, and one that checks refuses it.
pub(crate) fn header(home: &Path, port: u16, method: &str, tail: &str, viewer: &str, body: &[u8]) -> Option<HeaderValue> {
    let made = key(home, port).and_then(|k| {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|e| e.to_string())?;
        Ok(signed(&k, chrono::Utc::now().timestamp(), &hex::encode(id), method, tail, viewer, body))
    });
    match made {
        Ok(s) => HeaderValue::from_str(&s).ok(),
        Err(error) => {
            tracing::warn!(port, %error, measured = true, n_considered = 1, verdict = "app_viewer_unsigned", "an app was told its viewer without a signature; one that checks will refuse");
            None
        }
    }
}

/// `amux-server-rs app-viewer-key <port>`.
pub fn main_if_called() -> Option<i32> {
    let mut a = std::env::args().skip(1);
    if a.next()? != PRINT {
        return None;
    }
    let Some(port) = a.next().and_then(|p| p.parse::<u16>().ok()) else {
        eprintln!("usage: {PRINT} PORT");
        return Some(64);
    };
    match key(&crate::config::amux_home(), port) {
        Ok(k) => {
            println!("{}", hex::encode(k));
            Some(0)
        }
        Err(e) => {
            eprintln!("verdict=app_viewer_key_unavailable {e}");
            Some(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_covers_everything_the_app_acts_on() {
        let k = [7u8; 32];
        let base = signed(&k, 100, "aa", "POST", "/api/decide?x=1", "owner", b"{}");
        for other in [
            signed(&[8u8; 32], 100, "aa", "POST", "/api/decide?x=1", "owner", b"{}"),
            signed(&k, 101, "aa", "POST", "/api/decide?x=1", "owner", b"{}"),
            signed(&k, 100, "ab", "POST", "/api/decide?x=1", "owner", b"{}"),
            signed(&k, 100, "aa", "GET", "/api/decide?x=1", "owner", b"{}"),
            signed(&k, 100, "aa", "POST", "/api/decide?x=2", "owner", b"{}"),
            signed(&k, 100, "aa", "POST", "/api/decide?x=1", "dana@example.com", b"{}"),
            signed(&k, 100, "aa", "POST", "/api/decide?x=1", "owner", b"{ }"),
        ] {
            assert_ne!(base.rsplit("mac=").next(), other.rsplit("mac=").next());
        }
        // The same in any language: the customer's app checks it in Python (its own test has this line).
        assert_eq!(base, "v1;t=100;id=aa;mac=".to_string() + &hex::encode(mac(&k, "v1\n100\naa\nPOST\n/api/decide?x=1\nowner\n44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a")));
    }

    #[test]
    fn each_app_has_a_key_of_its_own_and_a_broken_root_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (key(t.path(), 8900).unwrap(), key(t.path(), 8901).unwrap());
        assert!(a != b && a == key(t.path(), 8900).unwrap());
        let at = t.path().join(FILE);
        assert_eq!(std::fs::metadata(&at).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(![a, b].iter().any(|k| std::fs::read_to_string(&at).unwrap().contains(&hex::encode(k))));
        assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 1, "the file it was written to first is gone");
        std::fs::write(&at, "not a key").unwrap();
        assert!(key(t.path(), 8900).is_err());
        assert!(header(t.path(), 8900, "GET", "/", "owner", b"").is_none());
        assert_eq!(std::fs::read_to_string(&at).unwrap(), "not a key");
    }
}
