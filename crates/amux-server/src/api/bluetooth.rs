//! /api/bluetooth: a live relay for any Bluetooth LE device (owner,
//! 2026-12-16: "It should just be a way to connect bluetooth devices and
//! stream their shit locally ... There should be no recorded session, just a
//! place to send the feed in real time.").
//!
//! The server never touches a radio. The client that holds the connection
//! (the dashboard over Web Bluetooth in Chrome or Edge, or the amux iPhone app
//! over Core Bluetooth) scans, connects, discovers the device's GATT services
//! and characteristics, and subscribes to whichever ones the person picks. It
//! posts each value as RAW BYTES with the service and characteristic UUIDs it
//! came from. [`relay`] is the one path every reading takes: it is appended to a
//! file, then the same JSON goes to the live subscribers, under one lock, so the
//! file and the stream agree on content and order.
//!
//! THE FILE (owner, 2026-12-17: "Ideally the stream just goes into a file and
//! amux reads it in real time"): `<AMUX_HOME>/bluetooth/live.jsonl`, one reading
//! per line, every device, followed with `tail -F`. It is bounded (file.rs): at
//! 16 MB it becomes `live.jsonl.1` and a new one starts. If it cannot be written
//! (a full disk) the live stream carries on and the reason is logged and shown
//! by `GET /api/bluetooth/file`. There is still no table, no history and no
//! sessions. (Migration 0201 created `bluetooth_samples` for the first,
//! recording design; nothing reads or writes it and it stays empty.)
//!
//! DECODING IS DECORATION. Any characteristic is accepted and relayed raw. For
//! a few standard ones (KNOWN_CHARACTERISTICS: heart rate, battery, the
//! thermometers, cycling and running sensors, weight, the device information
//! strings) the relayed reading also carries a `decoded` object. A known
//! characteristic whose bytes do not parse is still relayed, with
//! `decode_error` beside the raw value.
//!
//! ENDPOINTS
//!
//! - `POST /api/bluetooth/readings` (owner only):
//!   `{"source":"chrome","readings":[{"device":"<id>","device_name":"Polar H10",
//!   "service":"180d","characteristic":"2a37","hex":"0648","ts":1797400000.1,
//!   "via":"notify"}]}`. `hex` or `base64` carries the value (at most 512
//!   bytes, the GATT limit). UUIDs may be 16-bit (`2a37`, `0x2A37`), 32-bit
//!   or the full 128-bit form; they are relayed in the full lowercase form.
//!   `ts` defaults to the time the server received it. A malformed reading is
//!   refused by index with the reason; the rest of the batch is relayed. A
//!   batch with nothing valid is a 400.
//! - `GET /api/bluetooth/file`: where the file is, its size and limit, and
//!   whether the last append worked.
//! - `GET /api/bluetooth/live` (server-sent events, any local reader: the
//!   dashboard, a worker with `curl -N`, a script): first
//!   `{"type":"snapshot","readings":[...]}` (the newest value of each
//!   characteristic still in memory), then one `{"type":"reading",...}` per
//!   reading as it arrives, a `{"type":"ping"}` every 10 s, and
//!   `{"type":"gap","missed":N}` if the reader fell behind. Filters:
//!   `?device=<id>&service=<uuid>&characteristic=<uuid>` (each optional).
//! - `GET /api/bluetooth/live/latest`: the same snapshot, for a caller that
//!   cannot hold a stream. Same filters.
//! - `GET /api/bluetooth/devices`: devices that sent a reading since this
//!   server started, with the characteristics each one streamed.
//! - `GET /api/bluetooth/known`: the names of standard services and
//!   characteristics, and which ones get a `decoded` value.
//! - `GET/POST /api/bluetooth/forwards`, `DELETE /api/bluetooth/forwards/{id}`
//!   (writes owner only): push matching readings to a LOCAL http(s) URL as
//!   they arrive, one POST per reading with the reading's JSON as the body.
//!   Loopback URLs only; held in memory, so a server restart clears them.
//!
//! - `GET /api/bluetooth/system`: the devices paired with this Mac and seen by
//!   the owner's iPhone, connected or not (owner, 2026-12-17: "my iphone or mac
//!   bluetooth connections should be what my amux app showcases").
//!   `{"hosts":[{"host":"mac","name","power","measured","devices":[{"id",
//!   "name","kind","connected","battery":{"left":80,...}}]},{"host":"iphone",...}]}`.
//!   The Mac's come from macOS (`system_profiler`). iOS tells an app only what
//!   is connected now, so the phone keeps the ones it has seen and sends them.
//!   A device that can never be streamed carries `no_stream`, the reason
//!   ([`no_stream_reason`]): audio devices, and the keyboards, mice and
//!   trackpads the system keeps for itself.
//! - `POST /api/bluetooth/system` (owner only): the iPhone app's list.
//!
//! WRITES ARE OWNER-ONLY, for the reason location.rs gives: every worker runs
//! on this machine, and the loopback shortcut would otherwise let any lane
//! invent readings. Reads follow normal dashboard auth, so the owner's agents
//! can subscribe.

use super::AppState;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

mod file;

/// Make the stream's file at startup, so a reader can attach before the first reading.
pub fn init_file() {
    let path = file::path();
    if let Err(e) = file::ensure(&path) {
        tracing::warn!(target: "amux::bluetooth", error = %e, path = %path.display(), verdict = "bluetooth_file_unwritable",
            "the Bluetooth stream's file could not be made; readings go to the live stream only");
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/file", get(file_status))
        .route("/readings", post(ingest))
        .route("/live", get(live_stream))
        .route("/live/latest", get(live_latest))
        .route("/devices", get(devices))
        .route("/system", get(system_devices).post(report_system))
        .route("/known", get(known))
        .route("/forwards", get(list_forwards).post(add_forward))
        .route("/forwards/{id}", delete(remove_forward))
}

/// Largest batch one POST may carry.
const MAX_BATCH: usize = 2000;
/// The longest value a GATT attribute can hold.
const MAX_VALUE_BYTES: usize = 512;
/// Characteristics kept in the in-memory "newest value" map.
const MAX_LATEST: usize = 2000;
/// Forward targets one server holds.
const MAX_FORWARDS: usize = 50;
/// Undelivered POSTs one forward may have open before readings are dropped.
const FORWARD_MAX_IN_FLIGHT: usize = 32;

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// ---------------------------------------------------------------------------
// UUIDs
// ---------------------------------------------------------------------------

/// The Bluetooth base UUID a 16- or 32-bit id expands into.
const BASE_SUFFIX: &str = "-0000-1000-8000-00805f9b34fb";

/// A Bluetooth UUID in its full lowercase 128-bit form. Accepts `2a37`,
/// `0x2A37`, a 32-bit `0000180d`, or the full form with or without dashes.
pub(crate) fn normalize_uuid(raw: &str) -> Option<String> {
    let s = raw.trim();
    let s = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    let hex: String = s.chars().filter(|c| *c != '-').collect::<String>().to_ascii_lowercase();
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        4 => Some(format!("0000{hex}{BASE_SUFFIX}")),
        8 => Some(format!("{hex}{BASE_SUFFIX}")),
        32 => Some(format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])),
        _ => None,
    }
}

/// The 16-bit id of a UUID on the Bluetooth base, or None for a vendor UUID.
pub(crate) fn short_id(full: &str) -> Option<u16> {
    let head = full.strip_suffix(BASE_SUFFIX)?;
    let n = u32::from_str_radix(head, 16).ok()?;
    u16::try_from(n).ok()
}

// ---------------------------------------------------------------------------
// The decode table (decoration only)
// ---------------------------------------------------------------------------

