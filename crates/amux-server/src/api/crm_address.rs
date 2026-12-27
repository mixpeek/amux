//! Address values in the CRM are checked before they are saved (owner,
//! 2026-12-26: "make sure crm addresses are validated too ... automatically via
//! amux").
//!
//! An attribute of type `address` takes a one-line address, or an object
//! `{address, unit?, label?, verify?}`. Before any write, the route sends each
//! one to the US Census Bureau geocoder (no key, public data) and stores what it
//! matched: the normalized line, coordinates and the date it was checked. An
//! address the geocoder cannot match is refused with the reason, so a typo or
//! a wrong ZIP never lands silently. On 2026-12-26 it corrected "756 Washington
//! St, New York, NY 10010" to ZIP 10014.
//!
//! The geocoder drops apartment and suite numbers, so `unit` is kept beside the
//! matched line. `verify: false` stores an address unchecked (one outside the
//! US, which the Census cannot match), marked `verified: "no"`.

use serde_json::{json, Map, Value};
use std::time::Duration;

const CENSUS: &str = "https://geocoding.geo.census.gov/geocoder/locations/onelineaddress";

/// What a caller sent for one address, read into its parts.
#[derive(Debug, PartialEq)]
pub(crate) struct Asked {
    pub input: String,
    pub unit: String,
    pub label: String,
    pub verify: bool,
}

pub(crate) fn asked(v: &Value) -> Result<Asked, String> {
    let s = |o: &Map<String, Value>, k: &str| o.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    match v {
        Value::String(t) => Ok(Asked { input: t.trim().to_string(), unit: String::new(), label: String::new(), verify: true }),
        Value::Object(o) => Ok(Asked {
            input: s(o, "address"),
            unit: s(o, "unit"),
            label: s(o, "label"),
            verify: o.get("verify").and_then(Value::as_bool) != Some(false),
        }),
        _ => Err("an address is a line of text or {address, unit, label}".into()),
    }
}

/// The geocoder's best match: (normalized line, longitude, latitude), or None.
pub(crate) fn census_match(body: &Value) -> Option<(String, f64, f64)> {
    let m = body.pointer("/result/addressMatches/0")?;
    let line = m.get("matchedAddress")?.as_str()?.to_string();
    let x = m.pointer("/coordinates/x")?.as_f64()?;
    let y = m.pointer("/coordinates/y")?.as_f64()?;
    Some((line, x, y))
}

/// The value stored for an address that was checked (or deliberately not).
pub(crate) fn stored(a: &Asked, matched: Option<(String, f64, f64)>, today: &str) -> Value {
    let mut v = match matched {
        Some((line, lon, lat)) => json!({ "address": line, "lat": lat, "lon": lon, "verified": "census" }),
        None => json!({ "address": a.input, "verified": "no" }),
    };
    v["input"] = json!(a.input);
    v["checked"] = json!(today);
    if !a.unit.is_empty() {
        v["unit"] = json!(a.unit);
    }
    if !a.label.is_empty() {
        v["label"] = json!(a.label);
    }
    v
}

/// Does this value have the shape `verify` produces? A shape check only: every
/// write route runs `verify_values` first, which re-derives the value from its
/// `address` (a caller-sent "verified": "census" is checked again, never trusted).
pub(crate) fn is_stored(v: &Value) -> bool {
    v.get("checked").and_then(Value::as_str).is_some_and(|d| !d.is_empty())
        && matches!(v.get("verified").and_then(Value::as_str), Some("census" | "no"))
        && v.get("address").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
}

