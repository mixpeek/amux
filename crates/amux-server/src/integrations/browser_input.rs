//! Mouse and keyboard input beyond a plain left click: hover, right and double
//! click, drag, key combinations, and a scroll that says what it moved.
//!
//! A combination is parsed once here, and the outbound gate asks the same
//! parser whether it writes, so a spelling the gate does not know cannot reach
//! the page. Copy, cut and paste are refused: on the owner's Mac they would use
//! the owner's own clipboard.

use std::time::Duration;

use serde_json::{json, Value};

use super::browser::{ground_js, ground_refusal, parse_ref, query_js, CdpClient};

const T: Duration = Duration::from_secs(10);
const ALT: i64 = 1;
const CTRL: i64 = 2;
const META: i64 = 4;
const SHIFT: i64 = 8;

/// A refusal the caller can act on: (HTTP status, body).
pub type Refusal = (u16, Value);

/// Named keys: (name, other spellings, windowsVirtualKeyCode, text).
const NAMED: &[(&str, &[&str], i64, &str)] = &[
    ("Enter", &["return"], 13, "\r"),
    ("Tab", &[], 9, "\t"),
    ("Escape", &["esc"], 27, ""),
    ("Backspace", &[], 8, ""),
    ("Delete", &["del"], 46, ""),
    ("ArrowDown", &["down"], 40, ""),
    ("ArrowUp", &["up"], 38, ""),
    ("ArrowLeft", &["left"], 37, ""),
    ("ArrowRight", &["right"], 39, ""),
    ("Home", &[], 36, ""),
    ("End", &[], 35, ""),
    ("PageDown", &["pgdn"], 34, ""),
    ("PageUp", &["pgup"], 33, ""),
    ("Space", &["spacebar"], 32, " "),
    ("F1", &[], 112, ""), ("F2", &[], 113, ""), ("F3", &[], 114, ""), ("F4", &[], 115, ""),
    ("F5", &[], 116, ""), ("F6", &[], 117, ""), ("F7", &[], 118, ""), ("F8", &[], 119, ""),
    ("F9", &[], 120, ""), ("F10", &[], 121, ""), ("F11", &[], 122, ""), ("F12", &[], 123, ""),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Combo {
    pub key: String,
    code: String,
    vk: i64,
    text: String,
    modifiers: i64,
}

fn modifier(name: &str) -> Option<i64> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "alt" | "option" | "opt" => ALT,
        "ctrl" | "control" => CTRL,
        "cmd" | "command" | "meta" => META,
        "shift" => SHIFT,
        // The one this machine's Chrome uses for its shortcuts.
        "mod" => if cfg!(target_os = "macos") { META } else { CTRL },
        _ => return None,
    })
}

fn key_help() -> String {
    let named: Vec<&str> = NAMED.iter().map(|(n, ..)| *n).collect();
    format!("one of {}, a single character, or a combination such as cmd+a or shift+Tab", named.join(", "))
}

