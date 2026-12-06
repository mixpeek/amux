//! Press feeds for the CRM's watch (docs/design/crm-outbound-acceptance.md row
//! 25): a channel of kind `feed` is an RSS 2.0 or Atom URL, and a channel of
//! kind `news` is a Google News query, which Google serves as RSS at
//! https://news.google.com/rss/search?q=<query>. crm-watch fetches both on its
//! normal cadence (api/crm_agent.rs `watch_due`), and each item a check has not
//! seen before (by guid, else link) reaches crm.channel.changed and the
//! person's or company's timeline, the same way a changed page does.
//!
//! Also here: the newest item a check recorded on a channel, which a sequence's
//! `comment` step takes as the post to comment on (row 12).

use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::{json, Value};

/// Items kept from one fetch of a feed: the newest come first in a feed, so a
/// long archive feed costs no more than its head.
pub const FEED_MAX_ITEMS: usize = 100;

/// Channel kinds whose body is a feed rather than a page.
pub fn is_feed_kind(kind: &str) -> bool {
    matches!(kind, "feed" | "news")
}

/// The Google News RSS search URL for a query.
pub fn google_news_url(query: &str) -> String {
    format!("https://news.google.com/rss/search?q={}", crate::integrations::email::urlencode(query.trim()))
}

/// An RFC 2822 (RSS) or RFC 3339 (Atom) date as RFC 3339, else the text as written.
fn norm_date(raw: &str) -> String {
    let raw = raw.trim();
    chrono::DateTime::parse_from_rfc2822(raw)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(raw))
        .map(|d| d.to_rfc3339())
        .unwrap_or_else(|_| raw.to_string())
}

fn named_ref(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        _ => return None,
    })
}

#[derive(Default)]
struct Item {
    title: String,
    link: String,
    guid: String,
    date: String,
}

impl Item {
    fn into_value(self) -> Option<Value> {
        let title = self.title.split_whitespace().collect::<Vec<_>>().join(" ");
        let (link, guid) = (self.link.trim().to_string(), self.guid.trim().to_string());
        if title.is_empty() && link.is_empty() && guid.is_empty() {
            return None;
        }
        let mut v = json!({ "title": if title.is_empty() { link.clone() } else { title.chars().take(300).collect() } });
        if !link.is_empty() {
            v["url"] = json!(link);
        }
        if !guid.is_empty() {
            v["guid"] = json!(guid);
        }
        if !self.date.trim().is_empty() {
            v["date"] = json!(norm_date(&self.date));
        }
        Some(v)
    }
}