/// Check one address with the Census geocoder. Err carries a reason a person
/// can act on.
pub(crate) async fn verify(v: &Value) -> Result<Value, String> {
    let a = asked(v)?;
    if a.input.is_empty() {
        return Err("an address needs its street, city, state and ZIP".into());
    }
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    if !a.verify {
        return Ok(stored(&a, None, &today));
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent("amux-crm")
        .build()
        .map_err(|e| format!("could not check the address: {e}"))?;
    let body: Value = client
        .get(CENSUS)
        .query(&[("address", a.input.as_str()), ("benchmark", "Public_AR_Current"), ("format", "json")])
        .send()
        .await
        .map_err(|e| format!("could not reach the address checker (census.gov): {e}; try again, or send verify: false"))?
        .json()
        .await
        .map_err(|e| format!("the address checker answered with something unreadable: {e}"))?;
    match census_match(&body) {
        Some(m) => {
            tracing::info!(target: "amux::crm", measured = true, n_considered = 1, verdict = "crm_address_verified", "an address matched the Census geocoder");
            Ok(stored(&a, Some(m), &today))
        }
        None => {
            tracing::info!(target: "amux::crm", measured = true, n_considered = 1, verdict = "crm_address_unmatched", "an address did not match; nothing was saved");
            Err(format!(
                "{:?} did not match a US address (Census geocoder); check the street, city, state and ZIP, or send {{\"address\": ..., \"verify\": false}} for one outside the US",
                a.input
            ))
        }
    }
}

/// Replace every address-typed value in `values` with its checked form, before
/// the write. `types` maps an attribute slug (or id) to (type, multi).
pub(crate) async fn verify_values(values: &mut Map<String, Value>, types: &[(String, String, String, bool)]) -> Result<(), String> {
    for (slug, v) in values.iter_mut() {
        let Some((_, _, _, multi)) = types.iter().find(|(s, id, ty, _)| (s == slug || id == slug) && ty == "address") else { continue };
        if v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()) {
            continue;
        }
        let items: Vec<Value> = match (v.clone(), multi) {
            (Value::Array(l), true) => l,
            (Value::Array(_), false) => return Err(format!("{slug} holds one address")),
            (one, _) => vec![one],
        };
        let mut out = Vec::with_capacity(items.len());
        for i in &items {
            out.push(verify(i).await.map_err(|e| format!("{slug}: {e}"))?);
        }
        *v = if *multi { Value::Array(out) } else { out.into_iter().next().unwrap_or(Value::Null) };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_census_match_gives_the_normalized_line_and_coordinates() {
        let body = json!({"result": {"addressMatches": [{"matchedAddress": "756 WASHINGTON ST, NEW YORK, NY, 10014",
            "coordinates": {"x": -74.0077, "y": 40.7368}}]}});
        let (line, x, y) = census_match(&body).unwrap();
        assert_eq!(line, "756 WASHINGTON ST, NEW YORK, NY, 10014");
        assert!((x + 74.0077).abs() < 1e-9 && (y - 40.7368).abs() < 1e-9);
        assert_eq!(census_match(&json!({"result": {"addressMatches": []}})), None);
    }

    #[test]
    fn an_address_keeps_its_unit_and_label_and_says_how_it_was_checked() {
        let a = asked(&json!({"address": "756 Washington St, New York, NY 10010", "unit": "1A", "label": "nyc"})).unwrap();
        let v = stored(&a, Some(("756 WASHINGTON ST, NEW YORK, NY, 10014".into(), -74.0, 40.7)), "2026-12-26");
        assert_eq!(v["address"], "756 WASHINGTON ST, NEW YORK, NY, 10014");
        assert_eq!(v["input"], "756 Washington St, New York, NY 10010");
        assert_eq!((v["unit"].as_str(), v["label"].as_str(), v["verified"].as_str()), (Some("1A"), Some("nyc"), Some("census")));
        assert!(is_stored(&v));
        let off = stored(&asked(&json!({"address": "1 Rue de Rivoli, Paris", "verify": false})).unwrap(), None, "2026-12-26");
        assert_eq!(off["verified"], "no");
        assert!(is_stored(&off));
    }

    #[test]
    fn a_value_a_caller_made_up_is_not_taken_as_checked() {
        assert!(!is_stored(&json!("14103 Woodens Ln, Reisterstown, MD 21136")));
        assert!(!is_stored(&json!({"address": "x", "verified": "yes", "checked": "2026-12-26"})));
        assert!(!is_stored(&json!({"address": "x", "verified": "census"})));
        assert!(asked(&json!(5)).is_err());
    }

    #[test]
    fn a_value_sent_already_marked_census_is_checked_again() {
        // verify_values hands every value to verify, which geocodes `address`
        // afresh: the forged marks are dropped, the line is what gets checked.
        let forged = json!({"address": "123 Fake St, Nowhere, XX 00000", "verified": "census", "checked": "2026-12-26", "lat": 0, "lon": 0});
        let a = asked(&forged).unwrap();
        assert!(a.verify);
        assert_eq!(a.input, "123 Fake St, Nowhere, XX 00000");
        let unmatched = stored(&a, None, "2026-12-27");
        assert_eq!(unmatched["verified"], "no");
    }
}
