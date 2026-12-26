// What the library cannot read from its own source: the migrations folder as a list, and the
// API catalog. NOTHING HERE MAY DEPEND ON THE COMMIT. This script used to stamp it, so every
// commit compiled the library, the binary and all the tests again for the same source: 131 s
// for a docs commit (2026-12-26, run 51919422309). The install receipt names the commit a
// deployed server serves (activation.rs), and a build with no receipt names it through
// AMUX_SOURCE_COMMIT, which src/main.rs alone reads.
#[path = "src/db/migration_files.rs"]
mod migration_files;

// Checkouts share one build folder, and there cargo tells one checkout's build
// script from another's only by file time: an older checkout's compiled script,
// built later, ran for a newer one and never wrote the migrations (2026-12-23).
// Naming the checkout here makes cargo compile this script again when a
// different one builds (scripts/safe-cargo.sh sets it). The file is not called
// build.rs so checkouts from before this never share its compiled copy.
const _: Option<&str> = option_env!("AMUX_CARGO_CHECKOUT");

/// Embed every timestamped migration, so adding one is adding its file
/// (src/db/migration_files.rs). A misnamed one stops the build by name.
fn migrations() {
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("server manifest directory")).join("migrations");
    println!("cargo:rerun-if-changed={}", dir.display());
    let found = migration_files::timestamped(&dir).unwrap_or_else(|e| panic!("{e}"));
    let mut out = String::from("const TIMESTAMPED: &[Migration] = &[\n");
    for (version, name, path) in &found {
        out.push_str(&format!("    Migration {{ version: {version}, name: {name:?}, sql: include_str!({:?}) }},\n", path.display().to_string()));
    }
    out.push_str("];\n");
    let to = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("timestamped_migrations.rs");
    std::fs::write(&to, out).expect("write timestamped_migrations.rs");
}

fn main() {
    api_catalog();
    migrations();
}

// The API catalog (owner, 2026-11-27: "make sure all amux capabilities/apis/
// features are discoverable via api and mcp. We should be able to point an
// agent to amux and it should be able to figure everything out"). Every API
// module already opens with a `//!` doc naming its routes, bodies and refusal
// codes; this reads those docs and which routes each module defines, so
// /api/discover and the MCP server serve the code's own words. No second copy
// to drift (A10). Output: $OUT_DIR/api_catalog.rs with MODULE_DOCS and
// ROUTE_MODULES (normalized path, module).
fn api_catalog() {
    let src_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir")).join("src");
    let api = src_dir.join("api");
    println!("cargo:rerun-if-changed={}", src_dir.display());
    let mut files = Vec::new();
    collect_rs(&src_dir, &mut files);
    files.sort();
    let mod_src = std::fs::read_to_string(api.join("mod.rs")).unwrap_or_default();
    let nests = nest_prefixes(&mod_src);
    // A module's name: relative to src/api for the API (`crm_agent`), relative
    // to src otherwise (`push`, `integrations::at_rest`).
    let name_of = |f: &std::path::Path| -> String {
        let (root, _) = if f.starts_with(&api) { (&api, ()) } else { (&src_dir, ()) };
        let rel = f.strip_prefix(root).unwrap_or(f).with_extension("");
        let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
        let m = if parts.last().map(String::as_str) == Some("mod") { parts[..parts.len() - 1].join("::") } else { parts.join("::") };
        // api/mod.rs is the router itself: name it, or its own routes are lost.
        if m.is_empty() { "api".to_string() } else { m }
    };
    let known: std::collections::BTreeMap<String, String> = files.iter().map(|f| {
        let m = name_of(f);
        (m.rsplit("::").next().unwrap_or(&m).to_string(), m)
    }).collect();
    let mut docs: Vec<(String, String)> = Vec::new();
    let mut routes: Vec<(String, String)> = Vec::new();
    for f in &files {
        let module = name_of(f);
        if module == "main" {
            continue;
        }
        let src = std::fs::read_to_string(f).unwrap_or_default();
        let doc: Vec<&str> = src.lines().take_while(|l| l.starts_with("//!")).map(|l| l.trim_start_matches("//!").strip_prefix(' ').unwrap_or(l.trim_start_matches("//!"))).collect();
        if !doc.is_empty() {
            docs.push((module.clone(), doc.join("\n")));
        }
        let base = module.rsplit("::").next().unwrap_or(&module).to_string();
        let top = module.split("::").next().unwrap_or(&module).to_string();
        for (fn_name, path, handler) in route_literals(&src) {
            let full = if path.starts_with("/api") || path.starts_with("/.well-known") || path.starts_with("/mcp") || path.starts_with("/oauth")
                || path.starts_with("/health") || path.starts_with("/llms") || path.starts_with("/pub") || path.starts_with("/f/")
                || path.starts_with("/s/") || path.starts_with("/invite") || path.starts_with("/manifest") || path.starts_with("/pages") || path.starts_with("/app-signin")
                || path.starts_with("/desktop") {
                Some(path.clone())
            } else {
                // The prefix its router function is nested under; a module nested
                // once (whose router is built in a helper such as `routes_with`)
                // takes that one prefix.
                let mine: Vec<&(String, String, String)> = nests.iter().filter(|(m, _, _)| m == &base || m == &top).collect();
                mine.iter().find(|(_, f2, _)| f2 == &fn_name).or_else(|| if mine.len() == 1 { mine.first() } else { None })
                    .map(|(_, _, pre)| if path == "/" { pre.clone() } else { format!("{pre}{path}") })
            };
            let Some(full) = full else { continue };
            // A route declared in a router file but served by another module's
            // handler (`get(sessions_legacy::task_history)`) belongs to that module.
            let owners: Vec<String> = idents_before_paths(&handler).into_iter().filter_map(|i| known.get(&i).cloned()).filter(|m| m != &module).collect();
            if owners.is_empty() {
                routes.push((norm_path(&full), module.clone()));
            } else {
                for o in owners {
                    routes.push((norm_path(&full), o));
                }
            }
        }
    }
    routes.sort();
    routes.dedup();
    let mut out = String::from("// Generated by build.rs (api_catalog). Do not edit.\n");
    out.push_str("pub static MODULE_DOCS: &[(&str, &str)] = &[\n");
    for (m, d) in &docs {
        out.push_str(&format!("    ({m:?}, {d:?}),\n"));
    }
    out.push_str("];\npub static ROUTE_MODULES: &[(&str, &str)] = &[\n");
    for (p, m) in &routes {
        out.push_str(&format!("    ({p:?}, {m:?}),\n"));
    }
    out.push_str("];\n");
    let dest = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("out dir")).join("api_catalog.rs");
    let _ = std::fs::write(dest, out);
}