/// The items of an RSS 2.0 or Atom document, newest first as the feed lists
/// them, at most [`FEED_MAX_ITEMS`]. Err when the body is not a feed at all
/// (no `rss`, `feed` or RDF root), so a channel pointed at a page says so.
pub fn feed_items(xml: &str) -> Result<Vec<Value>, String> {
    let mut reader = Reader::from_str(xml);
    let mut items: Vec<Value> = Vec::new();
    let mut root = String::new();
    let mut cur: Option<Item> = None;
    // The field of the current item whose text is being read.
    let mut field = String::new();
    let mut text = String::new();
    loop {
        let ev = match reader.read_event() {
            Ok(ev) => ev,
            // A feed broken part way still yields what came before the break.
            Err(e) if !items.is_empty() => {
                tracing::info!(target: "amux::crm", error = %e, kept = items.len(), measured = true, n_considered = items.len(),
                    verdict = "crm_feed_truncated", "a feed stopped parsing part way; the items before the break are kept");
                break;
            }
            Err(e) => return Err(format!("not a readable RSS or Atom feed: {e}")),
        };
        let empty = matches!(ev, Event::Empty(_));
        match ev {
            Event::Start(s) | Event::Empty(s) => {
                let name = s.local_name().as_ref().to_ascii_lowercase();
                if root.is_empty() {
                    root = name.clone();
                }
                if (name == "item" || name == "entry") && !empty {
                    cur = Some(Item::default());
                    field.clear();
                    continue;
                }
                let Some(it) = cur.as_mut() else { continue };
                if name == "link" {
                    // Atom: <link href=".." rel="alternate"/>; the alternate (or
                    // a link with no rel) is the item's page. RSS: text content.
                    let (mut href, mut rel) = (String::new(), String::new());
                    for a in s.attributes().flatten() {
                        let v = a.normalized_value(quick_xml::XmlVersion::Implicit1_0).map(|v| v.into_owned()).unwrap_or_default();
                        match a.key.local_name().as_ref() {
                            "href" => href = v,
                            "rel" => rel = v,
                            _ => {}
                        }
                    }
                    if !href.is_empty() {
                        if (rel.is_empty() || rel == "alternate") && it.link.is_empty() {
                            it.link = href;
                        }
                        continue;
                    }
                }
                if !empty && matches!(name.as_str(), "title" | "link" | "guid" | "id" | "pubdate" | "published" | "updated" | "date") {
                    field = name;
                    text.clear();
                }
            }
            Event::Text(t) if !field.is_empty() => text.push_str(&t.xml10_content()),
            Event::CData(t) if !field.is_empty() => text.push_str(&t.xml10_content()),
            Event::GeneralRef(r) if !field.is_empty() => {
                let c = r.resolve_char_ref().ok().flatten().or_else(|| named_ref(&r.xml10_content()));
                if let Some(c) = c {
                    text.push(c);
                }
            }
            Event::End(e) => {
                let name = e.local_name().as_ref().to_ascii_lowercase();
                if name == "item" || name == "entry" {
                    if let Some(v) = cur.take().and_then(Item::into_value) {
                        items.push(v);
                    }
                    field.clear();
                    if items.len() >= FEED_MAX_ITEMS {
                        break;
                    }
                    continue;
                }
                if name != field {
                    continue;
                }
                if let Some(it) = cur.as_mut() {
                    let t = std::mem::take(&mut text);
                    match name.as_str() {
                        "title" if it.title.is_empty() => it.title = t,
                        "link" if it.link.is_empty() => it.link = t,
                        "guid" | "id" if it.guid.is_empty() => it.guid = t,
                        "pubdate" | "published" | "updated" | "date" if it.date.is_empty() => it.date = t,
                        _ => {}
                    }
                }
                field.clear();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !matches!(root.as_str(), "rss" | "feed" | "rdf") {
        return Err(if root.is_empty() { "not an RSS or Atom feed: the body is empty".into() } else { format!("not an RSS or Atom feed: the document is <{root}>") });
    }
    Ok(items)
}

/// The newest item of a check that has a link to act on: the latest dated one
/// when the items carry dates, else the first (feeds and profile pages list
/// newest first). A sequence's `comment` step comments on it.
pub fn newest_item(items: &[Value]) -> Option<&Value> {
    let linked: Vec<&Value> = items
        .iter()
        .filter(|v| v.get("url").and_then(Value::as_str).is_some_and(|u| u.starts_with("https://") || u.starts_with("http://")))
        .collect();
    let dated = |v: &Value| -> Option<chrono::DateTime<chrono::FixedOffset>> {
        let d = ["date", "published", "pubDate"].iter().find_map(|k| v.get(*k).and_then(Value::as_str))?;
        chrono::DateTime::parse_from_rfc3339(d.trim()).or_else(|_| chrono::DateTime::parse_from_rfc2822(d.trim())).ok()
    };
    linked.iter().filter_map(|v| dated(v).map(|d| (d, *v))).max_by_key(|(d, _)| *d).map(|(_, v)| v).or_else(|| linked.first().copied())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const RSS: &str = r#"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Acme press</title><link>https://acme.io/press</link>
<item><title>Acme raises &amp; grows</title><link>https://acme.io/press/raise</link><guid isPermaLink="false">acme-1</guid><pubDate>Tue, 01 Dec 2026 09:00:00 GMT</pubDate></item>
<item><title><![CDATA[Acme ships <b>search</b>]]></title><link>https://acme.io/press/search</link><pubDate>Mon, 30 Nov 2026 09:00:00 GMT</pubDate></item>
</channel></rss>"#;

    pub(crate) const ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom"><title>Beta news</title>
<entry><title type="html">Beta opens a lab</title><link rel="alternate" href="https://beta.io/news/lab"/><link rel="edit" href="https://beta.io/edit/1"/><id>tag:beta.io,2026:1</id><updated>2026-12-02T10:00:00Z</updated></entry>
</feed>"#;

    #[test]
    fn rss_and_atom_items_read_with_their_link_guid_and_date() {
        let r = feed_items(RSS).unwrap();
        assert_eq!(r.len(), 2, "{r:?}");
        assert_eq!(r[0]["title"], "Acme raises & grows");
        assert_eq!((r[0]["url"].as_str(), r[0]["guid"].as_str()), (Some("https://acme.io/press/raise"), Some("acme-1")));
        assert_eq!(r[0]["date"], "2026-12-01T09:00:00+00:00");
        assert_eq!(r[1]["title"], "Acme ships <b>search</b>", "CDATA is read as written");
        let a = feed_items(ATOM).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!((a[0]["url"].as_str(), a[0]["guid"].as_str()), (Some("https://beta.io/news/lab"), Some("tag:beta.io,2026:1")), "the alternate link, never the edit link");
        assert!(feed_items("<html><body>hi</body></html>").unwrap_err().contains("<html>"));
    }

    #[test]
    fn a_long_feed_is_cut_at_the_bound() {
        let body: String = (0..250).map(|i| format!("<item><title>n{i}</title><link>https://x.io/{i}</link></item>")).collect();
        let r = feed_items(&format!("<rss><channel>{body}</channel></rss>")).unwrap();
        assert_eq!(r.len(), FEED_MAX_ITEMS);
        assert_eq!(r[0]["title"], "n0");
    }

    #[test]
    fn a_google_news_query_builds_the_rss_search_url() {
        assert_eq!(google_news_url(" Acme Corp funding "), "https://news.google.com/rss/search?q=Acme%20Corp%20funding");
        assert_eq!(google_news_url("\"acme.io\" & launch"), "https://news.google.com/rss/search?q=%22acme.io%22%20%26%20launch");
    }

    #[test]
    fn the_newest_item_is_the_latest_dated_one_with_a_link_else_the_first() {
        let items = vec![
            json!({"title": "no link"}),
            json!({"title": "old", "url": "https://x.io/old", "date": "2026-11-01T00:00:00Z"}),
            json!({"title": "new", "url": "https://x.io/new", "date": "2026-12-01T00:00:00Z"}),
        ];
        assert_eq!(newest_item(&items).unwrap()["title"], "new");
        let undated = vec![json!({"title": "a"}), json!({"title": "b", "url": "https://x.io/b"}), json!({"title": "c", "url": "https://x.io/c"})];
        assert_eq!(newest_item(&undated).unwrap()["title"], "b");
        assert!(newest_item(&[json!({"title": "text only"})]).is_none());
    }
}