type Decoder = fn(&[u8]) -> Result<Value, &'static str>;
type KnownChar = (u16, &'static str, Option<Decoder>);

/// Standard services, by 16-bit id. Names only: nothing depends on them.
pub(crate) const KNOWN_SERVICES: &[(u16, &str)] = &[
    (0x1800, "Generic Access"),
    (0x1801, "Generic Attribute"),
    (0x1809, "Health Thermometer"),
    (0x180A, "Device Information"),
    (0x180D, "Heart Rate"),
    (0x180F, "Battery"),
    (0x1814, "Running Speed and Cadence"),
    (0x1816, "Cycling Speed and Cadence"),
    (0x1818, "Cycling Power"),
    (0x181A, "Environmental Sensing"),
    (0x181D, "Weight Scale"),
    (0x1826, "Fitness Machine"),
];

/// Standard characteristics: a name, and a decoder for the ones that have one.
pub(crate) const KNOWN_CHARACTERISTICS: &[KnownChar] = &[
    (0x2A00, "Device Name", Some(dec_text)),
    (0x2A19, "Battery Level", Some(dec_battery)),
    (0x2A1C, "Temperature Measurement", Some(dec_temperature_measurement)),
    (0x2A1E, "Intermediate Temperature", Some(dec_temperature_measurement)),
    (0x2A24, "Model Number", Some(dec_text)),
    (0x2A25, "Serial Number", Some(dec_text)),
    (0x2A26, "Firmware Revision", Some(dec_text)),
    (0x2A27, "Hardware Revision", Some(dec_text)),
    (0x2A28, "Software Revision", Some(dec_text)),
    (0x2A29, "Manufacturer Name", Some(dec_text)),
    (0x2A37, "Heart Rate Measurement", Some(dec_heart_rate)),
    (0x2A38, "Body Sensor Location", None),
    (0x2A53, "RSC Measurement", Some(dec_rsc)),
    (0x2A5B, "CSC Measurement", Some(dec_csc)),
    (0x2A63, "Cycling Power Measurement", Some(dec_cycling_power)),
    (0x2A6E, "Temperature", Some(dec_env_temperature)),
    (0x2A6F, "Humidity", Some(dec_humidity)),
    (0x2A9D, "Weight Measurement", Some(dec_weight)),
];

fn service_name(full: &str) -> Option<&'static str> {
    let id = short_id(full)?;
    KNOWN_SERVICES.iter().find(|(n, _)| *n == id).map(|(_, name)| *name)
}

fn characteristic_entry(full: &str) -> Option<&'static KnownChar> {
    let id = short_id(full)?;
    KNOWN_CHARACTERISTICS.iter().find(|(n, _, _)| *n == id)
}

/// Little-endian reader that names what ran out.
struct Bytes<'a> {
    b: &'a [u8],
    o: usize,
}

impl<'a> Bytes<'a> {
    fn new(b: &'a [u8]) -> Self {
        Bytes { b, o: 0 }
    }
    fn u8(&mut self) -> Result<u8, &'static str> {
        let v = *self.b.get(self.o).ok_or("value is shorter than its format")?;
        self.o += 1;
        Ok(v)
    }
    fn u16(&mut self) -> Result<u16, &'static str> {
        Ok(u16::from(self.u8()?) | u16::from(self.u8()?) << 8)
    }
    fn u32(&mut self) -> Result<u32, &'static str> {
        Ok(u32::from(self.u16()?) | u32::from(self.u16()?) << 16)
    }
    fn left(&self) -> usize {
        self.b.len().saturating_sub(self.o)
    }
}

fn round(v: f64, places: i32) -> f64 {
    let m = 10f64.powi(places);
    (v * m).round() / m
}

fn dec_text(b: &[u8]) -> Result<Value, &'static str> {
    let s = std::str::from_utf8(b).map_err(|_| "not UTF-8 text")?;
    Ok(json!({"text": s.trim_end_matches('\0')}))
}

fn dec_battery(b: &[u8]) -> Result<Value, &'static str> {
    let pct = Bytes::new(b).u8()?;
    if pct > 100 {
        return Err("battery level above 100");
    }
    Ok(json!({"percent": pct}))
}

/// Heart Rate Measurement: flags, bpm (8 or 16 bit), optional energy expended
/// (16 bit kJ), optional RR intervals (16 bit, 1/1024 s each).
fn dec_heart_rate(b: &[u8]) -> Result<Value, &'static str> {
    let mut r = Bytes::new(b);
    let flags = r.u8()?;
    let bpm = if flags & 0x01 != 0 { r.u16()? } else { u16::from(r.u8()?) };
    let mut out = Map::new();
    out.insert("bpm".into(), json!(bpm));
    match flags & 0x06 {
        0x06 => {
            out.insert("contact".into(), json!(true));
        }
        0x04 => {
            out.insert("contact".into(), json!(false));
        }
        _ => {}
    }
    if flags & 0x08 != 0 {
        out.insert("energy_kj".into(), json!(r.u16()?));
    }
    if flags & 0x10 != 0 {
        let mut rr = Vec::new();
        while r.left() >= 2 {
            rr.push((f64::from(r.u16()?) * 1000.0 / 1024.0).round());
        }
        out.insert("rr_ms".into(), json!(rr));
    }
    Ok(Value::Object(out))
}

/// IEEE-11073 32-bit FLOAT: 24-bit signed mantissa, 8-bit signed exponent.
fn ieee11073_float(raw: u32) -> Result<f64, &'static str> {
    let mantissa = raw & 0x00FF_FFFF;
    if matches!(mantissa, 0x007F_FFFE..=0x0080_0002) {
        return Err("the sensor reported no number (NaN, NRes or infinity)");
    }
    let m = if mantissa & 0x0080_0000 != 0 { mantissa as i32 - 0x0100_0000 } else { mantissa as i32 };
    let e = (raw >> 24) as u8 as i8;
    Ok(f64::from(m) * 10f64.powi(i32::from(e)))
}

fn dec_temperature_measurement(b: &[u8]) -> Result<Value, &'static str> {
    let mut r = Bytes::new(b);
    let flags = r.u8()?;
    let v = round(ieee11073_float(r.u32()?)?, 3);
    Ok(if flags & 0x01 != 0 { json!({"fahrenheit": v}) } else { json!({"celsius": v}) })
}

fn dec_env_temperature(b: &[u8]) -> Result<Value, &'static str> {
    let raw = Bytes::new(b).u16()? as i16;
    Ok(json!({"celsius": round(f64::from(raw) * 0.01, 2)}))
}

fn dec_humidity(b: &[u8]) -> Result<Value, &'static str> {
    let raw = Bytes::new(b).u16()?;
    Ok(json!({"percent": round(f64::from(raw) * 0.01, 2)}))
}

/// CSC Measurement: flags, then cumulative wheel revolutions (32 bit) with the
/// last wheel event time (1/1024 s), then cumulative crank revolutions (16 bit)
/// with the last crank event time.
fn dec_csc(b: &[u8]) -> Result<Value, &'static str> {
    let mut r = Bytes::new(b);
    let flags = r.u8()?;
    let mut out = Map::new();
    if flags & 0x01 != 0 {
        out.insert("wheel_revolutions".into(), json!(r.u32()?));
        out.insert("last_wheel_event_s".into(), json!(round(f64::from(r.u16()?) / 1024.0, 4)));
    }
    if flags & 0x02 != 0 {
        out.insert("crank_revolutions".into(), json!(r.u16()?));
        out.insert("last_crank_event_s".into(), json!(round(f64::from(r.u16()?) / 1024.0, 4)));
    }
    Ok(Value::Object(out))
}

