//! The Map's questions about the world: place search, a place's photo, what is
//! at a point, and directions. Nothing here reads or writes the store; pins are
//! map_store.rs. Mounted under /api/map, so the dashboard, `amux map` and any
//! worker ask the same way.
//!
//! Who answers, and what it costs:
//! - Search and photos: Google Places when GOOGLE_MAPS_API_KEY is set. Each
//!   call is billed, so the page calls only when a person asks. With no key,
//!   search is OpenStreetMap's Nominatim and there are no photos.
//! - What is here: Nominatim, free.
//! - Directions: OSRM on OpenStreetMap data, run by FOSSGIS, free. Its policy is
//!   one request a second, attribution, and no heavy use; `routing_turn` keeps
//!   the first. AMUX_ROUTING_BASE points at another OSRM host. It has no live
//!   traffic and no transit, and the answer says so.
//!
//! Logs carry counts and verdicts, never a coordinate or a search term: where a
//! person is or wants to go is private (A18).

use super::AppState;
use axum::extract::Query;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::time::Duration;

const USER_AGENT: &str = concat!("amux/", env!("CARGO_PKG_VERSION"), " (+https://github.com/mixpeek/amux)");

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/search", get(search))
        .route("/photo", get(photo))
        .route("/reverse", get(reverse))
        .route("/directions", get(directions))
}

pub fn google_key() -> Option<String> {
    std::env::var("GOOGLE_MAPS_API_KEY").ok().filter(|k| !k.is_empty())
}

fn base(var: &str, default: &str) -> String {
    std::env::var(var).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.into())
}

pub fn places_base() -> String {
    base("AMUX_GOOGLE_PLACES_BASE", "https://places.googleapis.com/v1")
}

fn nominatim_base() -> String {
    base("AMUX_NOMINATIM_BASE", "https://nominatim.openstreetmap.org")
}

fn routing_base() -> String {
    base("AMUX_ROUTING_BASE", "https://routing.openstreetmap.de")
}

fn client(secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder().user_agent(USER_AGENT).timeout(Duration::from_secs(secs)).build().map_err(|e| e.to_string())
}

/// Send, with any failure as text that carries no address (it holds a place).
async fn send(r: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
    r.send().await.map_err(|e| e.without_url().to_string())
}

fn refuse(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({"ok": false, "error": msg}))).into_response()
}

/// "lat,lng", in range.
fn parse_point(s: &str) -> Option<(f64, f64)> {
    let (a, b) = s.split_once(',')?;
    let (lat, lng) = (a.trim().parse::<f64>().ok()?, b.trim().parse::<f64>().ok()?);
    ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lng)).then_some((lat, lng))
}

// ---------------------------------------------------------------- search

#[derive(serde::Deserialize, Default)]
struct SearchParams {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    lat: Option<f64>,
    #[serde(default)]
    lon: Option<f64>,
    /// Meters around lat/lon to favor. The page sends what is on screen.
    #[serde(default)]
    radius: Option<f64>,
    #[serde(default)]
    limit: Option<u32>,
}

/// One request per call. `rating` and the hours set the price tier, and every
/// other field here is in that tier or below; a review, a summary or an
/// amenity would move the whole request up one.
const SEARCH_FIELDS: &str = "id,displayName,formattedAddress,location,types,primaryTypeDisplayName,rating,userRatingCount,priceLevel,currentOpeningHours.openNow,regularOpeningHours.weekdayDescriptions,businessStatus,nationalPhoneNumber,websiteUri,googleMapsUri,photos";

async fn search(Query(p): Query<SearchParams>) -> Response {
    let q = p.q.as_deref().unwrap_or("").trim().to_string();
    if q.is_empty() {
        return Json(json!([])).into_response();
    }
    if let Some(key) = google_key() {
        match google_search(&key, &q, &p).await {
            Ok(r) => {
                tracing::info!(target: "amux::map", verdict = "map_search", provider = "google", google_calls = 1,
                    measured = true, n_considered = r.len(), "place search");
                return Json(Value::Array(r)).into_response();
            }
            // Say why the paid search failed: the free one answers in its
            // place, and a dead key looked like a working one.
            Err(e) => tracing::warn!(target: "amux::map", verdict = "map_search_fallback", error = %e,
                "Google place search failed; using OpenStreetMap"),
        }
    }
    match nominatim_search(&q, &p).await {
        Ok(r) => Json(Value::Array(r)).into_response(),
        Err(e) => {
            tracing::warn!(target: "amux::map", verdict = "map_search_failed", error = %e, "no place search answered");
            refuse(StatusCode::BAD_GATEWAY, "Place search did not answer")
        }
    }
}

