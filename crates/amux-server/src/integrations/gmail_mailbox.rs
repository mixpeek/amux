//! The Email tab's mailbox, shaped the way Gmail shows one: conversations,
//! not messages (owner, 2026-12-22: "reverse engineer Google Calendar and
//! email and bake into amux").
//!
//! Gmail's list is one row per THREAD: the senders in order ("me, Pascal 2"),
//! the subject of the first message, the snippet and date of the last, bold
//! when any message is unread. `list_messages` (the legacy Mail view contract)
//! is one row per message with 50 serial metadata fetches; this lists threads
//! and fetches their metadata concurrently, so a page of 50 costs one round
//! trip of latency, not fifty.
//!
//! Writes act on whole threads, as Gmail's toolbar does: archive is
//! `remove INBOX`, star is `add STARRED`, read is `remove UNREAD`, delete is
//! `threads/{id}/trash` (and `untrash` undoes it).
//!
//! A child module of `email` so it reuses `GmailClient::api` (token refresh,
//! the 401 retry, the `invalid_grant` discriminator) rather than repeating it.

use super::{header_map_of, internal_date, urlencode, GmailClient, GMAIL_BASE};
use serde_json::{json, Value};
use std::collections::HashMap;

/// How many thread metadata fetches run at once. Gmail's per-user quota is
/// 250 units/s and a threads.get is 10 units, so 10 in flight stays under it
/// with room for the page's own list call.
const CONCURRENCY: usize = 10;

/// The labels whose counts Gmail's left rail shows. INBOX and SPAM show
/// unread threads, DRAFT shows the total (a draft is never "unread").
pub const COUNTED_SYSTEM_LABELS: [&str; 5] = ["INBOX", "DRAFT", "SPAM", "STARRED", "IMPORTANT"];

/// The display name in a From header: `"Ann Lee" <ann@x.com>` -> `Ann Lee`,
/// `ann@x.com` -> `ann`, and the account itself -> `me`, as Gmail writes it.
pub fn short_sender(from: &str, account: &str) -> String {
    let f = from.trim();
    let (name, addr) = match (f.rfind('<'), f.rfind('>')) {
        (Some(l), Some(r)) if r > l => (f[..l].trim().trim_matches('"').trim(), f[l + 1..r].trim()),
        _ => ("", f),
    };
    if !account.is_empty() && addr.eq_ignore_ascii_case(account) {
        return "me".into();
    }
    if !name.is_empty() {
        // Gmail shows the first name only when several people are on a thread;
        // the caller decides that, so return the whole display name here.
        return name.to_string();
    }
    addr.split('@').next().unwrap_or(addr).to_string()
}

/// One list row from a `threads.get?format=metadata` resource.
pub fn thread_summary(thread: &Value, account: &str) -> Value {
    let empty = vec![];
    let msgs = thread.get("messages").and_then(Value::as_array).unwrap_or(&empty);
    let first = msgs.first();
    let last = msgs.last();
    let hdr = |m: Option<&Value>, k: &str| {
        m.map(|m| header_map_of(m.get("payload").unwrap_or(&Value::Null)))
            .and_then(|h| h.get(k).cloned())
            .unwrap_or_default()
    };
    // Senders in order of first appearance, unread senders marked, the way
    // Gmail bolds the name of whoever you have not read yet.
    let mut senders: Vec<Value> = vec![];
    let mut labels: Vec<String> = vec![];
    let mut unread = false;
    let mut has_attachment = false;
    for m in msgs {
        let from = header_map_of(m.get("payload").unwrap_or(&Value::Null))
            .get("from")
            .cloned()
            .unwrap_or_default();
        let lids: Vec<&str> = m
            .get("labelIds")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let m_unread = lids.contains(&"UNREAD");
        unread |= m_unread;
        for l in &lids {
            if !labels.iter().any(|x| x == l) {
                labels.push((*l).to_string());
            }
        }
        // multipart/mixed is how a message carries a file; metadata format
        // has no parts, but it keeps the top-level mimeType.
        if m.pointer("/payload/mimeType").and_then(Value::as_str) == Some("multipart/mixed") {
            has_attachment = true;
        }
        let name = short_sender(&from, account);
        if let Some(s) = senders.iter_mut().find(|s| s["name"] == json!(name)) {
            if m_unread {
                s["unread"] = json!(true);
            }
        } else {
            senders.push(json!({ "name": name, "from": from, "unread": m_unread }));
        }
    }
    let subject = {
        let s = hdr(first, "subject");
        if s.trim().is_empty() {
            "(no subject)".to_string()
        } else {
            s
        }
    };
    json!({
        "id": thread.get("id").and_then(Value::as_str).unwrap_or(""),
        "thread_id": thread.get("id").and_then(Value::as_str).unwrap_or(""),
        "subject": subject,
        "snippet": last.and_then(|m| m.get("snippet")).and_then(Value::as_str)
            .or_else(|| thread.get("snippet").and_then(Value::as_str)).unwrap_or(""),
        "from": hdr(last, "from"),
        "to": hdr(last, "to"),
        "date": hdr(last, "date"),
        "internal_date": last.map(internal_date).unwrap_or(0),
        "count": msgs.len(),
        "senders": senders,
        "unread": unread,
        "starred": labels.iter().any(|l| l == "STARRED"),
        "important": labels.iter().any(|l| l == "IMPORTANT"),
        "has_attachment": has_attachment,
        "labels": labels,
        "last_message_id": last.and_then(|m| m.get("id")).and_then(Value::as_str).unwrap_or(""),
    })
}