/// RSC Measurement: flags, speed (1/256 m/s), cadence (steps/min), optional
/// stride length (1/100 m), optional total distance (1/10 m).
fn dec_rsc(b: &[u8]) -> Result<Value, &'static str> {
    let mut r = Bytes::new(b);
    let flags = r.u8()?;
    let mut out = Map::new();
    out.insert("speed_mps".into(), json!(round(f64::from(r.u16()?) / 256.0, 3)));
    out.insert("cadence_spm".into(), json!(r.u8()?));
    if flags & 0x01 != 0 {
        out.insert("stride_m".into(), json!(round(f64::from(r.u16()?) / 100.0, 2)));
    }
    if flags & 0x02 != 0 {
        out.insert("distance_m".into(), json!(round(f64::from(r.u32()?) / 10.0, 1)));
    }
    out.insert("running".into(), json!(flags & 0x04 != 0));
    Ok(Value::Object(out))
}

fn dec_cycling_power(b: &[u8]) -> Result<Value, &'static str> {
    let mut r = Bytes::new(b);
    let _flags = r.u16()?;
    Ok(json!({"watts": r.u16()? as i16}))
}

fn dec_weight(b: &[u8]) -> Result<Value, &'static str> {
    let mut r = Bytes::new(b);
    let flags = r.u8()?;
    let raw = r.u16()?;
    if raw == 0xFFFF {
        return Err("measurement unsuccessful");
    }
    Ok(if flags & 0x01 != 0 {
        json!({"lb": round(f64::from(raw) * 0.01, 2)})
    } else {
        json!({"kg": round(f64::from(raw) * 0.005, 3)})
    })
}

// ---------------------------------------------------------------------------
// Readings
// ---------------------------------------------------------------------------

#[derive(Deserialize, Debug, Clone, Default)]
pub(crate) struct InReading {
    #[serde(default)]
    pub device: String,
    #[serde(default)]
    pub device_name: String,
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub characteristic: String,
    #[serde(default)]
    pub hex: Option<String>,
    #[serde(default)]
    pub base64: Option<String>,
    #[serde(default)]
    pub ts: Option<f64>,
    /// How the client got it: "notify", "indicate" or "read".
    #[serde(default)]
    pub via: String,
}

#[derive(Deserialize)]
struct Batch {
    #[serde(default)]
    source: String,
    #[serde(default)]
    readings: Vec<InReading>,
}

/// One validated reading, ready to relay.
#[derive(Debug, Clone)]
pub(crate) struct Relayed {
    pub device: String,
    pub service: String,
    pub characteristic: String,
    pub ts: f64,
    pub json: Value,
}

fn decode_hex(s: &str) -> Result<Vec<u8>, &'static str> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace() && *c != ':' && *c != '-').collect();
    let clean = clean.strip_prefix("0x").unwrap_or(&clean);
    if !clean.len().is_multiple_of(2) {
        return Err("hex has an odd number of digits");
    }
    (0..clean.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).map_err(|_| "hex has a character that is not 0-9 or a-f"))
        .collect()
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Validate and normalize one reading. Err is the reason, written for the
/// person or client that sent it.
pub(crate) fn prepare(r: &InReading, source: &str, received: f64) -> Result<Relayed, String> {
    let device = r.device.trim();
    if device.is_empty() || device.len() > 200 {
        return Err("device is missing or longer than 200 characters".into());
    }
    let service = normalize_uuid(&r.service)
        .ok_or_else(|| format!("service {:?} is not a Bluetooth UUID (use 180d, 0x180D or the 128-bit form)", r.service))?;
    let characteristic = normalize_uuid(&r.characteristic).ok_or_else(|| {
        format!("characteristic {:?} is not a Bluetooth UUID (use 2a37, 0x2A37 or the 128-bit form)", r.characteristic)
    })?;
    let bytes = match (&r.hex, &r.base64) {
        (Some(h), None) => decode_hex(h).map_err(String::from)?,
        (None, Some(b)) => base64::engine::general_purpose::STANDARD
            .decode(b.trim())
            .map_err(|_| "base64 is not valid base64".to_string())?,
        (Some(_), Some(_)) => return Err("send the value as hex or base64, not both".into()),
        (None, None) => return Err("value missing: send hex or base64".into()),
    };
    if bytes.len() > MAX_VALUE_BYTES {
        return Err(format!("value is {} bytes; a Bluetooth attribute holds at most {MAX_VALUE_BYTES}", bytes.len()));
    }
    let ts = match r.ts {
        None => received,
        Some(t) if t.is_finite() && t > 946_684_800.0 && t < received + 86_400.0 => t,
        Some(_) => return Err("ts is not epoch seconds between 2000 and tomorrow".into()),
    };
    let via = match r.via.as_str() {
        "" => "notify",
        v @ ("notify" | "indicate" | "read") => v,
        _ => return Err("via must be notify, indicate or read".into()),
    };
    let mut out = json!({
        "type": "reading",
        "device": device,
        "device_name": r.device_name.chars().take(200).collect::<String>(),
        "source": source,
        "service": service,
        "characteristic": characteristic,
        "hex": to_hex(&bytes),
        "base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
        "len": bytes.len(),
        "ts": ts,
        "received": received,
        "via": via,
    });
    if let Some(name) = service_name(&service) {
        out["service_name"] = json!(name);
    }
    if let Some((_, name, decoder)) = characteristic_entry(&characteristic) {
        out["characteristic_name"] = json!(name);
        if let Some(d) = decoder {
            match d(&bytes) {
                Ok(v) => out["decoded"] = v,
                Err(why) => out["decode_error"] = json!(why),
            }
        }
    }
    Ok(Relayed { device: device.to_string(), service, characteristic, ts, json: out })
}

// ---------------------------------------------------------------------------
// Relay
// ---------------------------------------------------------------------------

/// Every relayed reading, to every live subscriber.
fn live_channel() -> &'static broadcast::Sender<Arc<Relayed>> {
    static TX: OnceLock<broadcast::Sender<Arc<Relayed>>> = OnceLock::new();
    TX.get_or_init(|| broadcast::channel(4096).0)
}

type Key = (String, String, String);

/// Newest reading per (device, service, characteristic), in memory only, for
/// /live/latest, /devices and a new subscriber's first frame.
fn latest() -> &'static Mutex<HashMap<Key, Arc<Relayed>>> {
    static L: OnceLock<Mutex<HashMap<Key, Arc<Relayed>>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

/// How the appends are going, for `GET /api/bluetooth/file` and the log.
#[derive(Default, Clone)]
struct FileHealth {
    written: u64,
    failed: u64,
    /// Readings that missed the file since it last worked.
    failing: u64,
    last_error: Option<String>,
}

/// Also the lock that keeps the file and the live stream in one order.
fn file_health() -> &'static Mutex<FileHealth> {
    static H: OnceLock<Mutex<FileHealth>> = OnceLock::new();
    H.get_or_init(Default::default)
}

/// Append a batch to the file. False when it could not be written: the caller
/// streams it live all the same.
fn write_file(h: &mut FileHealth, readings: &[Relayed]) -> bool {
    if readings.is_empty() {
        return true;
    }
    let path = file::path();
    let mut lines = String::new();
    for r in readings {
        lines.push_str(&r.json.to_string());
        lines.push('\n');
    }
    let n = readings.len() as u64;
    match file::append(&path, lines.as_bytes(), file::LIMIT) {
        Ok(done) => {
            if done.repaired > 0 {
                tracing::warn!(target: "amux::bluetooth", bytes = done.repaired, verdict = "bluetooth_file_repaired",
                    "the Bluetooth file ended in an unfinished line, now blanked");
            }
            if done.rotated {
                tracing::info!(target: "amux::bluetooth", limit = file::LIMIT, verdict = "bluetooth_file_rotated",
                    "the Bluetooth file was full and a new one started");
            }
            if h.failing > 0 {
                tracing::info!(target: "amux::bluetooth", missed = h.failing, verdict = "bluetooth_file_recovered",
                    "the Bluetooth file can be written again");
            }
            h.written += n;
            h.failing = 0;
            h.last_error = None;
            true
        }
        Err(e) => {
            // The first of a run, then one line per thousand readings missed.
            if h.failing == 0 || h.failing / 1000 != (h.failing + n) / 1000 {
                tracing::warn!(target: "amux::bluetooth", error = %e, path = %path.display(), missed = h.failing + n,
                    verdict = "bluetooth_file_unwritable", "Bluetooth readings could not be written to the file; the live stream carries on");
            }
            h.failed += n;
            h.failing += n;
            h.last_error = Some(e.to_string());
            false
        }
    }
}