async fn google_search(key: &str, q: &str, p: &SearchParams) -> Result<Vec<Value>, String> {
    let mut body = json!({"textQuery": q, "languageCode": "en", "maxResultCount": p.limit.unwrap_or(6).clamp(1, 20)});
    if let (Some(lat), Some(lon)) = (p.lat, p.lon) {
        body["locationBias"] = json!({"circle": {"center": {"latitude": lat, "longitude": lon},
            "radius": p.radius.unwrap_or(50_000.0).clamp(100.0, 50_000.0)}});
    }
    let mask = SEARCH_FIELDS.split(',').map(|f| format!("places.{f}")).collect::<Vec<_>>().join(",");
    let r = send(client(8)?.post(format!("{}/places:searchText", places_base()))
        .header("X-Goog-Api-Key", key).header("X-Goog-FieldMask", mask).json(&body)).await?;
    if !r.status().is_success() {
        return Err(format!("HTTP {}", r.status().as_u16()));
    }
    let d: Value = r.json().await.map_err(|e| e.without_url().to_string())?;
    Ok(d["places"].as_array().map(|a| a.iter().map(google_result).collect()).unwrap_or_default())
}

/// A Google place in the page's shape. A field Google did not send is absent.
fn google_result(place: &Value) -> Value {
    let loc = &place["location"];
    let mut r = json!({
        "name": place["displayName"]["text"].as_str().unwrap_or(""),
        "display_name": place["formattedAddress"].as_str().unwrap_or(""),
        // Strings, as the page and `amux map add` have always read them.
        "lat": loc["latitude"].as_f64().unwrap_or(0.0).to_string(),
        "lon": loc["longitude"].as_f64().unwrap_or(0.0).to_string(),
        "type": place["types"][0].as_str().unwrap_or(""),
        "source": "google",
        "place_id": place["id"].as_str().unwrap_or(""),
    });
    let price = match place["priceLevel"].as_str().unwrap_or("") {
        "PRICE_LEVEL_FREE" => json!(0),
        "PRICE_LEVEL_INEXPENSIVE" => json!(1),
        "PRICE_LEVEL_MODERATE" => json!(2),
        "PRICE_LEVEL_EXPENSIVE" => json!(3),
        "PRICE_LEVEL_VERY_EXPENSIVE" => json!(4),
        _ => Value::Null,
    };
    for (k, v) in [
        ("rating", place["rating"].clone()),
        ("rating_count", place["userRatingCount"].clone()),
        ("price_level", price),
        ("open_now", place["currentOpeningHours"]["openNow"].clone()),
        ("hours", place["regularOpeningHours"]["weekdayDescriptions"].clone()),
        ("business_status", place["businessStatus"].clone()),
        ("phone", place["nationalPhoneNumber"].clone()),
        ("website", place["websiteUri"].clone()),
        ("maps_uri", place["googleMapsUri"].clone()),
        ("type_label", place["primaryTypeDisplayName"]["text"].clone()),
        ("photo_name", place["photos"][0]["name"].clone()),
    ] {
        if !v.is_null() {
            r[k] = v;
        }
    }
    r
}

async fn nominatim_search(q: &str, p: &SearchParams) -> Result<Vec<Value>, String> {
    let limit = p.limit.unwrap_or(6).clamp(1, 20).to_string();
    let mut query = vec![("q", q.to_string()), ("format", "json".into()), ("limit", limit), ("addressdetails", "1".into())];
    if let (Some(lat), Some(lon)) = (p.lat, p.lon) {
        // Favors what is on screen without hiding the rest (bounded is off).
        let d = p.radius.unwrap_or(50_000.0).clamp(100.0, 50_000.0) / 111_000.0;
        let dx = d / lat.to_radians().cos().max(0.05);
        query.push(("viewbox", format!("{},{},{},{}", lon - dx, lat + d, lon + dx, lat - d)));
    }
    let d = nominatim("search", &query).await?;
    Ok(d.as_array().map(|a| a.iter().map(osm_result).collect()).unwrap_or_default())
}

async fn nominatim(path: &str, query: &[(&str, String)]) -> Result<Value, String> {
    let r = send(client(6)?.get(format!("{}/{path}", nominatim_base())).query(query).header("Accept-Language", "en")).await?;
    if !r.status().is_success() {
        return Err(format!("HTTP {}", r.status().as_u16()));
    }
    r.json().await.map_err(|e| e.without_url().to_string())
}

