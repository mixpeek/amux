//! Visits to a shared file, folder or running app, counted in Analytics without setup
//! (docs/design/analytics.md). An HTML app has the same in `serve_page`.

use super::public_links::Link;
use axum::{
    body::{Body, HttpBody},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};

/// Bigger pages go out as they are.
const MAX_PAGE: u64 = 4 * 1024 * 1024;

/// The link's name in Analytics: the first name it had, so a rename keeps its history.
pub(crate) fn project(link: &Link) -> String {
    format!("link:{}", link.aliases.first().unwrap_or(&link.id))
}

/// `/_amux/t/batch/` is `batch/`: a call to the counter, not to what is shared.
pub(crate) fn sub(tail: &str) -> Option<&str> {
    tail.split('?').next().unwrap_or("").strip_prefix("/_amux/t/")
}

pub(crate) async fn intake(link: &Link, method: &Method, sub: &str, headers: &HeaderMap, body: Body) -> Response {
    if link.uncounted {
        return StatusCode::NOT_FOUND.into_response();
    }
    crate::api::analytics::at_app(&project(link), method, sub, headers.clone(), body).await
}

/// A whole web page, and not a piece of one: apps answer their own requests with HTML
/// fragments, which must reach them unchanged.
fn is_document(html: &str) -> bool {
    let mut n = html.len().min(2048);
    while !html.is_char_boundary(n) {
        n -= 1;
    }
    let head = html[..n].to_ascii_lowercase();
    head.contains("<!doctype html") || head.contains("<html")
}

/// The page with the line that counts the visit, when this answer is a page and its
/// size is known. `base` is where the link is served, ending in `/`. Counting never
/// stops a page from opening: whatever goes wrong, it goes out as it was.
pub(crate) async fn page(link: &Link, base: &str, method: &Method, r: Response) -> Response {
    let h = r.headers();
    let text = |k: header::HeaderName| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    let size = text(header::CONTENT_LENGTH).parse().ok().or(r.body().size_hint().upper());
    if link.uncounted || *method != Method::GET || r.status() != StatusCode::OK || !text(header::CONTENT_TYPE).starts_with("text/html")
        || h.contains_key(header::CONTENT_ENCODING) || text(header::CONTENT_DISPOSITION).starts_with("attachment") || size.is_none_or(|n| n > MAX_PAGE)
    {
        return r;
    }
    let (mut parts, body) = r.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_PAGE as usize + 1).await else {
        tracing::warn!(id = %link.id, measured = true, n_considered = 1, verdict = "link_page_unread", "a shared page stopped partway");
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let html = match String::from_utf8(bytes.to_vec()) {
        // A page that counts itself is not counted twice.
        Ok(s) if (link.kind != "app" || is_document(&s)) && !s.contains("/t/a.js") => s,
        _ => return Response::from_parts(parts, Body::from(bytes)),
    };
    let (app, title) = (project(link), if link.title.is_empty() { link.id.clone() } else { link.title.clone() });
    let key = tokio::task::spawn_blocking(move || crate::api::analytics::app_key(crate::api::analytics::shared(), &app, &title)).await;
    let key = match key {
        Ok(Ok(k)) => k,
        e => {
            tracing::warn!(id = %link.id, error = ?e.map(|r| r.map(|_| ())), measured = false, n_considered = 0, verdict = "link_visit_uncounted", "a shared page opened without being counted");
            return Response::from_parts(parts, Body::from(bytes));
        }
    };
    for k in [header::CONTENT_LENGTH, header::ACCEPT_RANGES] {
        parts.headers.remove(k);
    }
    Response::from_parts(parts, Body::from(crate::api::pages::with_analytics(html, base, &key)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link() -> Link {
        Link { id: "shop".into(), kind: "file".into(), title: "Shop".into(), ..Default::default() }
    }
    fn html(s: &str) -> Response {
        axum::response::Html(s.to_string()).into_response()
    }
    async fn out(l: &Link, m: &Method, r: Response) -> String {
        let r = page(l, "/pub/shop/", m, r).await;
        String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap()
    }

    #[test]
    fn a_renamed_link_keeps_its_numbers() {
        let mut l = link();
        assert_eq!(project(&l), "link:shop");
        (l.aliases, l.id) = (vec!["shop".into(), "store".into()], "market".into());
        assert_eq!(project(&l), "link:shop");
    }

    #[test]
    fn only_the_counters_own_address_is_taken() {
        assert_eq!(sub("/_amux/t/batch/?x=1"), Some("batch/"));
        for other in ["/", "/_amux/e", "/a/_amux/t/batch/", "/_amux/table"] {
            assert_eq!(sub(other), None, "{other}");
        }
    }

    #[tokio::test]
    async fn what_is_not_a_page_goes_out_unchanged() {
        const DOC: &str = "<!doctype html><title>x</title><body>hi</body>";
        let l = link();
        for (what, got, want) in [
            ("an app's fragment", out(&Link { kind: "app".into(), ..l.clone() }, &Method::GET, html("<li>one row</li>")).await, "<li>one row</li>"),
            ("a post", out(&l, &Method::POST, html(DOC)).await, DOC),
            ("not found", out(&l, &Method::GET, (StatusCode::NOT_FOUND, html(DOC)).into_response()).await, DOC),
            ("text", out(&l, &Method::GET, DOC.into_response()).await, DOC),
            ("counts itself", out(&l, &Method::GET, html("<html><script src=\"https://a.example/pub/t/a.js\"></script>")).await, "<html><script src=\"https://a.example/pub/t/a.js\"></script>"),
            ("turned off", out(&Link { uncounted: true, ..l.clone() }, &Method::GET, html(DOC)).await, DOC),
        ] {
            assert_eq!(got, want, "{what}");
        }
    }
}