/// The one path a reading takes: the file, then subscribers and forwards.
/// Returns how many reached at least one open stream, and whether the file took
/// them. Blocking (a file append).
pub(crate) fn relay(readings: Vec<Relayed>) -> (usize, bool) {
    let mut health = file_health().lock().unwrap_or_else(|e| e.into_inner());
    let in_file = write_file(&mut health, &readings);
    let tx = live_channel();
    let mut streamed = 0;
    for r in readings {
        let r = Arc::new(r);
        {
            let mut last = latest().lock().unwrap_or_else(|e| e.into_inner());
            last.insert((r.device.clone(), r.service.clone(), r.characteristic.clone()), r.clone());
            if last.len() > MAX_LATEST {
                if let Some(oldest) = last.iter().min_by(|a, b| a.1.ts.total_cmp(&b.1.ts)).map(|(k, _)| k.clone()) {
                    last.remove(&oldest);
                }
            }
        }
        forward(&r);
        // Err means no subscriber is open: nobody is listening, which is fine.
        if tx.send(r).is_ok() {
            streamed += 1;
        }
    }
    (streamed, in_file)
}

#[derive(Deserialize, Default, Clone)]
pub(crate) struct Filter {
    device: Option<String>,
    service: Option<String>,
    characteristic: Option<String>,
}

/// A filter with its UUIDs normalized, so `2a37` matches the full form.
#[derive(Clone, Default)]
pub(crate) struct Match {
    device: Option<String>,
    service: Option<String>,
    characteristic: Option<String>,
}

impl Filter {
    fn compile(self) -> Result<Match, String> {
        let uuid = |v: Option<String>, what: &str| -> Result<Option<String>, String> {
            match v.filter(|s| !s.trim().is_empty()) {
                None => Ok(None),
                Some(s) => normalize_uuid(&s).map(Some).ok_or_else(|| format!("{what} {s:?} is not a Bluetooth UUID")),
            }
        };
        Ok(Match {
            device: self.device.filter(|s| !s.trim().is_empty()),
            service: uuid(self.service, "service")?,
            characteristic: uuid(self.characteristic, "characteristic")?,
        })
    }
}

impl Match {
    fn hits(&self, r: &Relayed) -> bool {
        self.device.as_ref().is_none_or(|d| *d == r.device)
            && self.service.as_ref().is_none_or(|s| *s == r.service)
            && self.characteristic.as_ref().is_none_or(|c| *c == r.characteristic)
    }
}

fn snapshot(m: &Match) -> Vec<Value> {
    let last = latest().lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<&Arc<Relayed>> = last.values().filter(|r| m.hits(r)).collect();
    v.sort_by(|a, b| b.ts.total_cmp(&a.ts));
    v.into_iter().map(|r| r.json.clone()).collect()
}

fn bad_request(why: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"ok": false, "measured": false, "n_considered": 0, "why_unmeasured": why, "error": why})),
    )
        .into_response()
}

fn owner_write_allowed(state: &AppState, headers: &HeaderMap, uri: &axum::http::Uri) -> bool {
    match &state.auth_token {
        Some(expected) => super::auth::provided_owner_token(headers, uri)
            .is_some_and(|t| super::auth::constant_time_eq(t.as_bytes(), expected.as_bytes())),
        None => !headers.contains_key("x-amux-session") && !headers.contains_key("x-amux-worker"),
    }
}

fn owner_refused(what: &str) -> Response {
    tracing::warn!(target: "amux::bluetooth", verdict = "bluetooth_write_refused", what,
        "bluetooth write refused: owner credential required");
    (
        StatusCode::FORBIDDEN,
        Json(json!({"ok": false, "error": format!("{what} only from the owner's devices (owner bearer required)")})),
    )
        .into_response()
}

async fn ingest(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Json(batch): Json<Batch>,
) -> Response {
    if !owner_write_allowed(&state, &headers, &uri) {
        return owner_refused("Bluetooth readings are sent");
    }
    let n = batch.readings.len();
    if n > MAX_BATCH {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"ok": false, "error": format!("at most {MAX_BATCH} readings per request")})),
        )
            .into_response();
    }
    let source: String = batch.source.chars().take(100).collect();
    let received = now();
    let mut ok = Vec::with_capacity(n);
    let mut rejected = Vec::new();
    for (i, r) in batch.readings.iter().enumerate() {
        match prepare(r, &source, received) {
            Ok(v) => ok.push(v),
            Err(why) => rejected.push(json!({"index": i, "characteristic": r.characteristic, "why": why})),
        }
    }
    if !rejected.is_empty() {
        tracing::warn!(target: "amux::bluetooth", verdict = "bluetooth_readings_rejected", source = %source,
            rejected = rejected.len(), first_why = %rejected[0]["why"].as_str().unwrap_or(""),
            measured = true, n_considered = n, "bluetooth: a client sent readings the relay refused");
    }
    if ok.is_empty() && n > 0 {
        let why = rejected[0]["why"].as_str().unwrap_or("invalid reading").to_string();
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": why, "relayed": 0, "rejected": rejected,
                "measured": true, "n_considered": n})),
        )
            .into_response();
    }
    let relayed = ok.len();
    let (streamed, in_file) = match tokio::task::spawn_blocking(move || relay(ok)).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(target: "amux::bluetooth", error = %e, verdict = "bluetooth_relay_failed", "a batch of Bluetooth readings was lost");
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": "the readings were not relayed"}))).into_response();
        }
    };
    Json(json!({
        "ok": true, "relayed": relayed, "streamed": streamed,
        "subscribers": live_channel().receiver_count(), "file": file::path(), "in_file": in_file,
        "rejected": rejected, "measured": true, "n_considered": n,
    }))
    .into_response()
}

/// Server-sent events: a snapshot first, then each matching reading.
async fn live_stream(Query(f): Query<Filter>) -> Response {
    let m = match f.compile() {
        Ok(m) => m,
        Err(why) => return bad_request(&why),
    };
    let rx = live_channel().subscribe();
    let first = Event::default().data(json!({"type": "snapshot", "readings": snapshot(&m)}).to_string());
    let live = futures::stream::unfold((rx, m), |(mut rx, m)| async move {
        loop {
            let ev = match rx.recv().await {
                Ok(r) if m.hits(&r) => Event::default().data(r.json.to_string()),
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!(target: "amux::bluetooth", verdict = "bluetooth_live_lagged", missed,
                        measured = true, n_considered = missed, "bluetooth live subscriber fell behind");
                    Event::default().data(json!({"type": "gap", "missed": missed}).to_string())
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            };
            return Some((Ok::<_, std::convert::Infallible>(ev), (rx, m)));
        }
    });
    let head = futures::stream::iter(std::iter::once(Ok::<_, std::convert::Infallible>(first)));
    use futures::StreamExt;
    Sse::new(head.chain(live))
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(10))
                .event(Event::default().data(json!({"type": "ping"}).to_string())),
        )
        .into_response()
}

async fn live_latest(Query(f): Query<Filter>) -> Response {
    let m = match f.compile() {
        Ok(m) => m,
        Err(why) => return bad_request(&why),
    };
    let readings = snapshot(&m);
    let newest = readings.first().and_then(|r| r["ts"].as_f64());
    Json(json!({"ok": true, "measured": true, "n_considered": readings.len(), "readings": readings,
        "subscribers": live_channel().receiver_count(), "file": file::path(),
        "age_s": newest.map(|t| (now() - t).max(0.0).round())}))
    .into_response()
}