/// Read `Enter`, `a`, `shift+Tab` or `cmd+shift+k`.
pub fn parse_key(spec: &str) -> Result<Combo, String> {
    let bad = || format!("unsupported key {spec:?} (supported: {})", key_help());
    let (mods, last) = if spec.chars().count() == 1 {
        ("", spec)
    } else if let Some(m) = spec.strip_suffix("++") {
        (m, "+")
    } else {
        spec.rsplit_once('+').unwrap_or(("", spec))
    };
    let mut modifiers = 0;
    for m in mods.split('+').filter(|m| !m.is_empty()) {
        modifiers |= modifier(m).ok_or_else(bad)?;
    }
    let last = if last.chars().count() == 1 { last } else { last.trim() };
    let quiet = modifiers & (ALT | CTRL | META) != 0;
    let lower = last.to_ascii_lowercase();
    if let Some((name, _, vk, text)) = NAMED.iter().find(|(n, also, ..)| n.eq_ignore_ascii_case(last) || also.contains(&lower.as_str())) {
        let key = if *name == "Space" { " " } else { name };
        return Ok(Combo { key: key.into(), code: (*name).into(), vk: *vk, modifiers, text: if quiet { String::new() } else { (*text).into() } });
    }
    let mut chars = last.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else { return Err(bad()) };
    if c.is_control() {
        return Err(bad());
    }
    if matches!(c.to_ascii_lowercase(), 'c' | 'x' | 'v') && modifiers & if cfg!(target_os = "macos") { META } else { CTRL } != 0 {
        return Err(format!("{spec:?} would use this computer's own clipboard; read text with extract or eval, and write it with input or type"));
    }
    let c = if modifiers & SHIFT != 0 { c.to_ascii_uppercase() } else { c };
    let up = c.to_ascii_uppercase();
    let (code, vk) = match up {
        'A'..='Z' => (format!("Key{up}"), up as i64),
        '0'..='9' => (format!("Digit{up}"), up as i64),
        ' ' => ("Space".into(), 32),
        '-' => ("Minus".into(), 189),
        '=' | '+' => ("Equal".into(), 187),
        ',' => ("Comma".into(), 188),
        '.' => ("Period".into(), 190),
        '/' | '?' => ("Slash".into(), 191),
        ';' => ("Semicolon".into(), 186),
        '[' => ("BracketLeft".into(), 219),
        ']' => ("BracketRight".into(), 221),
        _ => (String::new(), 0),
    };
    Ok(Combo { key: c.to_string(), code, vk, modifiers, text: if quiet { String::new() } else { c.to_string() } })
}

impl Combo {
    /// Does pressing this put a character into the page? Enter and Tab are
    /// presses, as a click is.
    pub fn writes(&self) -> bool {
        self.key.chars().count() == 1 && !self.text.is_empty()
    }

    /// What the audit keeps: never a typed character.
    pub fn audit_name(&self) -> String {
        if self.writes() {
            return "(one character)".into();
        }
        let mut out = String::new();
        for (bit, name) in [(CTRL, "ctrl+"), (ALT, "alt+"), (SHIFT, "shift+"), (META, "cmd+")] {
            if self.modifiers & bit != 0 { out.push_str(name); }
        }
        out + if self.key == " " { "Space" } else { &self.key }
    }

    /// Mac editing shortcuts come from the system, not from the key event, so
    /// Chrome needs the command named beside it.
    fn mac_command(&self) -> Option<&'static str> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let shift = self.modifiers & SHIFT != 0;
        Some(match (self.modifiers & !SHIFT, self.key.to_ascii_lowercase().as_str(), shift) {
            (META, "a", false) => "selectAll",
            (META, "z", false) => "undo",
            (META, "z", true) => "redo",
            (META, "backspace", _) => "deleteToBeginningOfLine",
            (META, "arrowleft", false) => "moveToLeftEndOfLine",
            (META, "arrowleft", true) => "moveToLeftEndOfLineAndModifySelection",
            (META, "arrowright", false) => "moveToRightEndOfLine",
            (META, "arrowright", true) => "moveToRightEndOfLineAndModifySelection",
            (META, "arrowup", false) => "moveToBeginningOfDocument",
            (META, "arrowup", true) => "moveToBeginningOfDocumentAndModifySelection",
            (META, "arrowdown", false) => "moveToEndOfDocument",
            (META, "arrowdown", true) => "moveToEndOfDocumentAndModifySelection",
            (ALT, "backspace", _) => "deleteWordBackward",
            (ALT, "arrowleft", false) => "moveWordLeft",
            (ALT, "arrowleft", true) => "moveWordLeftAndModifySelection",
            (ALT, "arrowright", false) => "moveWordRight",
            (ALT, "arrowright", true) => "moveWordRightAndModifySelection",
            _ => return None,
        })
    }
}

/// Key down, the character if there is one, key up.
pub fn key_events(k: &Combo) -> Vec<Value> {
    let ev = |t: &str| json!({ "type": t, "key": k.key, "code": k.code, "modifiers": k.modifiers,
                               "windowsVirtualKeyCode": k.vk, "nativeVirtualKeyCode": k.vk });
    let mut down = ev("rawKeyDown");
    if let Some(cmd) = k.mac_command() {
        down["commands"] = json!([cmd]);
    }
    let mut out = vec![down];
    if !k.text.is_empty() {
        out.push(json!({ "type": "char", "text": k.text, "key": k.key, "modifiers": k.modifiers }));
    }
    out.push(ev("keyUp"));
    out
}

