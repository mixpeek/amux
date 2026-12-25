//! A Mixpeek instance the owner brings (BYO Mixpeek), local or hosted.
//!
//! The Photos tab treats one Mixpeek NAMESPACE as the boundary of a media
//! library. This client knows where the instance is, the namespace, and the
//! API key, and nothing about any one deployment: the endpoint is whatever the
//! owner entered (a local Docker Compose stack, a hosted API, a private
//! deployment). minipeek answers the same API on this machine, so one client
//! reads both.
//!
//! A photo library is a namespace with a collection named `photos` and a
//! retriever named `photo_search` that takes `query`
//! (`docs/design/photos-library.md` has the fields a document carries).
use super::email::HttpTransport;
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct MixpeekClient {
    /// Base URL with no trailing slash and no `/v1`, e.g. `https://api.mixpeek.com`.
    pub endpoint: String,
    /// Optional: a local instance may run without auth.
    pub api_key: Option<String>,
    pub namespace: String,
}

/// What a check of the connection found. `Connected` carries the namespace's
/// own name when the instance returned one.
#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    Connected { namespace_name: Option<String> },
    /// 401/403: the instance answered and refused the key.
    KeyRejected { http: u16 },
    /// 404: the instance answered and has no such namespace (or the endpoint
    /// is not a Mixpeek API).
    NamespaceNotFound,
    /// The key is good and its new organization is not open yet: a card, the
    /// email's confirmation, or both are still to come.
    SignupPending { missing: Vec<String>, card_url: Option<String> },
    /// The instance answered with something else.
    Error { http: u16, detail: String },
    /// No answer: wrong address, the instance is down, or the network.
    Unreachable { detail: String },
}

impl Check {
    pub fn status(&self) -> &'static str {
        match self {
            Check::Connected { .. } => "connected",
            Check::KeyRejected { .. } => "key_rejected",
            Check::NamespaceNotFound => "namespace_not_found",
            Check::SignupPending { .. } => "signup_pending",
            Check::Error { .. } => "error",
            Check::Unreachable { .. } => "unreachable",
        }
    }
    /// One sentence for the person who entered the details.
    pub fn message(&self) -> String {
        match self {
            Check::Connected { namespace_name: Some(n) } => format!("Connected to {n}."),
            Check::Connected { namespace_name: None } => "Connected.".into(),
            Check::KeyRejected { .. } => "The instance refused this API key.".into(),
            Check::NamespaceNotFound => {
                "The instance has no namespace with that ID, or this address is not a Mixpeek API.".into()
            }
            Check::SignupPending { missing, .. } => {
                let left = |k: &str| missing.iter().any(|m| m == k);
                match (left("card_on_file"), left("email_confirmed")) {
                    (true, false) => "One step left: save a card. Nothing is charged.".into(),
                    (false, true) => "One step left: press Confirm in the email from Mixpeek.".into(),
                    _ => "Two steps left: save a card (nothing is charged) and press Confirm in the email from Mixpeek.".into(),
                }
            }
            Check::Error { http, .. } => format!("The instance answered with an error (HTTP {http})."),
            Check::Unreachable { .. } => "Could not reach the instance at that address.".into(),
        }
    }
}

/// `https://x.y/` and `https://x.y/v1` both mean `https://x.y`. Only http(s).
pub fn normalize_endpoint(raw: &str) -> Result<String, String> {
    let mut e = raw.trim().trim_end_matches('/').to_string();
    if let Some(stripped) = e.strip_suffix("/v1") {
        e = stripped.trim_end_matches('/').to_string();
    }
    let rest = e
        .strip_prefix("https://")
        .or_else(|| e.strip_prefix("http://"))
        .ok_or_else(|| "The endpoint must start with http:// or https://".to_string())?;
    if rest.is_empty() || rest.contains(char::is_whitespace) {
        return Err("The endpoint is not a valid address".into());
    }
    Ok(e)
}

/// Namespace ids and names are path segments: letters, digits, `_`, `-`, `.`.
pub fn valid_namespace(ns: &str) -> bool {
    !ns.is_empty() && ns.len() <= 128 && ns.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

/// The first value under this key, however deep the answer nests it.
fn find<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(o) => o.get(key).or_else(|| o.values().find_map(|x| find(x, key))),
        Value::Array(a) => a.iter().find_map(|x| find(x, key)),
        _ => None,
    }
}

/// The instance's own sentence for a refusal, else its status number.
fn sentence(status: u16, v: &Value) -> String {
    find(v, "message").and_then(Value::as_str).filter(|m| !m.is_empty())
        .map(|m| m.chars().take(300).collect()).unwrap_or_else(|| format!("Mixpeek answered HTTP {status}."))
}

fn pending(v: &Value) -> Option<Check> {
    if !v.to_string().contains("agent_signup_not_active") { return None; }
    let missing = find(v, "missing").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let card_url = find(v, "card_setup_url").and_then(Value::as_str).filter(|u| u.starts_with("https://")).map(str::to_string);
    Some(Check::SignupPending { missing, card_url })
}