async fn file_status() -> Response {
    let path = file::path();
    let h = file_health().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let meta = std::fs::metadata(&path);
    let size = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let previous = file::previous(&path);
    let written_at = meta.as_ref().ok().filter(|m| m.len() > 0).and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64());
    Json(json!({"ok": h.last_error.is_none(), "measured": meta.is_ok(), "n_considered": h.written + h.failed,
        "why_unmeasured": meta.as_ref().err().map(|e| e.to_string()),
        "path": path, "bytes": size(&path), "limit_bytes": file::LIMIT, "last_written": written_at,
        "previous": previous, "previous_bytes": size(&previous),
        "written": h.written, "failed": h.failed, "last_error": h.last_error,
        "follow": format!("tail -F {}", path.display()),
        "format": "one JSON reading per line, as GET /api/bluetooth/live sends it; written and failed count readings since this server started"}))
    .into_response()
}

/// Why a paired device can never stream its data to an app, in the words the
/// tab shows; None when it might. `services` is macOS's own note of how the
/// device is connected ("0x800020 < HID ACL >").
pub(crate) fn no_stream_reason(kind: &str, services: &str) -> Option<&'static str> {
    let kind = kind.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| kind.contains(w));
    if kind == "car" || has(&["head", "speaker", "audio", "hands"]) || services.contains("A2DP") || services.contains("HFP") {
        return Some("Plays sound only: Bluetooth audio gives apps no data to read.");
    }
    if has(&["keyboard", "mouse", "trackpad", "gamepad", "joystick"]) || services.contains("HID") {
        return Some("Used by the system itself, which gives apps no data from it.");
    }
    None
}

/// What macOS says, reused for this long: an open tab asks every few seconds.
const SYSTEM_CACHE: std::time::Duration = std::time::Duration::from_secs(4);
const MAX_SYSTEM_DEVICES: usize = 100;

/// `system_profiler -json SPBluetoothDataType` as the tab's device list.
fn parse_system_profiler(raw: &Value) -> Option<Value> {
    let section = raw["SPBluetoothDataType"].as_array()?.first()?;
    let mut list = Vec::new();
    for (key, connected) in [("device_connected", true), ("device_not_connected", false)] {
        for entry in section[key].as_array().into_iter().flatten() {
            for (name, p) in entry.as_object().into_iter().flatten() {
                let mut battery = Map::new();
                for (from, to) in [("Main", "level"), ("Left", "left"), ("Right", "right"), ("Case", "case")] {
                    let level = p[format!("device_batteryLevel{from}")].as_str().and_then(|s| s.trim_end_matches('%').parse::<u8>().ok());
                    if let Some(n) = level {
                        battery.insert(to.into(), json!(n));
                    }
                }
                let kind = p["device_minorType"].as_str().unwrap_or("");
                let mut d = json!({"id": p["device_address"].as_str().unwrap_or(name), "name": name,
                    "kind": kind, "connected": connected, "battery": battery});
                if let Some(why) = no_stream_reason(kind, p["device_services"].as_str().unwrap_or("")) {
                    d["no_stream"] = json!(why);
                }
                list.push(d);
            }
        }
    }
    let state = section["controller_properties"]["controller_state"].as_str().unwrap_or("");
    Some(json!({"power": state.ends_with("_on"), "devices": list}))
}

async fn mac_devices() -> Value {
    static CACHE: OnceLock<tokio::sync::Mutex<Option<(std::time::Instant, Value)>>> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Default::default).lock().await;
    if let Some((at, v)) = cache.as_ref() {
        if at.elapsed() < SYSTEM_CACHE {
            return v.clone();
        }
    }
    let read = async {
        if !cfg!(target_os = "macos") {
            return Err("this server does not run on a Mac".to_string());
        }
        // The full path: launchd gives the server no /usr/sbin.
        let run = tokio::process::Command::new("/usr/sbin/system_profiler")
            .args(["-json", "SPBluetoothDataType"]).kill_on_drop(true).output();
        let out = tokio::time::timeout(std::time::Duration::from_secs(10), run).await
            .map_err(|_| "macOS did not answer in 10 s".to_string())?.map_err(|e| e.to_string())?;
        let raw: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("macOS's answer could not be read: {e}"))?;
        parse_system_profiler(&raw).ok_or_else(|| "macOS listed no Bluetooth controller".to_string())
    };
    let v = match read.await {
        Ok(mut v) => {
            v["measured"] = json!(true);
            v
        }
        Err(why) => {
            tracing::warn!(target: "amux::bluetooth", why = %why, verdict = "bluetooth_system_unread", "the Mac's Bluetooth devices could not be listed");
            json!({"measured": false, "why_unmeasured": why, "devices": []})
        }
    };
    let mut v = v;
    v["host"] = json!("mac");
    *cache = Some((std::time::Instant::now(), v.clone()));
    v
}

fn phone_file() -> std::path::PathBuf {
    crate::config::amux_home().join("bluetooth-iphone.json")
}

async fn system_devices() -> Response {
    let mut hosts = vec![mac_devices().await];
    match std::fs::read(phone_file()) {
        Ok(b) => match serde_json::from_slice::<Value>(&b) {
            Ok(v) => hosts.push(v),
            Err(e) => tracing::warn!(target: "amux::bluetooth", error = %e, verdict = "bluetooth_phone_list_unreadable", "the iPhone's saved device list could not be read"),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(target: "amux::bluetooth", error = %e, verdict = "bluetooth_phone_list_unreadable", "the iPhone's saved device list could not be read"),
    }
    let n: usize = hosts.iter().map(|h| h["devices"].as_array().map_or(0, Vec::len)).sum();
    Json(json!({"ok": true, "measured": hosts.iter().any(|h| h["measured"] == true), "n_considered": n, "hosts": hosts})).into_response()
}

#[derive(Deserialize)]
struct SystemReport {
    #[serde(default)]
    name: String,
    devices: Vec<SystemDevice>,
}
#[derive(Deserialize)]
struct SystemDevice {
    id: String,
    name: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    connected: bool,
    /// Bluetooth LE: the app can connect to it and stream its data.
    #[serde(default)]
    le: bool,
    #[serde(default)]
    last_seen: Option<f64>,
}

async fn report_system(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Json(r): Json<SystemReport>,
) -> Response {
    if !owner_write_allowed(&state, &headers, &uri) {
        return owner_refused("The iPhone's Bluetooth devices are sent");
    }
    let cut = |s: &str| s.chars().take(120).collect::<String>();
    let devices: Vec<Value> = r.devices.iter().take(MAX_SYSTEM_DEVICES)
        .map(|d| {
            let mut v = json!({"id": cut(&d.id), "name": cut(&d.name), "kind": cut(&d.kind), "connected": d.connected, "le": d.le, "last_seen": d.last_seen});
            if let Some(why) = (!d.le).then(|| no_stream_reason(&d.kind, "")).flatten() {
                v["no_stream"] = json!(why);
            }
            v
        })
        .collect();
    let n = devices.len();
    let doc = json!({"host": "iphone", "name": cut(&r.name), "measured": true, "at": now(), "devices": devices});
    let path = phone_file();
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, doc.to_string()).and_then(|()| std::fs::rename(&tmp, &path)) {
        tracing::warn!(target: "amux::bluetooth", error = %e, verdict = "bluetooth_phone_list_unsaved", "the iPhone's device list could not be saved");
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": e.to_string()}))).into_response();
    }
    Json(json!({"ok": true, "n": n})).into_response()
}