pub async fn press(c: &mut CdpClient, k: &Combo) -> anyhow::Result<()> {
    for p in key_events(k) {
        c.call("Input.dispatchKeyEvent", p, T).await?;
    }
    Ok(())
}

/// How a click is made: which button, how many times, what is held down.
#[derive(Debug, Clone, PartialEq)]
pub struct ClickHow {
    button: &'static str,
    count: i64,
    modifiers: i64,
}

/// None when the body asks for nothing beyond a plain left click.
pub fn click_how(body: &Value) -> Result<Option<ClickHow>, String> {
    let button = match body.get("button") {
        None | Some(Value::Null) => "left",
        Some(b) => match b.as_str().unwrap_or("") { "left" => "left", "right" => "right", "middle" => "middle",
            _ => return Err(format!("button is left, right or middle, not {b}")) },
    };
    let count = match body.get("count") {
        None | Some(Value::Null) => 1,
        Some(n) => n.as_i64().filter(|n| (1..=3).contains(n)).ok_or_else(|| format!("count is 1, 2 or 3, not {n}"))?,
    };
    let mut modifiers = 0;
    let named: Vec<&str> = match body.get("modifiers") {
        None | Some(Value::Null) => vec![],
        Some(Value::String(s)) => s.split('+').collect(),
        Some(Value::Array(a)) => a.iter().map(|m| m.as_str().unwrap_or("?")).collect(),
        Some(_) => vec!["?"],
    };
    for m in named {
        modifiers |= modifier(m).ok_or_else(|| "modifiers is a list of shift, cmd, ctrl, alt".to_string())?;
    }
    let how = ClickHow { button, count, modifiers };
    Ok((how != ClickHow { button: "left", count: 1, modifiers: 0 }).then_some(how))
}

async fn mouse(c: &mut CdpClient, kind: &str, x: f64, y: f64, more: Value, events: Option<&mut Vec<Value>>) -> anyhow::Result<()> {
    let mut p = json!({ "type": kind, "x": x, "y": y, "button": "none" });
    if let (Some(p), Some(m)) = (p.as_object_mut(), more.as_object()) {
        p.extend(m.clone());
    }
    c.call_in(None, "Input.dispatchMouseEvent", p, T, events).await.map(|_| ())
}

pub async fn hover(c: &mut CdpClient, x: f64, y: f64) -> anyhow::Result<()> {
    mouse(c, "mouseMoved", x, y, json!({}), None).await
}

pub async fn click(c: &mut CdpClient, x: f64, y: f64, how: &ClickHow) -> anyhow::Result<()> {
    hover(c, x, y).await?;
    for n in 1..=how.count {
        for kind in ["mousePressed", "mouseReleased"] {
            mouse(c, kind, x, y, json!({ "button": how.button, "clickCount": n, "modifiers": how.modifiers }), None).await?;
        }
    }
    Ok(())
}

/// One end of an action, named the way a click names its element.
#[derive(Debug, Clone, PartialEq)]
enum Target {
    Element(usize),
    Selector(String),
    Point(f64, f64),
}

impl Target {
    fn read(v: &Value) -> Result<Option<Self>, String> {
        if let Some(r) = v.get("ref").and_then(Value::as_str) {
            return parse_ref(r).map(|i| Some(Self::Element(i)))
                .ok_or_else(|| format!("ref {r:?} is not an element ref; refs look like e12 and come from GET /api/browser/state"));
        }
        if let Some(s) = v.get("selector").and_then(Value::as_str) {
            return Ok(Some(Self::Selector(s.into())));
        }
        if let Some(i) = v.get("index").and_then(Value::as_u64) {
            return Ok(Some(Self::Element(i as usize)));
        }
        Ok(match (v.get("x").and_then(Value::as_f64), v.get("y").and_then(Value::as_f64)) {
            (Some(x), Some(y)) => Some(Self::Point(x, y)),
            _ => None,
        })
    }

