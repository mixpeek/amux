//! Where a visit came from. The channel rules are Google Analytics 4's default channel
//! group (support.google.com/analytics/answer/9756891, read 2026-12-26), with the AI
//! Assistant channel, so numbers here line up with the ones people know. Outreach amux
//! sent itself is its own channel: GA would file it under Email or Social.
//!
//! The answer is written on the event when it arrives (`$channel`, `$source`, `$medium`,
//! `$campaign`), so every question can filter and split by it.

use serde_json::{json, Map, Value};

const SEARCH: &[&str] = &["google", "bing", "duckduckgo", "yahoo", "yandex", "baidu", "ecosia", "startpage", "naver", "qwant", "sogou", "search.brave", "kagi"];
const SOCIAL: &[&str] = &["facebook", "instagram", "linkedin", "lnkd.in", "twitter", "x.com", "t.co", "reddit", "threads", "bsky", "mastodon", "pinterest", "tiktok", "ycombinator", "discord", "slack", "quora", "producthunt", "whatsapp", "telegram", "medium.com", "lobste.rs"];
const VIDEO: &[&str] = &["youtube", "youtu.be", "vimeo", "twitch", "dailymotion", "wistia"];
const SHOPPING: &[&str] = &["shopping.google", "amazon", "ebay", "etsy", "walmart", "shopify"];
const AI: &[&str] = &["chatgpt", "openai", "perplexity", "claude.ai", "anthropic", "gemini.google", "copilot", "phind", "you.com", "grok", "deepseek", "mistral", "meta.ai", "poe.com"];
/// Ad click ids, and whose they are.
pub const CLICK_IDS: &[(&str, &str, &str)] = &[
    ("gclid", "google", "cpc"), ("gbraid", "google", "cpc"), ("wbraid", "google", "cpc"), ("gad_source", "google", "cpc"), ("dclid", "google", "display"),
    ("msclkid", "bing", "cpc"), ("fbclid", "facebook", ""), ("li_fat_id", "linkedin", "paid_social"), ("twclid", "x", "paid_social"),
    ("ttclid", "tiktok", "paid_social"), ("rdt_cid", "reddit", "paid_social"), ("igshid", "instagram", ""), ("epik", "pinterest", ""), ("qclid", "quora", "paid_social"),
    ("sccid", "snapchat", "paid_social"), ("oppref", "openai", "cpc"), ("irclid", "impact", "affiliate"), ("mc_cid", "mailchimp", "email"), ("_kx", "klaviyo", "email"),
];

/// `word` names a site: the whole of `s`, or a label of a host in it. "x.com" is not in "netflix.com".
fn names(s: &str, list: &[&str]) -> bool {
    list.iter().any(|w| s.match_indices(w).any(|(i, _)| {
        let edge = |c: Option<char>| c.is_none_or(|c| !c.is_ascii_alphanumeric());
        edge(s[..i].chars().next_back()) && edge(s[i + w.len()..].chars().next())
    }))
}

pub fn channel(source: &str, medium: &str, campaign: &str) -> &'static str {
    let (s, m, c) = (source.trim().to_lowercase(), medium.trim().to_lowercase(), campaign.trim().to_lowercase());
    let paid = m.contains("cp") && m != "cpm" || m == "ppc" || m == "retargeting" || m.starts_with("paid");
    let shop = names(&s, SHOPPING) || c.contains("shopping") || c.split(|x: char| !x.is_ascii_alphanumeric()).any(|w| w == "shop");
    let is = |l: &[&str]| l.contains(&m.as_str());
    let mail = |x: &str| ["email", "e-mail", "e_mail", "e mail"].contains(&x);
    if m == "outbound" { return "Outbound"; }
    if (s.is_empty() || s == "$direct" || s == "(direct)" || s == "direct") && (m.is_empty() || is(&["(none)", "(not set)"])) && c.is_empty() { return "Direct"; }
    if c.contains("cross-network") { return "Cross-network"; }
    if paid {
        return if shop { "Paid Shopping" } else if names(&s, SEARCH) { "Paid Search" } else if names(&s, SOCIAL) { "Paid Social" } else if names(&s, VIDEO) { "Paid Video" } else { "Paid Other" };
    }
    if is(&["display", "banner", "expandable", "interstitial", "cpm"]) { return "Display"; }
    // Before search: gemini.google.com and copilot are not a search results page.
    if m == "ai-assistant" || names(&s, AI) { return "AI Assistant"; }
    if shop { return "Organic Shopping"; }
    if is(&["social", "social-network", "social-media", "sm", "social network", "social media"]) { return "Organic Social"; }
    if mail(&s) || mail(&m) { return "Email"; }
    if names(&s, SOCIAL) { return "Organic Social"; }
    if names(&s, VIDEO) || m.contains("video") { return "Organic Video"; }
    if names(&s, SEARCH) || m == "organic" { return "Organic Search"; }
    if m == "affiliate" { return "Affiliates"; }
    if m == "audio" { return "Audio"; }
    if s == "sms" || m == "sms" { return "SMS"; }
    if m.ends_with("push") || m.contains("mobile") || m.contains("notification") || s == "firebase" { return "Mobile Push"; }
    if is(&["referral", "app", "link"]) { return "Referral"; }
    "Unassigned"
}