async fn devices() -> Response {
    let last = latest().lock().unwrap_or_else(|e| e.into_inner());
    let mut by: HashMap<&str, (String, String, f64, Vec<Value>)> = HashMap::new();
    for r in last.values() {
        let e = by.entry(r.device.as_str()).or_insert_with(|| (String::new(), String::new(), 0.0, Vec::new()));
        if e.2 <= r.ts {
            e.0 = r.json["device_name"].as_str().unwrap_or("").to_string();
            e.1 = r.json["source"].as_str().unwrap_or("").to_string();
            e.2 = r.ts;
        }
        e.3.push(json!({"service": r.service, "characteristic": r.characteristic,
            "characteristic_name": r.json.get("characteristic_name"), "last_ts": r.ts}));
    }
    let mut list: Vec<Value> = by
        .into_iter()
        .map(|(id, (name, source, ts, chars))| {
            json!({"device": id, "device_name": name, "source": source, "last_ts": ts, "characteristics": chars})
        })
        .collect();
    list.sort_by(|a, b| b["last_ts"].as_f64().unwrap_or(0.0).total_cmp(&a["last_ts"].as_f64().unwrap_or(0.0)));
    Json(json!({"ok": true, "measured": true, "n_considered": last.len(), "devices": list,
        "file": file::path(), "note": "devices that sent a reading since this server started; every reading is a line in file"}))
    .into_response()
}

async fn known() -> Response {
    let full = |id: u16| format!("{id:08x}{BASE_SUFFIX}");
    let services: Map<String, Value> = KNOWN_SERVICES.iter().map(|(id, n)| (full(*id), json!(n))).collect();
    let chars: Map<String, Value> = KNOWN_CHARACTERISTICS
        .iter()
        .map(|(id, n, d)| (full(*id), json!({"name": n, "decoded": d.is_some()})))
        .collect();
    Json(json!({"ok": true, "measured": true, "n_considered": services.len() + chars.len(),
        "services": services, "characteristics": chars}))
    .into_response()
}

// ---------------------------------------------------------------------------
// Forwards: push matching readings to a local URL
// ---------------------------------------------------------------------------

struct Forward {
    id: String,
    url: String,
    filter: Match,
    created: f64,
    delivered: AtomicU64,
    failed: AtomicU64,
    dropped: AtomicU64,
    in_flight: AtomicUsize,
    last_error: Mutex<Option<String>>,
}

impl Forward {
    fn view(&self) -> Value {
        json!({
            "id": self.id, "url": self.url, "device": self.filter.device, "service": self.filter.service,
            "characteristic": self.filter.characteristic, "created": self.created,
            "delivered": self.delivered.load(Ordering::Relaxed), "failed": self.failed.load(Ordering::Relaxed),
            "dropped": self.dropped.load(Ordering::Relaxed),
            "last_error": *self.last_error.lock().unwrap_or_else(|e| e.into_inner()),
        })
    }
}

fn forwards() -> &'static Mutex<Vec<Arc<Forward>>> {
    static F: OnceLock<Mutex<Vec<Arc<Forward>>>> = OnceLock::new();
    F.get_or_init(|| Mutex::new(Vec::new()))
}

fn http() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            // A local https target is the owner's own service with its own cert.
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap_or_default()
    })
}

/// True for an http(s) URL whose host is this machine.
pub(crate) fn is_local_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://")) else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(h) = authority.strip_prefix('[') {
        h.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn forward(r: &Arc<Relayed>) {
    let targets: Vec<Arc<Forward>> = {
        let list = forwards().lock().unwrap_or_else(|e| e.into_inner());
        list.iter().filter(|f| f.filter.hits(r)).cloned().collect()
    };
    if targets.is_empty() {
        return;
    }
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    for f in targets {
        if f.in_flight.load(Ordering::Relaxed) >= FORWARD_MAX_IN_FLIGHT {
            let n = f.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n.is_multiple_of(1000) {
                tracing::warn!(target: "amux::bluetooth", verdict = "bluetooth_forward_dropped", id = %f.id,
                    url = %f.url, dropped = n, "bluetooth forward target is not keeping up; readings dropped");
            }
            continue;
        }
        f.in_flight.fetch_add(1, Ordering::Relaxed);
        let body = r.json.clone();
        rt.spawn(async move {
            let res = http().post(&f.url).json(&body).send().await;
            f.in_flight.fetch_sub(1, Ordering::Relaxed);
            let err = match res {
                Ok(resp) if resp.status().is_success() => None,
                Ok(resp) => Some(format!("HTTP {}", resp.status().as_u16())),
                Err(e) => Some(e.to_string()),
            };
            match err {
                None => {
                    f.delivered.fetch_add(1, Ordering::Relaxed);
                }
                Some(e) => {
                    let n = f.failed.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n.is_multiple_of(100) {
                        tracing::warn!(target: "amux::bluetooth", verdict = "bluetooth_forward_failed", id = %f.id,
                            url = %f.url, failed = n, error = %e, "bluetooth forward target refused a reading");
                    }
                    *f.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                }
            }
        });
    }
}

#[derive(Deserialize)]
struct NewForward {
    url: String,
    #[serde(flatten)]
    filter: Filter,
}

async fn list_forwards() -> Response {
    let list: Vec<Value> = forwards().lock().unwrap_or_else(|e| e.into_inner()).iter().map(|f| f.view()).collect();
    Json(json!({"ok": true, "measured": true, "n_considered": list.len(), "forwards": list})).into_response()
}

async fn add_forward(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Json(body): Json<NewForward>,
) -> Response {
    if !owner_write_allowed(&state, &headers, &uri) {
        return owner_refused("Bluetooth forwards are set");
    }
    let url = body.url.trim().to_string();
    if !is_local_url(&url) {
        return bad_request("url must be http(s) on this machine (localhost, 127.0.0.1 or ::1): the feed stays local");
    }
    let filter = match body.filter.compile() {
        Ok(m) => m,
        Err(why) => return bad_request(&why),
    };
    let mut list = forwards().lock().unwrap_or_else(|e| e.into_inner());
    if list.len() >= MAX_FORWARDS {
        return bad_request("too many forwards: delete one first");
    }
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let f = Arc::new(Forward {
        id: format!("BTF-{}", SEQ.fetch_add(1, Ordering::Relaxed)),
        url,
        filter,
        created: now(),
        delivered: AtomicU64::new(0),
        failed: AtomicU64::new(0),
        dropped: AtomicU64::new(0),
        in_flight: AtomicUsize::new(0),
        last_error: Mutex::new(None),
    });
    tracing::info!(target: "amux::bluetooth", verdict = "bluetooth_forward_added", id = %f.id, url = %f.url,
        "bluetooth forward added");
    let view = f.view();
    list.push(f);
    Json(json!({"ok": true, "forward": view})).into_response()
}