    fn what(&self) -> String {
        match self {
            Self::Element(i) => format!("ref e{i}"),
            Self::Selector(s) => format!("selector {s:?}"),
            Self::Point(x, y) => format!("point {x},{y}"),
        }
    }

    /// JS for the element, or null for a bare point.
    fn js(&self) -> String {
        match self {
            Self::Element(i) => format!("(window.__amux_els||[])[{i}]"),
            Self::Selector(s) => query_js(s),
            Self::Point(..) => "null".into(),
        }
    }
}

/// Where a drag ends: an element, a point, or a distance from its start.
#[derive(Debug, Clone, PartialEq)]
enum DragTo {
    At(Target),
    By(f64, f64),
}

fn drag_to(body: &Value) -> Result<DragTo, String> {
    let to = body.get("to").unwrap_or(&Value::Null);
    if let Some(t) = Target::read(to)? {
        return Ok(DragTo::At(t));
    }
    let by = |k: &str| to.get(k).and_then(Value::as_f64);
    match (by("dx"), by("dy")) {
        (None, None) => Err("drag needs to: {ref, selector or x,y}, or {dx,dy} from where it starts".into()),
        (x, y) => Ok(DragTo::By(x.unwrap_or(0.0), y.unwrap_or(0.0))),
    }
}