fn osm_result(r: &Value) -> Value {
    let display = r["display_name"].as_str().unwrap_or("");
    let name = r["name"].as_str().filter(|s| !s.is_empty()).unwrap_or_else(|| display.split(',').next().unwrap_or(""));
    json!({
        "name": name, "display_name": display,
        "lat": r["lat"].as_str().unwrap_or("0"), "lon": r["lon"].as_str().unwrap_or("0"),
        "type": r["type"].as_str().unwrap_or(""),
        "category": r["category"].as_str().or(r["class"].as_str()).unwrap_or(""),
        "source": "osm",
    })
}

// ---------------------------------------------------------------- photo

#[derive(serde::Deserialize)]
struct PhotoParams {
    name: String,
    #[serde(default)]
    w: Option<u32>,
}

/// `places/<id>/photos/<id>` and nothing else, so this cannot be pointed at
/// another Google path with the key attached.
fn photo_name_ok(n: &str) -> bool {
    let id = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let parts: Vec<&str> = n.split('/').collect();
    matches!(parts[..], ["places", a, "photos", b] if id(a) && id(b))
}

/// Sends the browser to the picture's own short-lived address. The key stays
/// here; it used to be in every `<img>` on the page.
async fn photo(Query(p): Query<PhotoParams>) -> Response {
    if !photo_name_ok(&p.name) {
        return refuse(StatusCode::BAD_REQUEST, "name must be places/<id>/photos/<id>");
    }
    let Some(key) = google_key() else { return refuse(StatusCode::NOT_FOUND, "GOOGLE_MAPS_API_KEY is not set") };
    let w = p.w.unwrap_or(400).clamp(80, 1600).to_string();
    let r = match client(8) {
        Ok(c) => send(c.get(format!("{}/{}/media", places_base(), p.name))
            .query(&[("maxWidthPx", w.as_str()), ("skipHttpRedirect", "true")]).header("X-Goog-Api-Key", key)).await,
        Err(e) => Err(e),
    };
    let (status, uri) = match r {
        Ok(r) => {
            let s = r.status().as_u16();
            (s, r.json::<Value>().await.ok().and_then(|d| d["photoUri"].as_str().map(str::to_string)))
        }
        Err(_) => (0, None),
    };
    match uri.filter(|u| u.starts_with("https://")) {
        // The browser keeps the answer, so scrolling a list does not buy the
        // same photo again.
        Some(u) => (StatusCode::FOUND, [(header::LOCATION, u), (header::CACHE_CONTROL, "private, max-age=3600".into())]).into_response(),
        None => {
            tracing::warn!(target: "amux::map", verdict = "map_photo_failed", status, "Google sent no photo");
            refuse(StatusCode::BAD_GATEWAY, "Google sent no photo")
        }
    }
}

// ---------------------------------------------------------------- what is here

#[derive(serde::Deserialize)]
struct AtParams {
    at: String,
}

async fn reverse(Query(p): Query<AtParams>) -> Response {
    let Some((lat, lng)) = parse_point(&p.at) else { return refuse(StatusCode::BAD_REQUEST, "at must be lat,lng") };
    let q = [("lat", lat.to_string()), ("lon", lng.to_string()), ("format", "json".into()), ("zoom", "18".into())];
    match nominatim("reverse", &q).await {
        Ok(d) if d.get("error").is_none() => Json(json!({"ok": true, "place": osm_result(&d)})).into_response(),
        Ok(_) => Json(json!({"ok": true, "place": null})).into_response(),
        Err(e) => {
            tracing::warn!(target: "amux::map", verdict = "map_reverse_failed", error = %e, "address lookup failed");
            refuse(StatusCode::BAD_GATEWAY, "The address lookup did not answer")
        }
    }
}

// ---------------------------------------------------------------- directions

#[derive(serde::Deserialize)]
struct DirectionsParams {
    from: String,
    to: String,
    #[serde(default)]
    mode: Option<String>,
}

/// Waits until a second has passed since the last routing request, as the
/// host's usage policy asks.
async fn routing_turn() {
    static LAST: tokio::sync::Mutex<Option<tokio::time::Instant>> = tokio::sync::Mutex::const_new(None);
    let mut last = LAST.lock().await;
    if let Some(t) = *last {
        tokio::time::sleep_until(t + Duration::from_secs(1)).await;
    }
    *last = Some(tokio::time::Instant::now());
}