/// The `threads.list` URL. Gmail's search box searches all mail, so `q`
/// replaces the folder unless the caller asks to keep it; an empty `label`
/// with no `q` is All Mail (everything but Spam and Trash).
pub fn threads_list_url(label: &str, q: &str, page_token: &str, max: usize) -> String {
    let mut url = format!("{GMAIL_BASE}/threads?maxResults={}", max.clamp(1, 100));
    if !q.trim().is_empty() {
        url.push_str(&format!("&q={}", urlencode(q.trim())));
    }
    if !label.is_empty() && q.trim().is_empty() {
        url.push_str(&format!("&labelIds={}", urlencode(label)));
    }
    if !page_token.is_empty() {
        url.push_str(&format!("&pageToken={}", urlencode(page_token)));
    }
    url
}

impl GmailClient {
    /// Run many Gmail calls, at most `CONCURRENCY` at once, keyed by the
    /// caller. The futures are built up front from owned values: a stream
    /// closure borrowing `&String` trips rustc's "not general enough" check
    /// once an axum handler needs the future to be `Send`.
    async fn api_many(&self, account: &str, method: &'static str, jobs: Vec<(String, String)>, body: Option<Value>)
        -> Vec<(String, Result<Value, String>)> {
        use futures::stream::{self, StreamExt};
        let futs: Vec<_> = jobs
            .into_iter()
            .map(|(key, url)| self.api_keyed(account, method, key, url, body.clone()))
            .collect();
        stream::iter(futs).buffer_unordered(CONCURRENCY).collect().await
    }

    async fn api_keyed(&self, account: &str, method: &'static str, key: String, url: String, body: Option<Value>)
        -> (String, Result<Value, String>) {
        let r = self.api(account, method, &url, body.as_ref()).await;
        (key, r)
    }

    /// One page of conversations, Gmail's list shape. Errors use the same
    /// `{error, account, fix?}` shape as every other mailbox read.
    pub async fn list_threads(&self, account: &str, label: &str, q: &str, page_token: &str, max: usize) -> Value {
        let listed = match self.api(account, "GET", &threads_list_url(label, q, page_token, max), None).await {
            Ok(v) => v,
            Err(e) => return self.gmail_error_shape(account, &e),
        };
        let ids: Vec<String> = listed
            .get("threads")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|t| t.get("id").and_then(Value::as_str)).map(str::to_string).collect())
            .unwrap_or_default();
        let jobs = ids
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    format!(
                        "{GMAIL_BASE}/threads/{}?format=metadata&metadataHeaders=From&metadataHeaders=To&metadataHeaders=Subject&metadataHeaders=Date",
                        urlencode(id)
                    ),
                )
            })
            .collect();
        let mut by_id: HashMap<String, Result<Value, String>> = self.api_many(account, "GET", jobs, None).await.into_iter().collect();
        let mut threads = Vec::with_capacity(ids.len());
        let mut failed = 0usize;
        // Gmail's order is the list order; the fetches finish in any order.
        for id in &ids {
            match by_id.remove(id) {
                Some(Ok(t)) => threads.push(thread_summary(&t, account)),
                Some(Err(e)) => {
                    failed += 1;
                    tracing::warn!(account = %account, thread = %id, error = %e, measured = true,
                        verdict = "gmail_thread_meta_failed", "gmail mailbox: a thread's metadata fetch failed; the row is left out");
                }
                None => {}
            }
        }
        json!({
            "threads": threads,
            "next_page_token": listed.get("nextPageToken").and_then(Value::as_str).unwrap_or(""),
            "result_size_estimate": listed.get("resultSizeEstimate").cloned().unwrap_or(json!(0)),
            // A dropped row is said, not hidden: the page can show "2 not loaded".
            "failed": failed,
        })
    }

    /// Unread and total counts for the rail: the system labels Gmail counts
    /// and every user label (bounded), fetched concurrently.
    pub async fn label_counts(&self, account: &str, user_labels: &[String]) -> Value {
        let mut ids: Vec<String> = COUNTED_SYSTEM_LABELS.iter().map(|s| s.to_string()).collect();
        ids.extend(user_labels.iter().take(60).cloned());
        let jobs = ids.into_iter().map(|id| { let u = format!("{GMAIL_BASE}/labels/{}", urlencode(&id)); (id, u) }).collect();
        let mut out = serde_json::Map::new();
        for (id, r) in self.api_many(account, "GET", jobs, None).await {
            if let Ok(v) = r {
                out.insert(
                    id,
                    json!({
                        "threads_unread": v.get("threadsUnread").cloned().unwrap_or(json!(0)),
                        "threads_total": v.get("threadsTotal").cloned().unwrap_or(json!(0)),
                        "messages_total": v.get("messagesTotal").cloned().unwrap_or(json!(0)),
                    }),
                );
            }
        }
        Value::Object(out)
    }

    fn failures(results: Vec<(String, Result<Value, String>)>) -> Vec<Value> {
        results.into_iter().filter_map(|(id, r)| r.err().map(|e| json!({ "id": id, "error": e }))).collect()
    }

    /// Add and remove labels on whole threads. Returns the ids that failed
    /// with their reason, so a partial bulk action is reported, not hidden.
    pub async fn modify_threads(&self, account: &str, ids: &[String], add: &[String], remove: &[String]) -> Vec<Value> {
        let body = json!({ "addLabelIds": add, "removeLabelIds": remove });
        let jobs = ids.iter().map(|id| (id.clone(), format!("{GMAIL_BASE}/threads/{}/modify", urlencode(id)))).collect();
        Self::failures(self.api_many(account, "POST", jobs, Some(body)).await)
    }

    /// Move threads to Trash, or back out of it (`undo`).
    pub async fn trash_threads(&self, account: &str, ids: &[String], undo: bool) -> Vec<Value> {
        let verb = if undo { "untrash" } else { "trash" };
        let jobs = ids.iter().map(|id| (id.clone(), format!("{GMAIL_BASE}/threads/{}/{verb}", urlencode(id)))).collect();
        Self::failures(self.api_many(account, "POST", jobs, Some(json!({}))).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, from: &str, subject: &str, labels: &[&str], mime: &str, snippet: &str) -> Value {
        json!({
            "id": id, "threadId": "t1", "snippet": snippet, "internalDate": "1766400000000",
            "labelIds": labels,
            "payload": { "mimeType": mime, "headers": [
                { "name": "From", "value": from },
                { "name": "Subject", "value": subject },
                { "name": "Date", "value": "Mon, 22 Dec 2026 10:00:00 -0500" },
            ]},
        })
    }

    #[test]
    fn a_thread_row_reads_like_gmail() {
        let t = json!({ "id": "t1", "messages": [
            msg("m1", "Pascal Roy <pascal@x.com>", "Wellness", &["INBOX"], "multipart/alternative", "first"),
            msg("m2", "Ethan <owner@x.com>", "Re: Wellness", &["SENT"], "multipart/alternative", "middle"),
            msg("m3", "Pascal Roy <pascal@x.com>", "Re: Wellness", &["INBOX", "UNREAD", "STARRED"], "multipart/mixed", "last"),
        ]});
        let s = thread_summary(&t, "owner@x.com");
        assert_eq!(s["subject"], "Wellness", "the first message's subject, as Gmail shows it");
        assert_eq!(s["snippet"], "last", "the newest message's snippet");
        assert_eq!(s["count"], 3);
        let names: Vec<&str> = s["senders"].as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["Pascal Roy", "me"], "each sender once, in order, the account as me");
        assert_eq!(s["senders"][0]["unread"], true, "a sender with an unread message is marked");
        assert_eq!(s["unread"], true);
        assert_eq!(s["starred"], true);
        assert_eq!(s["has_attachment"], true);
        assert_eq!(s["last_message_id"], "m3");
    }

    #[test]
    fn sender_names_follow_gmail() {
        assert_eq!(short_sender("\"Ann Lee\" <ann@x.com>", "me@x.com"), "Ann Lee");
        assert_eq!(short_sender("ann@x.com", "me@x.com"), "ann");
        assert_eq!(short_sender("Me Myself <ME@x.com>", "me@x.com"), "me");
    }

    #[test]
    fn search_replaces_the_folder_and_all_mail_has_no_label() {
        let u = threads_list_url("INBOX", "", "", 50);
        assert!(u.contains("labelIds=INBOX") && !u.contains("&q="));
        let u = threads_list_url("INBOX", "from:ann has:attachment", "tok", 50);
        assert!(u.contains("&q=from%3Aann%20has%3Aattachment") || u.contains("&q=from%3Aann+has%3Aattachment"), "{u}");
        assert!(!u.contains("labelIds"), "Gmail's search box searches all mail");
        assert!(u.contains("pageToken=tok"));
        let u = threads_list_url("", "", "", 500);
        assert!(!u.contains("labelIds") && u.contains("maxResults=100"));
    }
}