/// The registrable part, near enough: `docs.example.com` and `example.com` are one site.
pub fn root(host: &str) -> &str {
    let h = host.split(':').next().unwrap_or(host);
    let parts: Vec<&str> = h.split('.').collect();
    // co.uk, com.au and the like keep three.
    let keep = if parts.len() > 2 && parts[parts.len() - 1].len() == 2 && ["co", "com", "org", "net", "gov", "ac", "edu"].contains(&parts[parts.len() - 2]) { 3 } else { 2 };
    let skip: usize = parts.iter().rev().skip(keep).map(|p| p.len() + 1).sum();
    &h[skip..]
}

/// Write where a page view came from on it. A move inside the site came from nowhere new
/// and gets nothing. `first` is a view that opened a visit.
pub fn stamp(p: &mut Map<String, Value>) {
    let g = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (mut source, mut medium, campaign) = (g("utm_source"), g("utm_medium"), g("utm_campaign"));
    let (host, from) = (g("$host"), g("$referring_domain"));
    let outside = !from.is_empty() && from != "$direct" && root(&from) != root(&host);
    if source.is_empty() && medium.is_empty() && campaign.is_empty() {
        if let Some((_, s, m)) = CLICK_IDS.iter().find(|(k, ..)| !g(k).is_empty()) {
            source = s.to_string();
            // fbclid is on every link out of Facebook, paid or not.
            medium = if m.is_empty() { "social".into() } else { m.to_string() };
        } else if outside {
            source = from.strip_prefix("www.").unwrap_or(&from).to_string();
            medium = "referral".into();
        } else if from == "$direct" || from.is_empty() {
            if p.get("$entry").and_then(Value::as_bool) != Some(true) {
                return;
            }
            source = "(direct)".into();
            medium = "(none)".into();
        } else {
            return;
        }
    }
    let c = channel(&source, &medium, &campaign);
    let medium = match c { "Organic Search" if medium == "referral" => "organic".into(), "Organic Social" if medium == "referral" => "social".into(), "AI Assistant" if medium == "referral" => "ai-assistant".into(), _ => medium };
    p.insert("$channel".into(), json!(c));
    p.insert("$source".into(), json!(if source.is_empty() { "(not set)" } else { &source }));
    p.insert("$medium".into(), json!(if medium.is_empty() { "(not set)" } else { &medium }));
    if !campaign.is_empty() {
        p.insert("$campaign".into(), json!(campaign));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_follow_ga4() {
        for (s, m, c, want) in [
            ("(direct)", "(none)", "", "Direct"), ("google", "cpc", "brand", "Paid Search"), ("google", "organic", "", "Organic Search"),
            ("www.google.com", "referral", "", "Organic Search"), ("linkedin", "paid_social", "", "Paid Social"), ("lnkd.in", "referral", "", "Organic Social"),
            ("youtube.com", "referral", "", "Organic Video"), ("newsletter", "email", "dec", "Email"), ("chatgpt.com", "referral", "", "AI Assistant"),
            ("gemini.google.com", "referral", "", "AI Assistant"), ("netflix.com", "referral", "", "Referral"), ("google", "cpm", "", "Display"),
            ("partner", "affiliate", "", "Affiliates"), ("google", "cpc", "cross-network", "Cross-network"), ("google", "cpc", "winter shop", "Paid Shopping"),
            ("whatever", "strange", "", "Unassigned"), ("email", "outbound", "SEQ-1", "Outbound"), ("linkedin", "social", "launch", "Organic Social"),
        ] {
            assert_eq!(channel(s, m, c), want, "{s} / {m} / {c}");
        }
    }

    fn at(v: Value) -> Value {
        let Value::Object(mut m) = v else { panic!() };
        stamp(&mut m);
        Value::Object(m)
    }

    #[test]
    fn a_view_is_stamped_once_from_outside_and_never_from_within() {
        assert_eq!(at(json!({"$host": "mixpeek.com", "$referring_domain": "t.co"}))["$channel"], "Organic Social");
        assert_eq!(at(json!({"$host": "docs.mixpeek.com", "$referring_domain": "mixpeek.com", "$entry": true}))["$channel"], Value::Null);
        assert_eq!(at(json!({"$host": "a.com", "$referring_domain": "$direct", "$entry": true}))["$channel"], "Direct");
        assert_eq!(at(json!({"$host": "a.com", "$referring_domain": "$direct"}))["$channel"], Value::Null, "a later page in a visit is not a new arrival");
        let g = at(json!({"$host": "a.com", "$referring_domain": "www.google.com", "gclid": "x"}));
        assert_eq!((&g["$channel"], &g["$medium"]), (&json!("Paid Search"), &json!("cpc")));
        assert_eq!(at(json!({"$host": "a.com", "$referring_domain": "www.bing.com"}))["$medium"], "organic");
        assert_eq!((root("a.b.example.com"), root("shop.example.co.uk"), root("app.mxp.co"), root("localhost:80")), ("example.com", "example.co.uk", "mxp.co", "localhost"));
    }
}