async fn directions(Query(p): Query<DirectionsParams>) -> Response {
    let (Some(from), Some(to)) = (parse_point(&p.from), parse_point(&p.to)) else {
        return refuse(StatusCode::BAD_REQUEST, "from and to must each be lat,lng");
    };
    let mode = p.mode.as_deref().unwrap_or("driving");
    let profile = match mode {
        "driving" => "car",
        "walking" => "foot",
        "cycling" => "bike",
        _ => return refuse(StatusCode::BAD_REQUEST, "mode must be driving, walking or cycling"),
    };
    routing_turn().await;
    let url = format!("{}/routed-{profile}/route/v1/driving/{},{};{},{}", routing_base(), from.1, from.0, to.1, to.0);
    let r = match client(15) {
        Ok(c) => send(c.get(url)
            .query(&[("overview", "full"), ("geometries", "geojson"), ("steps", "true"), ("alternatives", "true")])).await,
        Err(e) => Err(e),
    };
    let (status, d) = match r {
        Ok(r) => (r.status().as_u16(), r.json::<Value>().await.unwrap_or(Value::Null)),
        Err(_) => (0, Value::Null),
    };
    match d["code"].as_str() {
        Some("Ok") => {
            let routes: Vec<Value> = d["routes"].as_array().map(|a| a.iter().map(route_view).collect()).unwrap_or_default();
            tracing::info!(target: "amux::map", verdict = "map_directions", mode, measured = true, n_considered = routes.len(), "directions");
            Json(json!({"ok": true, "measured": true, "n_considered": routes.len(), "mode": mode, "traffic": false,
                "attribution": "© OpenStreetMap contributors, routing by FOSSGIS", "routes": routes})).into_response()
        }
        Some("NoRoute" | "NoSegment") => refuse(StatusCode::NOT_FOUND, "No route between these points this way"),
        _ => {
            tracing::warn!(target: "amux::map", verdict = "map_directions_failed", status, mode, "the routing server gave no answer");
            refuse(StatusCode::BAD_GATEWAY, "The routing server did not answer")
        }
    }
}

/// An OSRM route with [lat, lng] points and steps a person can read.
fn route_view(r: &Value) -> Value {
    let path: Vec<Value> = r["geometry"]["coordinates"].as_array()
        .map(|a| a.iter().map(|c| json!([c[1], c[0]])).collect()).unwrap_or_default();
    let steps: Vec<Value> = r["legs"].as_array().into_iter().flatten()
        .flat_map(|l| l["steps"].as_array().cloned().unwrap_or_default())
        .map(|s| {
            let at = &s["maneuver"]["location"];
            json!({"text": step_text(&s), "distance_m": s["distance"], "duration_s": s["duration"], "at": [at[1], at[0]]})
        })
        .collect();
    json!({"summary": r["legs"][0]["summary"].as_str().unwrap_or(""), "distance_m": r["distance"],
        "duration_s": r["duration"], "path": path, "steps": steps})
}