/// The request-shape check, run before a browser is looked for.
pub fn check(action: &str, body: &Value) -> Result<(), String> {
    match action {
        "key" => parse_key(body.get("key").and_then(Value::as_str).unwrap_or("")).map(|_| ()),
        "click" => click_how(body).map(|_| ()),
        "scroll" => Target::read(body).map(|_| ()),
        "hover" | "drag" => {
            if Target::read(body)?.is_none() {
                return Err(format!("{action} needs ref (from GET /api/browser/state), selector, index, or x,y"));
            }
            if action == "drag" { drag_to(body)?; }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Find both ends in one reading, since bringing the second into view can move
/// the first.
fn points_js(els: &[String]) -> String {
    let hit = crate::integrations::browser::HIT_POINT_JS;
    format!(r#"(async function(){{
  {hit}
  var els = [{}], out = [];
  els.forEach(function(e, i){{ if (e) e.scrollIntoView({{block: i ? 'nearest' : 'center', inline: 'nearest', behavior: 'instant'}}); }});
  if (els[0] && els.length > 1) els[0].scrollIntoView({{block:'nearest', inline:'nearest', behavior:'instant'}});
  await new Promise(function(r){{ requestAnimationFrame(function(){{ r(); }}); setTimeout(r, 80); }});
  els.forEach(function(e){{
    if (!e) {{ out.push({{code:'NOELEMENT'}}); return; }}
    var r = e.getBoundingClientRect();
    if (!r.width && !r.height) {{ out.push({{code:'NOTVISIBLE'}}); return; }}
    var p = amuxPoint(e), x = p.x, y = p.y, w = (e.ownerDocument || document).defaultView;
    while (w && w !== window && w.frameElement) {{
      var f = w.frameElement.getBoundingClientRect();
      x += f.left + w.frameElement.clientLeft; y += f.top + w.frameElement.clientTop; w = w.parent;
    }}
    out.push({{code:'OK', x: x, y: y, on_screen: x >= 0 && y >= 0 && x < innerWidth && y < innerHeight}});
  }});
  return out;
}})()"#, els.join(","))
}

async fn locate(c: &mut CdpClient, body: &Value, ends: &[&Target]) -> anyhow::Result<Result<Vec<(f64, f64)>, Refusal>> {
    let obs = body.get("observation_id").and_then(Value::as_str);
    for t in ends {
        // The stale, disabled and removed checks a click by ref gets.
        if let Target::Element(i) = t {
            let g = c.eval(&ground_js(*i, obs), 20).await?;
            if let Some(refusal) = ground_refusal(&g, &t.what()) {
                return Ok(Err(refusal));
            }
        }
    }
    let raw = c.eval(&points_js(&ends.iter().map(|t| t.js()).collect::<Vec<_>>()), 20).await?;
    let mut out = Vec::new();
    for (i, t) in ends.iter().enumerate() {
        if let Target::Point(x, y) = t {
            out.push((*x, *y));
            continue;
        }
        let g = raw.get(i).cloned().unwrap_or(Value::Null);
        if let Some(refusal) = ground_refusal(&g, &t.what()) {
            return Ok(Err(refusal));
        }
        if g["on_screen"] == json!(false) {
            return Ok(Err((409, json!({ "code": "off_screen",
                "error": format!("{} is outside the visible page, so the pointer cannot reach it", t.what()),
                "hint": "for a drag, both ends must fit on the screen together: make the viewport larger with action viewport" }))));
        }
        out.push((g["x"].as_f64().unwrap_or(0.0), g["y"].as_f64().unwrap_or(0.0)));
    }
    Ok(Ok(out))
}

/// Hover, drag, or a click that is more than a plain left click.
pub async fn pointer(c: &mut CdpClient, action: &str, body: &Value) -> anyhow::Result<Result<Value, Refusal>> {
    let bad = |e: String| Ok(Err((400, json!({ "error": e }))));
    let from = match Target::read(body) {
        Ok(Some(t)) => t,
        Ok(None) => return bad(format!("{action} needs a target")),
        Err(e) => return bad(e),
    };
    let to = match (action == "drag").then(|| drag_to(body)).transpose() {
        Ok(t) => t,
        Err(e) => return bad(e),
    };
    let mut ends = vec![&from];
    if let Some(DragTo::At(t)) = &to { ends.push(t); }
    let at = match locate(c, body, &ends).await? {
        Ok(at) => at,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let (x, y) = at[0];
    let mut out = json!({ "ok": true, "dispatched": true, "method": "pointer", "at": { "x": x.round(), "y": y.round() } });
    if let Some(to) = to {
        let end = match to { DragTo::By(dx, dy) => (x + dx, y + dy), DragTo::At(_) => at[1] };
        let native = drag(c, (x, y), end).await?;
        out["to"] = json!({ "x": end.0.round(), "y": end.1.round() });
        // A page element marked draggable gets drag events; anything else
        // (a slider, a canvas, a sortable list) follows the held pointer.
        out["drag"] = json!(if native { "drag_and_drop" } else { "pointer" });
    } else if action == "hover" {
        hover(c, x, y).await?;
    } else {
        match click_how(body) {
            Ok(how) => click(c, x, y, &how.unwrap_or(ClickHow { button: "left", count: 1, modifiers: 0 })).await?,
            Err(e) => return bad(e),
        }
    }
    Ok(Ok(out))
}

async fn drag(c: &mut CdpClient, from: (f64, f64), to: (f64, f64)) -> anyhow::Result<bool> {
    let mut events = Vec::new();
    // Without this Chrome hands a draggable element to the system's own drag,
    // which nothing here could finish.
    c.call("Input.setInterceptDrags", json!({ "enabled": true }), T).await?;
    let done = drag_steps(c, from, to, &mut events).await;
    // Whatever happened, the button does not stay down.
    let up = mouse(c, "mouseReleased", to.0, to.1, json!({ "button": "left", "clickCount": 1 }), None).await;
    let off = c.call("Input.setInterceptDrags", json!({ "enabled": false }), T).await;
    let native = done?;
    up?;
    off?;
    Ok(native)
}

async fn drag_steps(c: &mut CdpClient, from: (f64, f64), to: (f64, f64), events: &mut Vec<Value>) -> anyhow::Result<bool> {
    hover(c, from.0, from.1).await?;
    mouse(c, "mousePressed", from.0, from.1, json!({ "button": "left", "clickCount": 1 }), None).await?;
    let mut data = None;
    for i in 1..=10 {
        let f = f64::from(i) / 10.0;
        let (x, y) = (from.0 + (to.0 - from.0) * f, from.1 + (to.1 - from.1) * f);
        mouse(c, "mouseMoved", x, y, json!({ "button": "left", "buttons": 1 }), Some(&mut *events)).await?;
        // The notice can follow the reply to the move, so read once more.
        c.call_in(None, "Runtime.evaluate", json!({ "expression": "new Promise(r=>setTimeout(r,20))", "awaitPromise": true }), T, Some(&mut *events)).await?;
        data = events.iter().find(|e| e["method"] == "Input.dragIntercepted").map(|e| e["params"]["data"].clone());
        if data.is_some() { break; }
    }
    let Some(data) = data else { return Ok(false) };
    for kind in ["dragEnter", "dragOver", "dragOver", "drop"] {
        c.call("Input.dispatchDragEvent", json!({ "type": kind, "x": to.0, "y": to.1, "data": data }), T).await?;
    }
    Ok(true)
}

/// Scroll the pane at the target, or the page, and say how far it moved.
fn scroll_js(target: Option<&Target>, by: Option<(f64, f64)>) -> String {
    let point = match target { Some(Target::Point(x, y)) => json!([x, y]), _ => Value::Null };
    let el = target.map_or("null".into(), Target::js);
    let named = matches!(target, Some(Target::Element(_) | Target::Selector(_)));
    let by = by.map_or(Value::Null, |(x, y)| json!([x, y]));
    format!(r#"(function(){{
  var by = {by}, point = {point}, el = {el};
  if ({named} && !el) return {{code:'NOELEMENT'}};
  if (!by) {{
    if (!el) return {{code:'OK', moved:[0, 0]}};
    el.scrollIntoView({{block:'center', inline:'center', behavior:'instant'}});
    return {{code:'OK', into_view:true}};
  }}
  function move(n, win) {{
    if (!win) {{
      var s = n.ownerDocument.defaultView.getComputedStyle(n), re = /auto|scroll|overlay/;
      if (!(by[1] && re.test(s.overflowY)) && !(by[0] && re.test(s.overflowX))) return null;
    }}
    var x = n.scrollLeft, y = n.scrollTop;
    n.scrollBy({{left: by[0], top: by[1], behavior: 'instant'}});
    var m = [Math.round(n.scrollLeft - x), Math.round(n.scrollTop - y)];
    return m[0] || m[1] ? {{code:'OK', moved: m, pane: win ? 'page' : n.tagName.toLowerCase() + (n.id ? '#' + n.id : '')}} : null;
  }}
  var page = document.scrollingElement || document.documentElement;
  var aimed = !!(el || point), at = point || [innerWidth / 2, innerHeight / 2], r;
  if (!aimed && (r = move(page, true))) return r;
  if (!el) el = document.elementFromPoint(at[0], at[1]);
  else {{ var b = el.getBoundingClientRect(); at = [b.left + b.width / 2, b.top + b.height / 2]; }}
  for (var n = el; n; ) {{
    if (n.nodeType === 9) {{
      if (n === document) break;
      if ((r = move(n.scrollingElement || n.documentElement, true))) return r;
      n = n.defaultView && n.defaultView.frameElement;
      continue;
    }}
    if (n.nodeType === 1 && n !== page && (r = move(n, false))) return r;
    n = n.parentNode || n.host;
  }}
  if (aimed && (r = move(page, true))) return r;
  return {{code:'OK', moved: [0, 0], at: at}};
}})()"#)
}