/// A new Mixpeek organization for this person. The key in the answer is shown
/// once, and works after they save a card and confirm the email.
pub async fn sign_up(http: &dyn HttpTransport, endpoint: &str, email: &str) -> Result<(String, Check), String> {
    let body = json!({"email": email, "agent_name": "amux Photos", "accept_terms": true});
    let (st, v) = http.post_json(&format!("{endpoint}/v1/signup/agent"), None, &body).await
        .map_err(|e| format!("Could not reach Mixpeek: {}", e.chars().take(200).collect::<String>()))?;
    let key = v["api_key"].as_str().filter(|k| !k.is_empty());
    match key {
        Some(k) if (200..300).contains(&st) => {
            let missing = find(&v, "missing").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
            let card_url = v["card_setup_url"].as_str().filter(|u| u.starts_with("https://")).map(str::to_string);
            Ok((k.to_string(), Check::SignupPending { missing, card_url }))
        }
        _ if st == 409 => Err("This email already has a sign-up waiting. Confirm it from the email Mixpeek sent, then connect with its key.".into()),
        _ => Err(sentence(st, &v)),
    }
}

impl MixpeekClient {
    fn url(&self, path: &str) -> String {
        format!("{}/v1{path}", self.endpoint)
    }

    /// Can this key read this namespace? `GET /v1/namespaces/{id}`.
    pub async fn check(&self, http: &dyn HttpTransport) -> Check {
        let url = self.url(&format!("/namespaces/{}", self.namespace));
        match http.get(&url, self.api_key.as_deref().filter(|k| !k.is_empty())).await {
            Ok((st, body)) if (200..300).contains(&st) => Check::Connected {
                namespace_name: body
                    .get("namespace_name")
                    .or_else(|| body.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
            Ok((401 | 403, body)) => pending(&body).unwrap_or(Check::KeyRejected { http: 401 }),
            Ok((404, _)) => Check::NamespaceNotFound,
            Ok((st, body)) => Check::Error {
                http: st,
                detail: body.to_string().chars().take(200).collect(),
            },
            Err(e) => Check::Unreachable { detail: e.chars().take(200).collect() },
        }
    }

    /// Make this client's namespace, ready for photos.
    pub async fn create_namespace(&self, http: &dyn HttpTransport) -> Result<(), String> {
        let body = json!({"namespace_name": self.namespace, "description": "Photos and videos.",
            "feature_extractors": [{"feature_extractor_name": "image_extractor", "version": "v1"}]});
        let (st, v) = http.post_json(&self.url("/namespaces"), self.bearer(), &body).await
            .map_err(|e| format!("Could not reach the instance: {}", e.chars().take(200).collect::<String>()))?;
        if (200..300).contains(&st) || st == 409 { Ok(()) } else { Err(sentence(st, &v)) }
    }

    fn bearer(&self) -> Option<&str> {
        self.api_key.as_deref().filter(|k| !k.is_empty())
    }

    async fn post(&self, http: &dyn HttpTransport, path: &str, body: &Value) -> Result<Value, String> {
        match http.post_json_ns(&self.url(path), self.bearer(), &self.namespace, body).await {
            Ok((st, v)) if (200..300).contains(&st) => Ok(v),
            Ok((401 | 403, _)) => Err("The instance refused this API key.".into()),
            Ok((404, _)) => Err(format!("{NO_LIBRARY} ({path} was not found).")),
            Ok((st, v)) => Err(format!("The instance answered HTTP {st}: {}", v.to_string().chars().take(200).collect::<String>())),
            Err(e) => Err(format!("Could not reach the instance: {}", e.chars().take(200).collect::<String>())),
        }
    }

    /// One page of the library's documents, newest first.
    pub async fn page(&self, http: &dyn HttpTransport, offset: u64, limit: u64) -> Result<Vec<Value>, String> {
        let body = json!({"limit": limit, "offset": offset, "return_presigned_urls": true,
            "sort": {"field": "taken_at", "direction": "desc"}});
        match self.post(http, &format!("/collections/{COLLECTION}/documents/list"), &body).await {
            Ok(v) => rows(&v),
            // A namespace nothing was added to yet has no collection. That is
            // an empty library, once the namespace itself is known to answer.
            Err(e) if e.starts_with(NO_LIBRARY) => match self.check(http).await {
                Check::Connected { .. } => Ok(vec![]),
                other => Err(other.message()),
            },
            Err(e) => Err(e),
        }
    }

    /// The documents the library's retriever returns for a query, best first.
    pub async fn search(&self, http: &dyn HttpTransport, query: &str) -> Result<Vec<Value>, String> {
        let body = json!({"inputs": {"query": query}, "return_presigned_urls": true});
        let v = self.post(http, &format!("/retrievers/{RETRIEVER}/execute"), &body).await?;
        rows(&v)
    }

    /// The documents that look most like one already in the library, itself first.
    pub async fn similar(&self, http: &dyn HttpTransport, document_id: &str) -> Result<Vec<Value>, String> {
        let body = json!({"inputs": {"document_id": document_id}, "return_presigned_urls": true});
        let v = self.post(http, &format!("/retrievers/{SIMILAR}/execute"), &body).await?;
        rows(&v)
    }
}

const NO_LIBRARY: &str = "The namespace has no photo library yet";
pub const COLLECTION: &str = "photos";
pub const RETRIEVER: &str = "photo_search";
pub const SIMILAR: &str = "photo_similar";

/// A list answer's rows. An answer with neither key is an error: read as an
/// empty library it would say the owner has no photos.
fn rows(v: &Value) -> Result<Vec<Value>, String> {
    v.get("results").or_else(|| v.get("documents")).and_then(Value::as_array).cloned()
        .ok_or_else(|| "The instance answered without a list of documents.".to_string())
}

/// A document as the Photos tab draws it, or None when it names no picture.
/// `media` turns a stored reference into an address the browser can load.
pub fn item(doc: &Value, media: &dyn Fn(&str) -> String) -> Option<Value> {
    let s = |k: &str| doc.get(k).and_then(Value::as_str).filter(|x| !x.is_empty());
    let n = |k: &str| doc.get(k).and_then(Value::as_f64).filter(|x| x.is_finite());
    let size = |k: &str, or: &str| n(k).or_else(|| n(or)).filter(|x| *x > 0.0);
    let id = s("document_id")?;
    let thumb = s("thumbnail_url").or_else(|| s("image_url"))?;
    // Mixpeek's own video extractor names the source video and says no media_type.
    let video = s("media_type").map_or(s("source_video_url").is_some(), |t| t == "video");
    let full = if video { s("video_url").or_else(|| s("source_video_url")) } else { s("full_url").or_else(|| s("image_url")) };
    Some(json!({
        "id": id, "type": if video { "video" } else { "photo" },
        "taken": n("taken_at"), "aw": size("px_width", "width"), "ah": size("px_height", "height"),
        "duration": n("duration_s").or_else(|| n("duration")).unwrap_or(0.0), "name": s("file_name"), "photo_id": s("photo_id"),
        "lat": n("latitude"), "lon": n("longitude"), "place": s("place"), "camera": s("camera"),
        "description": s("description"), "kind": s("kind"),
        "labels": doc.get("labels").filter(|l| l.is_array()).cloned().unwrap_or_else(|| json!([])),
        "thumb": media(thumb), "src": full.map(media), "score": n("score"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_normalize_and_bad_ones_are_refused() {
        assert_eq!(normalize_endpoint(" https://api.mixpeek.com/ ").unwrap(), "https://api.mixpeek.com");
        assert_eq!(normalize_endpoint("http://studio.local:8000/v1/").unwrap(), "http://studio.local:8000");
        assert!(normalize_endpoint("api.mixpeek.com").is_err());
        assert!(normalize_endpoint("ftp://x").is_err());
        assert!(normalize_endpoint("https://").is_err());
        assert!(valid_namespace("ns_8f2a-photos.v2"));
        assert!(!valid_namespace("../x"));
        assert!(!valid_namespace(""));
    }

    #[test]
    fn a_document_becomes_an_item_and_one_with_no_picture_does_not() {
        let m = |r: &str| format!("/m?{r}");
        let v = item(&json!({"document_id": "d1", "thumbnail_url": "t.jpg", "video_url": "v.mp4", "media_type": "video",
            "taken_at": 1.6e12, "width": 0, "height": 1080, "duration_s": 9.5}), &m).unwrap();
        assert_eq!((v["type"].as_str(), v["thumb"].as_str(), v["src"].as_str()), (Some("video"), Some("/m?t.jpg"), Some("/m?v.mp4")));
        assert!(v["aw"].is_null(), "a zero width is unknown, not a width");
        let v = item(&json!({"document_id": "d3", "thumbnail_url": "t", "px_width": 40, "px_height": 30, "width": null}), &m).unwrap();
        assert_eq!((v["aw"].as_f64(), v["ah"].as_f64()), (Some(40.0), Some(30.0)));
        let v = item(&json!({"document_id": "d4", "thumbnail_url": "t", "source_video_url": "s.mp4", "duration": 12.0}), &m).unwrap();
        assert_eq!((v["type"].as_str(), v["src"].as_str(), v["duration"].as_f64()), (Some("video"), Some("/m?s.mp4"), Some(12.0)));
        let v = item(&json!({"document_id": "d5", "thumbnail_url": "t", "media_type": "photo", "source_video_url": "s.mp4"}), &m).unwrap();
        assert_eq!(v["type"], json!("photo"), "what the importer said stands");
        assert!(item(&json!({"document_id": "d2"}), &m).is_none());
        assert!(rows(&json!({"detail": "x"})).is_err(), "no list is not an empty library");
        assert_eq!(rows(&json!({"documents": [1]})).unwrap().len(), 1);
    }
}