/// Every identifier written just before `::` in an expression (`crm_agent::approve` gives `crm_agent`).
fn idents_before_paths(expr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(k) = expr[i..].find("::") {
        let at = i + k;
        let before: String = expr[..at].chars().rev().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect::<Vec<_>>().into_iter().rev().collect();
        if !before.is_empty() && !out.contains(&before) {
            out.push(before);
        }
        i = at + 2;
    }
    out
}

fn collect_rs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_rs(&p, out);
        } else if p.extension().and_then(|x| x.to_str()) == Some("rs") {
            out.push(p);
        }
    }
}

/// `{id}` and `{*rest}` become `{}`, and a trailing slash goes, so a route
/// written either way matches the route table's spelling.
fn norm_path(p: &str) -> String {
    let mut out = String::new();
    let mut in_param = false;
    for c in p.chars() {
        match c {
            '{' => { in_param = true; out.push_str("{}"); }
            '}' => in_param = false,
            _ if in_param => {}
            _ => out.push(c),
        }
    }
    let t = out.trim_end_matches('/');
    if t.is_empty() { "/".into() } else { t.to_string() }
}

/// (module, function, prefix) for every `.nest("/prefix", module::function()...)` in api/mod.rs.
fn nest_prefixes(src: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let b = src.as_bytes();
    let mut i = 0;
    while let Some(k) = src[i..].find(".nest(") {
        let open = i + k + 5;
        let close = match_paren(b, open);
        let expr = &src[open + 1..close.min(src.len())];
        if let Some(q1) = expr.find('"') {
            if let Some(q2) = expr[q1 + 1..].find('"') {
                let prefix = expr[q1 + 1..q1 + 1 + q2].to_string();
                let rest = &expr[q1 + 2 + q2..];
                for (m, f) in calls(rest) {
                    out.push((m, f, prefix.clone()));
                }
            }
        }
        i = open + 1;
    }
    out
}

fn match_paren(b: &[u8], open: usize) -> usize {
    let mut depth = 0i32;
    let mut j = open;
    while j < b.len() {
        match b[j] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return j;
                }
            }
            _ => {}
        }
        j += 1;
    }
    b.len()
}

/// Every `ident::ident()` call in an expression, as (module, function).
fn calls(expr: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(k) = expr[i..].find("::") {
        let at = i + k;
        let before: String = expr[..at].chars().rev().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect::<Vec<_>>().into_iter().rev().collect();
        let after: String = expr[at + 2..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        if !before.is_empty() && !after.is_empty() && expr[at + 2 + after.len()..].starts_with("()") {
            out.push((before, after));
        }
        i = at + 2;
    }
    out
}

/// (enclosing function, path, handler expression) for every `.route("path", handler)` in a source file.
fn route_literals(src: &str) -> Vec<(String, String, String)> {
    let mut fns: Vec<(usize, String)> = Vec::new();
    let mut pos = 0;
    for line in src.split_inclusive('\n') {
        let t = line.trim_start();
        let t = t.strip_prefix("pub(crate) ").or_else(|| t.strip_prefix("pub ")).unwrap_or(t);
        let t = t.strip_prefix("async ").unwrap_or(t);
        if let Some(r) = t.strip_prefix("fn ") {
            let name: String = r.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
            fns.push((pos, name));
        }
        pos += line.len();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(k) = src[i..].find(".route(") {
        let at = i + k;
        let after = src[at + 7..].trim_start();
        if let Some(rest) = after.strip_prefix('"') {
            if let Some(end) = rest.find('"') {
                let f = fns.iter().rev().find(|(p, _)| *p < at).map(|(_, n)| n.clone()).unwrap_or_default();
                let close = match_paren(src.as_bytes(), at + 6);
                let handler = src.get(at + 7..close).unwrap_or("").to_string();
                out.push((f, rest[..end].to_string(), handler));
            }
        }
        i = at + 7;
    }
    out
}