pub async fn scroll(c: &mut CdpClient, body: &Value) -> anyhow::Result<Result<Value, Refusal>> {
    let target = match Target::read(body) {
        Ok(t) => t,
        Err(e) => return Ok(Err((400, json!({ "error": e })))),
    };
    let n = |k: &str| body.get(k).and_then(Value::as_f64);
    let (dx, dy) = (n("dx"), n("dy").or_else(|| n("amount")));
    let named = matches!(target, Some(Target::Element(_) | Target::Selector(_)));
    // An element and no distance: bring it into view.
    let by = match (dx, dy) {
        (None, None) if named => None,
        (None, None) => Some((0.0, 500.0)),
        (x, y) => Some((x.unwrap_or(0.0), y.unwrap_or(0.0))),
    };
    if let (Some(t @ Target::Element(i)), Some(obs)) = (&target, body.get("observation_id").and_then(Value::as_str)) {
        let g = c.eval(&ground_js(*i, Some(obs)), 20).await?;
        if let Some(refusal) = ground_refusal(&g, &t.what()) {
            return Ok(Err(refusal));
        }
    }
    let r = c.eval(&scroll_js(target.as_ref(), by), 10).await?;
    let what = target.as_ref().map_or("the page".into(), Target::what);
    if let Some(refusal) = ground_refusal(&r, &what) {
        return Ok(Err(refusal));
    }
    let Some((dx, dy)) = by else { return Ok(Ok(json!({ "ok": true, "into_view": true }))) };
    let mut out = json!({ "ok": true, "dx": dx, "dy": dy, "moved": { "dx": r["moved"][0], "dy": r["moved"][1] }, "pane": r["pane"] });
    if let (Some(x), Some(y)) = (r["at"][0].as_f64(), r["at"][1].as_f64()) {
        // Nothing with a scrollbar moved: a map or a canvas listens to the
        // wheel itself, and so does a page inside another site's frame.
        mouse(c, "mouseWheel", x, y, json!({ "deltaX": dx, "deltaY": dy }), None).await?;
        tracing::info!(verdict = "browser_scroll_wheel", measured = true, n_considered = 1, "no pane could scroll; sent a wheel turn instead");
        out["wheel"] = json!(true);
        out["note"] = json!("nothing here could scroll further that way; a mouse wheel turn was sent in case the page handles it itself. Read the page to see.");
    }
    Ok(Ok(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_combinations_are_read() {
        for k in ["Enter", "Tab", "Escape", "Backspace", "Delete", "Home", "End", "ArrowDown", "PageUp", "F5", "a", "+", "/", "shift+Tab", "cmd+shift+k", "ctrl+Enter", "cmd++", "option+left"] {
            assert!(parse_key(k).is_ok(), "{k}");
        }
        for k in ["", "Hyper", "cmd+", "foo+a", "ab", "\n"] {
            assert!(parse_key(k).is_err(), "{k:?}");
        }
        assert_eq!(parse_key("shift+a").unwrap().text, "A");
        assert_eq!(parse_key("cmd+a").unwrap().text, "", "a shortcut types nothing");
        assert_eq!(parse_key("shift+Enter").unwrap().modifiers, SHIFT);
    }

    #[test]
    fn the_owners_clipboard_is_never_used() {
        let m = if cfg!(target_os = "macos") { ["cmd", "command", "meta", "mod"] } else { ["ctrl", "control", "Ctrl", "mod"] };
        for m in m {
            for k in ["c", "x", "v", "V", "shift+v"] {
                let spec = format!("{m}+{k}");
                assert!(parse_key(&spec).unwrap_err().contains("clipboard"), "{spec}");
            }
        }
    }

    #[test]
    fn a_character_is_a_write_and_is_not_kept() {
        let one = parse_key("q").unwrap();
        assert!(one.writes() && !one.audit_name().contains('q'));
        assert!(parse_key("space").unwrap().writes());
        let all = parse_key("cmd+a").unwrap();
        assert!(!all.writes());
        assert_eq!(all.audit_name(), "cmd+a");
        assert!(!parse_key("Enter").unwrap().writes());
    }

    #[test]
    fn a_plain_click_keeps_its_old_path() {
        assert_eq!(click_how(&json!({"x": 1, "y": 2})).unwrap(), None);
        assert_eq!(click_how(&json!({"button": "left", "count": 1})).unwrap(), None);
        let how = click_how(&json!({"button": "right", "modifiers": ["shift"]})).unwrap().unwrap();
        assert_eq!((how.button, how.count, how.modifiers), ("right", 1, SHIFT));
        for bad in [json!({"button": "back"}), json!({"count": 9}), json!({"modifiers": ["hyper"]})] {
            assert!(click_how(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_drag_needs_both_ends() {
        assert!(check("drag", &json!({"ref": "e1", "to": {"ref": "e2"}})).is_ok());
        assert!(check("drag", &json!({"x": 1, "y": 1, "to": {"dx": 40}})).is_ok());
        assert!(check("drag", &json!({"ref": "e1"})).is_err());
        assert!(check("drag", &json!({"to": {"x": 1, "y": 1}})).is_err());
        assert!(check("hover", &json!({})).is_err());
        assert!(check("hover", &json!({"ref": "nope"})).is_err());
    }
}