async fn remove_forward(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path(id): Path<String>,
) -> Response {
    if !owner_write_allowed(&state, &headers, &uri) {
        return owner_refused("Bluetooth forwards are removed");
    }
    let mut list = forwards().lock().unwrap_or_else(|e| e.into_inner());
    let before = list.len();
    list.retain(|f| f.id != id);
    if list.len() == before {
        return (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": format!("no forward {id}")}))).into_response();
    }
    Json(json!({"ok": true, "removed": id})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn reading(device: &str, service: &str, ch: &str, hex: &str) -> InReading {
        InReading {
            device: device.into(),
            service: service.into(),
            characteristic: ch.into(),
            hex: Some(hex.into()),
            ..Default::default()
        }
    }

    #[test]
    fn uuids_normalize_from_every_form() {
        let full = "00002a37-0000-1000-8000-00805f9b34fb";
        for raw in ["2a37", "0x2A37", "00002A37", full, "00002a3700001000800000805f9b34fb"] {
            assert_eq!(normalize_uuid(raw).as_deref(), Some(full), "{raw}");
        }
        assert_eq!(short_id(full), Some(0x2A37));
        let vendor = normalize_uuid("6E400003-B5A3-F393-E0A9-E50E24DCCA9E").unwrap();
        assert_eq!(vendor, "6e400003-b5a3-f393-e0a9-e50e24dcca9e");
        assert_eq!(short_id(&vendor), None);
        for bad in ["", "xyz", "2a3", "12345", "0x"] {
            assert!(normalize_uuid(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn an_unknown_characteristic_is_relayed_raw() {
        let r = reading("dev-1", "6e400001-b5a3-f393-e0a9-e50e24dcca9e", "6e400003-b5a3-f393-e0a9-e50e24dcca9e", "de ad:be-ef");
        let out = prepare(&r, "chrome", 1_800_000_000.0).expect("an unknown characteristic is accepted");
        assert_eq!(out.json["hex"], "deadbeef");
        assert_eq!(out.json["base64"], "3q2+7w==");
        assert_eq!(out.json["len"], 4);
        assert_eq!(out.json["ts"], 1_800_000_000.0, "ts defaults to the time received");
        assert!(out.json.get("decoded").is_none());
        assert!(out.json.get("characteristic_name").is_none());
        // Base64 in, same bytes out.
        let b = InReading { hex: None, base64: Some("3q2+7w==".into()), ..r };
        assert_eq!(prepare(&b, "ios", 1_800_000_000.0).unwrap().json["hex"], "deadbeef");
    }

    #[test]
    fn heart_rate_and_battery_add_decoded_values() {
        // flags 0x16: contact detected, RR present. 1024/1024 s = 1000 ms.
        let hr = prepare(&reading("strap", "180d", "2a37", "16480004"), "chrome", 1_800_000_000.0).unwrap();
        assert_eq!(hr.json["characteristic_name"], "Heart Rate Measurement");
        assert_eq!(hr.json["service_name"], "Heart Rate");
        assert_eq!(hr.json["decoded"], json!({"bpm": 72, "contact": true, "rr_ms": [1000.0]}));
        assert_eq!(hr.json["hex"], "16480004", "the raw value travels beside the decoded one");
        // 16-bit bpm.
        assert_eq!(dec_heart_rate(&[0x01, 0x2C, 0x01]).unwrap()["bpm"], 300);
        let bat = prepare(&reading("strap", "180f", "2a19", "57"), "chrome", 1_800_000_000.0).unwrap();
        assert_eq!(bat.json["decoded"], json!({"percent": 87}));
    }

    #[test]
    fn a_known_characteristic_that_does_not_parse_still_relays() {
        let out = prepare(&reading("strap", "180d", "2a37", "01"), "chrome", 1_800_000_000.0).unwrap();
        assert!(out.json.get("decoded").is_none());
        assert_eq!(out.json["decode_error"], "value is shorter than its format");
        assert_eq!(out.json["hex"], "01");
    }

    #[test]
    fn other_standard_decoders() {
        // 36.5 C as mantissa 365, exponent -1.
        assert_eq!(dec_temperature_measurement(&[0x00, 0x6D, 0x01, 0x00, 0xFF]).unwrap(), json!({"celsius": 36.5}));
        assert_eq!(dec_env_temperature(&[0x34, 0x08]).unwrap(), json!({"celsius": 21.0}));
        assert_eq!(dec_humidity(&[0x88, 0x13]).unwrap(), json!({"percent": 50.0}));
        let csc = dec_csc(&[0x03, 10, 0, 0, 0, 0x00, 0x04, 5, 0, 0x00, 0x08]).unwrap();
        assert_eq!(csc["wheel_revolutions"], 10);
        assert_eq!(csc["last_wheel_event_s"], 1.0);
        assert_eq!(csc["crank_revolutions"], 5);
        assert_eq!(csc["last_crank_event_s"], 2.0);
        let rsc = dec_rsc(&[0x04, 0x00, 0x03, 170]).unwrap();
        assert_eq!(rsc["speed_mps"], 3.0);
        assert_eq!(rsc["cadence_spm"], 170);
        assert_eq!(rsc["running"], true);
        assert_eq!(dec_cycling_power(&[0, 0, 0xFA, 0x00]).unwrap(), json!({"watts": 250}));
        assert_eq!(dec_text(b"Polar H10\0").unwrap(), json!({"text": "Polar H10"}));
    }

    #[test]
    fn malformed_readings_are_refused_with_the_reason() {
        let t = 1_800_000_000.0;
        let ok = reading("d", "180d", "2a37", "0048");
        let why = |r: InReading| prepare(&r, "chrome", t).unwrap_err();
        assert!(why(InReading { device: " ".into(), ..ok.clone() }).contains("device"));
        assert!(why(InReading { characteristic: "heart".into(), ..ok.clone() }).contains("not a Bluetooth UUID"));
        assert!(why(InReading { service: String::new(), ..ok.clone() }).contains("service"));
        assert!(why(InReading { hex: None, ..ok.clone() }).contains("value missing"));
        assert!(why(InReading { hex: Some("abc".into()), ..ok.clone() }).contains("odd number"));
        assert!(why(InReading { hex: Some("zz".into()), ..ok.clone() }).contains("not 0-9"));
        assert!(why(InReading { base64: Some("AA==".into()), ..ok.clone() }).contains("not both"));
        assert!(why(InReading { hex: Some("00".repeat(513)), ..ok.clone() }).contains("at most 512"));
        assert!(why(InReading { ts: Some(5.0), ..ok.clone() }).contains("ts"));
        assert!(why(InReading { via: "write".into(), ..ok.clone() }).contains("via"));
        // An empty value is a real (zero-length) Bluetooth value.
        assert_eq!(prepare(&InReading { hex: Some(String::new()), ..ok }, "chrome", t).unwrap().json["len"], 0);
    }

    #[test]
    fn filters_match_short_and_full_uuids() {
        let r = prepare(&reading("strap", "180d", "2a37", "0048"), "c", 1_800_000_000.0).unwrap();
        let m = Filter { characteristic: Some("0x2A37".into()), ..Default::default() }.compile().unwrap();
        assert!(m.hits(&r));
        let m = Filter { device: Some("other".into()), ..Default::default() }.compile().unwrap();
        assert!(!m.hits(&r));
        assert!(Filter { service: Some("nope".into()), ..Default::default() }.compile().is_err());
    }

    #[test]
    fn forward_targets_must_be_local() {
        assert!(is_local_url("http://127.0.0.1:9000/hook"));
        assert!(is_local_url("https://localhost/x"));
        assert!(is_local_url("http://[::1]:80/"));
        assert!(!is_local_url("https://example.com/hook"));
        assert!(!is_local_url("http://127.0.0.1@evil.com/"));
        assert!(!is_local_url("file:///etc/passwd"));
    }

    fn test_state() -> AppState {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("bt.db")).unwrap();
        crate::test_tempdirs::keep(dir);
        AppState {
            store: Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    async fn post(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[test]
    fn the_macs_paired_devices_are_read_with_state_and_battery() {
        let raw = json!({"SPBluetoothDataType": [{
            "controller_properties": {"controller_state": "attrib_on"},
            "device_connected": [{"Magic Keyboard": {"device_address": "AA:BB", "device_minorType": "Keyboard", "device_services": "0x800020 < HID ACL >", "device_batteryLevelMain": "71%"}}],
            "device_not_connected": [{"AirPods Pro": {"device_address": "CC:DD", "device_minorType": "Headphones",
                "device_batteryLevelLeft": "80%", "device_batteryLevelCase": "53%"}}, {"Speaker": {}}],
        }]});
        let v = parse_system_profiler(&raw).unwrap();
        assert_eq!(v["power"], true);
        assert_eq!(v["devices"][0], json!({"id": "AA:BB", "name": "Magic Keyboard", "kind": "Keyboard", "connected": true, "battery": {"level": 71},
            "no_stream": "Used by the system itself, which gives apps no data from it."}));
        assert_eq!(v["devices"][1]["battery"], json!({"left": 80, "case": 53}));
        assert_eq!(v["devices"][2], json!({"id": "Speaker", "name": "Speaker", "kind": "", "connected": false, "battery": {}}));
        assert!(parse_system_profiler(&json!({})).is_none());
    }

    #[test]
    fn only_devices_that_can_never_stream_say_so() {
        for kind in ["Headphones", "Headset", "Speaker", "Audio", "Car", "Handsfree"] {
            assert!(no_stream_reason(kind, "").unwrap().contains("sound"), "{kind}");
        }
        for kind in ["Keyboard", "Mouse", "Magic Trackpad", "Gamepad"] {
            assert!(no_stream_reason(kind, "").unwrap().contains("system"), "{kind}");
        }
        assert!(no_stream_reason("", "0x800020 < HID ACL >").is_some());
        for kind in ["", "Heart rate", "Cycling sensor", "Scale", "Ring", "Phone"] {
            assert_eq!(no_stream_reason(kind, ""), None, "{kind}");
        }
    }

    #[tokio::test]
    async fn the_iphones_list_is_kept_and_served_beside_the_macs() {
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::api::settings::test_env::set_home(home.path());
        let app = Router::new().nest("/api/bluetooth", routes()).with_state(test_state());
        let (status, j) = post(&app, "/api/bluetooth/system", json!({"name": "Phone", "devices": [
            {"id": "X", "name": "808S", "kind": "Heart rate", "connected": true, "le": true, "last_seen": 5.0}]})).await;
        assert_eq!((status, j["n"].as_u64()), (StatusCode::OK, Some(1)), "{j}");
        let resp = app.clone().oneshot(Request::builder().uri("/api/bluetooth/system").body(Body::empty()).unwrap()).await.unwrap();
        let b = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["hosts"][0]["host"], "mac");
        assert_eq!(v["hosts"][1]["host"], "iphone");
        assert_eq!(v["hosts"][1]["devices"][0]["name"], "808S");
    }

    /// Through the router: an unknown characteristic reaches a live
    /// subscriber, decoding rides along, a bad reading is named, the old
    /// recording routes are gone, and the database holds nothing. The file holds
    /// exactly what the stream sent, two devices included; when it cannot be
    /// written the stream carries on and the status says why.
    #[tokio::test]
    async fn readings_go_to_the_file_and_relay_live() {
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::api::settings::test_env::set_home(home.path());
        let state = test_state();
        let store = state.store.clone();
        let app = Router::new().nest("/api/bluetooth", routes()).with_state(state);
        let mut rx = live_channel().subscribe();
        let dev = format!("test-dev-{}", now());
        let (status, j) = post(&app, "/api/bluetooth/readings", json!({"source": "test", "readings": [
            {"device": dev, "device_name": "Mystery sensor", "service": "6e400001-b5a3-f393-e0a9-e50e24dcca9e",
             "characteristic": "6e400003-b5a3-f393-e0a9-e50e24dcca9e", "hex": "0102ff"},
            {"device": dev, "service": "180d", "characteristic": "2a37", "hex": "0050"},
            {"device": dev, "service": "180d", "characteristic": "2a37", "hex": "zz"},
        ]}))
        .await;
        assert_eq!(status, StatusCode::OK, "{j}");
        assert_eq!(j["relayed"], 2);
        assert_eq!(j["in_file"], true);
        assert_eq!(j["rejected"][0]["index"], 2);
        let mut got = Vec::new();
        while got.len() < 2 {
            let r = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
            if r.device == dev {
                got.push(r);
            }
        }
        assert_eq!(got[0].json["hex"], "0102ff");
        assert!(got[0].json.get("decoded").is_none());
        assert_eq!(got[1].json["decoded"]["bpm"], 80);

        // The file holds the same readings, in order, one per line.
        let other = format!("{dev}-b");
        post(&app, "/api/bluetooth/readings", json!({"readings": [
            {"device": other, "service": "180f", "characteristic": "2a19", "hex": "57"}]})).await;
        let in_file = || -> Vec<Value> {
            std::fs::read_to_string(home.path().join("bluetooth/live.jsonl")).unwrap().lines()
                .map(|l| serde_json::from_str(l).expect("every line is one whole reading"))
                .filter(|v: &Value| v["device"].as_str().unwrap().starts_with(&dev)).collect()
        };
        let lines = in_file();
        assert_eq!(lines.len(), 3);
        assert_eq!((&lines[0], &lines[1]), (&got[0].json, &got[1].json), "a line is what the live stream sent");
        assert_eq!(lines[2]["device"], json!(other));

        // The file cannot be written: the reading is still streamed live, and
        // the status carries the reason. Then it can again.
        let dir = home.path().join("bluetooth");
        std::fs::rename(&dir, home.path().join("aside")).unwrap();
        std::fs::write(&dir, "in the way").unwrap();
        let one = json!({"readings": [{"device": dev, "service": "180d", "characteristic": "2a37", "hex": "0050"}]});
        let (status, j) = post(&app, "/api/bluetooth/readings", one.clone()).await;
        assert_eq!((status, &j["in_file"], &j["relayed"]), (StatusCode::OK, &json!(false), &json!(1)), "{j}");
        loop {
            let r = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
            if r.device == dev {
                break;
            }
        }
        let status_of = |app: Router| async move {
            let r = app.oneshot(Request::builder().uri("/api/bluetooth/file").body(Body::empty()).unwrap()).await.unwrap();
            serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap()
        };
        let s = status_of(app.clone()).await;
        assert_eq!(s["ok"], false, "{s}");
        assert!(s["last_error"].is_string(), "{s}");
        std::fs::remove_file(&dir).unwrap();
        std::fs::rename(home.path().join("aside"), &dir).unwrap();
        let (_, j) = post(&app, "/api/bluetooth/readings", one).await;
        assert_eq!(j["in_file"], true, "{j}");
        assert_eq!(in_file().len(), 4);
        let s = status_of(app.clone()).await;
        assert_eq!((&s["ok"], &s["last_error"]), (&json!(true), &Value::Null), "{s}");
        assert!(s["path"].as_str().unwrap().ends_with("bluetooth/live.jsonl"), "{s}");

        // Everything malformed: a 400 that says why.
        let (status, j) = post(&app, "/api/bluetooth/readings",
            json!({"readings": [{"device": dev, "service": "180d", "characteristic": "2a37"}]})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(j["error"].as_str().unwrap().contains("value missing"), "{j}");

        // A worker cannot invent readings.
        let req = Request::builder().method("POST").uri("/api/bluetooth/readings")
            .header("content-type", "application/json").header("x-amux-session", "some-worker")
            .body(Body::from(json!({"readings": []}).to_string())).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);

        // The recording endpoints are gone.
        for path in ["/api/bluetooth/samples", "/api/bluetooth/sessions", "/api/bluetooth/export"] {
            let req = Request::builder().uri(path).body(Body::empty()).unwrap();
            assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::NOT_FOUND, "{path}");
        }

        // Nothing in the database: the old table exists (migration 0201) and is empty.
        let rows: i64 = store
            .read_async(|c| Ok(c.query_row("SELECT COUNT(*) FROM bluetooth_samples", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(rows, 0);

        // The newest value is in memory for a poller, filtered by short UUID.
        let req = Request::builder()
            .uri(format!("/api/bluetooth/live/latest?device={dev}&characteristic=2a37"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let j: Value = serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(j["readings"].as_array().unwrap().len(), 1, "{j}");
        assert_eq!(j["readings"][0]["decoded"]["bpm"], 80);
    }
}