fn step_text(s: &Value) -> String {
    let m = &s["maneuver"];
    let kind = m["type"].as_str().unwrap_or("");
    let way = m["modifier"].as_str().unwrap_or("");
    let name = s["name"].as_str().filter(|n| !n.is_empty()).or(s["ref"].as_str()).unwrap_or("");
    let onto = |verb: String| if name.is_empty() { verb } else { format!("{verb} onto {name}") };
    let on = |verb: String| if name.is_empty() { verb } else { format!("{verb} on {name}") };
    let turn = match way {
        "uturn" => "Make a U-turn".to_string(),
        "straight" | "" => "Continue straight".to_string(),
        w if w.starts_with("slight ") => format!("Turn slightly {}", &w[7..]),
        w if w.starts_with("sharp ") => format!("Turn sharply {}", &w[6..]),
        w => format!("Turn {w}"),
    };
    let side = if way.contains("left") { " left" } else if way.contains("right") { " right" } else { "" };
    match kind {
        "depart" => {
            const POINTS: [&str; 8] = ["north", "northeast", "east", "southeast", "south", "southwest", "west", "northwest"];
            let b = m["bearing_after"].as_f64().unwrap_or(0.0);
            on(format!("Head {}", POINTS[((b + 22.5) / 45.0) as usize % 8]))
        }
        "arrive" if side.is_empty() => "Arrive at your destination".into(),
        "arrive" => format!("Arrive at your destination, on the{side}"),
        "new name" | "continue" if way.is_empty() || way == "straight" => on("Continue".into()),
        "merge" => onto(format!("Merge{side}")),
        "on ramp" => onto(format!("Take the ramp{}", if side.is_empty() { String::new() } else { format!(" on the{side}") })),
        "off ramp" => onto(match s["exits"].as_str() {
            Some(x) => format!("Take exit {x}"),
            None => "Take the exit".into(),
        }),
        "fork" => onto(if side.is_empty() { "Continue at the fork".into() } else { format!("Keep{side} at the fork") }),
        "end of road" => onto(format!("At the end of the road, {}{}", turn[..1].to_lowercase(), &turn[1..])),
        "roundabout" | "rotary" => onto(match m["exit"].as_i64() {
            Some(n) => format!("At the roundabout, take exit {n}"),
            None => "Enter the roundabout".into(),
        }),
        "exit roundabout" | "exit rotary" => onto("Leave the roundabout".into()),
        _ => onto(turn),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_point_is_lat_lng_in_range() {
        assert_eq!(parse_point("40.7, -74.0"), Some((40.7, -74.0)));
        for bad in ["", "40.7", "91,0", "0,181", "a,b", "NaN,0"] {
            assert_eq!(parse_point(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_a_place_photo_can_be_asked_for_with_the_key() {
        assert!(photo_name_ok("places/ChIJ_a-1/photos/AbC_9-x"));
        for bad in ["", "places/a/photos/", "places/a/photos/b/media", "places/../photos/b", "places/a/photos/b?x=1", "places/a", "x/a/photos/b"] {
            assert!(!photo_name_ok(bad), "{bad}");
        }
    }

    #[test]
    fn a_google_place_keeps_what_the_place_page_shows_and_omits_what_is_missing() {
        let r = google_result(&json!({"id": "g1", "displayName": {"text": "Strand"}, "formattedAddress": "828 Broadway",
            "location": {"latitude": 40.733, "longitude": -73.99}, "types": ["book_store"], "rating": 4.8, "userRatingCount": 17185,
            "priceLevel": "PRICE_LEVEL_MODERATE", "currentOpeningHours": {"openNow": false}, "websiteUri": "https://strandbooks.com",
            "primaryTypeDisplayName": {"text": "Book store"}}));
        assert_eq!((r["lat"].as_str(), r["price_level"].as_i64(), r["open_now"].as_bool()), (Some("40.733"), Some(2), Some(false)));
        assert_eq!((r["type_label"].as_str(), r["website"].as_str()), (Some("Book store"), Some("https://strandbooks.com")));
        assert!(r.get("phone").is_none() && r.get("photo_name").is_none());
    }

    #[test]
    fn no_search_field_moves_the_request_to_a_dearer_tier() {
        for dear in ["review", "Summary", "delivery", "dineIn", "takeout", "serves", "goodFor", "parking", "outdoorSeating"] {
            assert!(!SEARCH_FIELDS.contains(dear), "{dear} bills as Enterprise + Atmosphere");
        }
    }

    #[test]
    fn a_route_is_lat_first_with_readable_steps() {
        let step = |m: Value, name: &str| json!({"maneuver": m, "name": name, "distance": 10.0, "duration": 5.0});
        let r = route_view(&json!({"distance": 300.0, "duration": 200.0, "geometry": {"coordinates": [[-73.99, 40.73], [-73.98, 40.74]]},
            "legs": [{"summary": "Broadway", "steps": [
                step(json!({"type": "depart", "bearing_after": 118, "location": [-73.99, 40.73]}), "Union Square"),
                step(json!({"type": "turn", "modifier": "slight left", "location": [-73.99, 40.73]}), "Broadway"),
                step(json!({"type": "end of road", "modifier": "right", "location": [-73.99, 40.73]}), ""),
                step(json!({"type": "roundabout", "exit": 2, "location": [-73.99, 40.73]}), "Elm St"),
                step(json!({"type": "arrive", "modifier": "left", "location": [-73.98, 40.74]}), "")]}]}));
        assert_eq!(r["path"][0], json!([40.73, -73.99]));
        assert_eq!(r["steps"][4]["at"], json!([40.74, -73.98]));
        let text: Vec<&str> = r["steps"].as_array().unwrap().iter().map(|s| s["text"].as_str().unwrap()).collect();
        assert_eq!(text, ["Head southeast on Union Square", "Turn slightly left onto Broadway", "At the end of the road, turn right",
            "At the roundabout, take exit 2 onto Elm St", "Arrive at your destination, on the left"]);
    }
}
