//! The dashboard's shipped assets must be INTACT and IN STEP — a guard for two
//! classes the standing checks provably cannot catch.
//!
//! 1. TRUNCATION. On 2026-08-11 a one-liner of the shape
//!    `open(p,'w').write(open(p).read().replace(...))` emptied `sw.js`: the
//!    write handle truncates the file before the argument is evaluated, so the
//!    read returned "" and 6123 bytes became 0 — committed and shipped. The
//!    PostToolUse hook runs `node --check`, which PASSED, because an empty
//!    program is valid JavaScript. A parse check is not a content check, and no
//!    amount of care substitutes for one that can fail (ethos rule 7).
//!
//! 2. VERSION SKEW. A browser holding the cached script only refetches when
//!    `APP_VER` (app.js) and `CACHE` (sw.js) move. Both are now DERIVED: the
//!    source carries the `__AMUX_ASSET_VER__` placeholder and the server stamps
//!    a content hash of static/ into it at serve time (amux-dashboard build.rs).
//!    The test pins that the placeholder is what the source holds; the
//!    substitution itself is pinned through the router in
//!    `dashboard_asset_version.rs`.
//!
//! These read the SAME files `static_files.rs` embeds at compile time, so a
//! green run is about the bytes that actually ship.

use std::path::PathBuf;

fn asset(name: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../amux-dashboard/static")
        .join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

/// `const NAME = '...'` / `"..."` — the two declarations this repo actually uses.
fn const_str(src: &str, name: &str) -> Option<String> {
    let i = src.find(&format!("const {name}"))?;
    let rest = &src[i..];
    let eq = rest.find('=')? + 1;
    let tail = rest[eq..].trim_start();
    let quote = tail.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let body = &tail[1..];
    let end = body.find(quote)?;
    Some(body[..end].to_string())
}

/// A repo-root file, for gates that must compare the bundle against something
/// outside the crate.
fn repo_file(rel: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

/// Quoted identifiers inside the bracketed list beginning at `at`.
fn bracket_names(src: &str, at: usize) -> Vec<String> {
    let mut depth = 0usize;
    let mut end = src.len();
    for (i, ch) in src[at..].char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    end = at + i;
                    break;
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    let mut rest = &src[at..end];
    while let Some(q) = rest.find('\'') {
        let after = &rest[q + 1..];
        let Some(e) = after.find('\'') else { break };
        let name = &after[..e];
        if !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
            && !name.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            out.push(name.to_string());
        }
        rest = &after[e + 1..];
    }
    out
}

/// Every app.js function the node suite names, from both places it names them:
/// the base list every fixture loads, and each `fixture([...])` call.
fn names_required_by(src: &str) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    for pat in ["for (const name of ", "fixture("] {
        let mut from = 0;
        while let Some(i) = src[from..].find(pat) {
            let after = from + i + pat.len();
            let open = after + src[after..].len() - src[after..].trim_start().len();
            if src[open..].starts_with('[') {
                names.extend(bracket_names(src, open));
            }
            from = after;
        }
    }
    names
}

/// Is `name` declared at the TOP LEVEL of the bundle?
///
/// All four shapes the suite resolves, because it uses two helpers and the
/// bundle uses two spellings: `code()` wants a FunctionDeclaration, which
/// espree also reports for `async function`, and `declaration()` wants a
/// VariableDeclaration. Matching only `function NAME(` reported 21 false
/// missing on a suite that passes, which would have made this guard worse than
/// none: a gate that cries wolf is one people learn to bypass.
fn declares_top_level(app: &str, name: &str) -> bool {
    ["function ", "async function ", "const ", "let ", "var "]
        .iter()
        .any(|kw| {
            let needle = format!("{kw}{name}");
            app.match_indices(&needle)
                .filter(|(i, _)| *i == 0 || app.as_bytes()[i - 1] == b'\n')
                .any(|(i, _)| {
                    // A real boundary, so `const _geoFix` does not satisfy `_geoFi`.
                    app[i + needle.len()..]
                        .chars()
                        .next()
                        .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '$')
                })
        })
}

/// AMUX-4948: a function the node suite NAMES must exist in the shipped bundle.
///
/// 8460dd8e bumped APP_VER and landed tests for `_peekPollNow`,
/// `_peekPollInFlight` and `_peekPollAgain`, none of which it implemented. The
/// suite's own `assert.ok(node, 'shipped function exists: ' + name)` is exactly
/// the right guard and it fired in exactly the wrong place: inside a fixture,
/// in a node suite that runs AFTER the SPA static gate. That gate failed first
/// and killed all four shards, so the real defect was invisible under it, and
/// main stayed red for three days across four rounds of push-and-watch, each
/// revealing a failure the previous one had masked.
///
/// This asks the same question in the fast gate, where a missing function costs
/// seconds instead of a CI round. It does not replace the node assertion, which
/// also EXECUTES the function; it only stops a bundle that cannot possibly
/// satisfy it from reaching that far.
#[test]
fn every_function_the_node_suite_names_exists_in_the_bundle() {
    let suite = repo_file("tests/dashboard-outage-recovery.mjs");
    let app = asset("app.js");
    let names = names_required_by(&suite);

    // THE EXTRACTOR MUST HAVE READ SOMETHING. A rename of `fixture(` would
    // otherwise leave this green over an empty set, which is the vacuous-guard
    // shape this very card is about (ethos rule 7).
    assert!(
        names.len() >= 40,
        "only {} name(s) extracted from the suite; the guard has stopped reading it \
         (did `fixture(` or the base list get renamed?)",
        names.len()
    );

    let missing: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| !declares_top_level(&app, n))
        .collect();
    assert!(
        missing.is_empty(),
        "tests/dashboard-outage-recovery.mjs names {} function(s) that app.js does not declare: \
         {missing:?}. The node suite would die in its own fixture on \
         `shipped function exists`, taking every assertion in that cell with it (AMUX-4948).",
        missing.len()
    );
}

#[test]
fn the_service_worker_still_contains_a_service_worker() {
    let sw = asset("sw.js");
    // The size floor is the blunt half and it is the one that would have caught
    // the incident: 0 bytes parses clean.
    assert!(
        sw.len() > 2000,
        "sw.js is {} bytes — suspiciously small; it was 0 once and `node --check` passed",
        sw.len()
    );
    // The specific half: name the handlers whose absence breaks a PWA, so a
    // partial write is caught too, not just a total one.
    for needle in [
        "addEventListener('install'",
        "addEventListener('activate'",
        "addEventListener('fetch'",
        "addEventListener('push'",
        "addEventListener('notificationclick'",
        "SHELL_URLS",
        "caches.open",
    ] {
        assert!(
            sw.contains(needle),
            "sw.js lost `{needle}` — a partial write, or a deletion nobody meant"
        );
    }
}

#[test]
fn the_app_bundle_still_contains_an_app() {
    let app = asset("app.js");
    assert!(
        app.len() > 500_000,
        "app.js is {} bytes — far below the shipped bundle",
        app.len()
    );
    let html = asset("index.html");
    assert!(
        html.len() > 50_000,
        "index.html is {} bytes — far below the shipped shell",
        html.len()
    );
    // The SPA is unusable without these, and each has been broken by a delete
    // at least once in this repo's history.
    for needle in ["function openPeek", "function closePeek", "serviceWorker"] {
        assert!(
            app.contains(needle) || html.contains(needle),
            "the SPA lost `{needle}`"
        );
    }
}

/// A WORKER BRANCH IS ISOLATION, NOT DELIVERY (AF-495).
///
/// From the 2026-09-04 Doron session. His worker was off main with nothing
/// pushed, and the owner read both facts off the screen while Doron could not:
///
///   The owner: "First off, your amux worker is in a different branch."
///   Doron: "No, I don't know. I don't know why that is."
///   The owner (later): "It says it's in a different branch. It says nothing is
///                   pushed yet."
///   Doron: "Still. No, I think I'm on main again."   (he was not)
///
/// The branch popover's verdict for that exact state was a GREEN TICK reading
/// "Isolated on worker branch". True, and it is a reassuring signal over the
/// question that mattered: whether anything on the branch had ever left. The
/// popover has no push data and should not pretend to, so the fix is to stop the
/// green line from reading as "all good" and say what isolation does NOT cover.
///
/// Pinned here because it is a CLAIM the UI makes, and this file already holds
/// context-management copy to the available provider behavior. Prose in a
/// template is exactly what rots silently.
#[test]
fn the_branch_popover_does_not_read_isolation_as_delivery() {
    let js = asset("app.js");
    assert!(
        js.contains("Isolation is not delivery."),
        "the branch popover must say what being on a worker branch does NOT mean; \
         a bare green tick over an unmeasured condition is the defect (AF-495)"
    );
    assert!(
        js.contains("nothing here reaches anyone until it is merged or pushed"),
        "and name the consequence in the reader's terms, not as jargon"
    );
    // NEGATIVE: the old copy asserted a state it had not measured. If it comes
    // back, so does the false verdict.
    assert!(
        !js.contains("Isolated on worker branch"),
        "the old verdict is back: it reads as 'all good' for a branch nothing has \
         ever left"
    );
    // CONTROL: the conflict warning is a DIFFERENT and genuinely measured signal
    // (another worker shares the branch) and must survive untouched.
    assert!(
        js.contains("Another worker shares this branch"),
        "the conflict warning is measured and must not be lost to this change"
    );
}

/// Both version declarations carry the derived-version placeholder. A hand-
/// written literal here would pin the version: the server would stamp nothing,
/// the SW cache name would stop moving on deploys, and every pair of dashboard
/// PRs would conflict on the line again.
#[test]
fn app_ver_and_the_sw_cache_version_are_derived() {
    let placeholder = amux_dashboard::ASSET_VER_PLACEHOLDER;
    let app_ver = const_str(&asset("app.js"), "APP_VER")
        .expect("app.js must declare `const APP_VER = '__AMUX_ASSET_VER__'`");
    let cache = const_str(&asset("sw.js"), "CACHE")
        .expect("sw.js must declare `const CACHE = 'amux-v__AMUX_ASSET_VER__'`");
    assert_eq!(
        app_ver, placeholder,
        "app.js APP_VER must be the placeholder the server stamps, not a hand-bumped literal"
    );
    assert_eq!(
        cache,
        format!("amux-v{placeholder}"),
        "sw.js CACHE must be `amux-v` + the placeholder, so it moves with APP_VER on every deploy"
    );
}

/// Model choices used to be copied into app.js and two index.html selects,
/// which is how current OpenAI, Claude, and Gemini releases each appeared in
/// only part of the UI. Pin the one-source shape as well as the custom-id exit.
#[test]
fn every_dashboard_model_control_uses_the_shared_open_catalog() {
    let app = asset("app.js");
    let html = asset("index.html");
    assert!(
        app.contains("/api/models"),
        "dashboard never loads the shared catalog"
    );
    assert!(
        app.contains("_fillWorkerModelSelect"),
        "worker controls bypass the catalog helper"
    );
    assert!(
        app.contains("Custom model ID"),
        "future model ids have no open-string escape hatch"
    );
    for duplicate in [
        "const claudeModels",
        "const codexModels",
        "const geminiModels",
    ] {
        assert!(
            !app.contains(duplicate),
            "duplicated provider list returned: {duplicate}"
        );
    }
    assert!(
        html.contains("settings-default-model-options"),
        "Claude default lost catalog-backed suggestions"
    );
    assert!(
        html.contains("create-model-custom"),
        "create-worker flow lost custom model ids"
    );
}

#[test]
fn idle_ready_work_names_the_queue_and_keeps_real_stalls_distinct() {
    let app = asset("app.js");
    let start = app
        .find("function _stalledChip(s)")
        .expect("frontier chip renderer must exist");
    let tail = &app[start..];
    let end = tail
        .find("function updatePeekStatus()")
        .expect("frontier chip must precede peek status");
    let chip = &tail[..end];

    for required in [
        "readyCards: d.ready",
        "queued behind",
        "_openWorkQueue(",
        "worker-queue",
        "data-queue-retry",
    ] {
        assert!(
            app.contains(required),
            "queued-WIP rendering lost `{required}`"
        );
    }
    assert!(
        chip.contains("work-queued-chip"),
        "the holding card must be a semantic control"
    );
    assert!(
        chip.contains("queued-behind-wip"),
        "healthy WIP waits need a logged verdict"
    );
    assert!(
        chip.contains("'stalled'"),
        "the no-holding control must preserve real stalled detection"
    );
    assert!(
        chip.contains("no current work explains the block"),
        "stalled must say why it is alarming"
    );
}

#[test]
fn worker_card_and_peek_share_actions_and_the_canonical_file_entry() {
    let app = asset("app.js");
    let html = asset("index.html");
    let css = asset("app.css");

    for required in [
        "function _workerActionDefinitions(s)",
        "function _renderWorkerActionMenu(s, surface)",
        "_renderWorkerActionMenu(s, 'card')",
        "_renderWorkerActionMenu(s, 'peek')",
        "data-worker-action",
        "data-peek-action=\"file-browser\"",
        "id=\"peek-focus-btn\"",
        "worker-action-menu-parity",
        "worker-file-entry",
    ] {
        assert!(
            app.contains(required),
            "shared worker-action contract lost `{required}`"
        );
    }
    let inventory_start = app
        .find("function _workerActionDefinitions(s)")
        .expect("shared worker-action inventory must exist");
    let inventory_tail = &app[inventory_start..];
    let inventory_end = inventory_tail
        .find("function _renderWorkerActionMenu")
        .expect("the shared renderer must follow its inventory");
    let inventory = &inventory_tail[..inventory_end];
    // 29 SOURCE entries since 9af1c88b: `pause` and `resume` are the two arms of
    // one ternary, so the source carries both while a worker renders exactly one
    // of them. This counts the inventory in source, not the rendered menu.
    // 30 with copy-worker-link (a /w/<worker> deep link, api/deep_links.rs).
    // 32 with start (a stopped worker) and wake (an archived one).
    // 33 with priority (the same dialog Metrics > Resources opens).
    assert_eq!(
        inventory.matches("{ key: '").count(),
        33,
        "the shared worker-action inventory has 33 source entries"
    );

    let browse_start = app
        .find("function _browseWorkerFiles(name, source)")
        .expect("canonical worker file entry must exist");
    let browse_tail = &app[browse_start..];
    let browse_end = browse_tail
        .find("function _reportWorkerActionParity")
        .expect("file entry must precede the parity diagnostic");
    let browse = &browse_tail[..browse_end];
    // Owner, 2026-12-24: the worker's files open in its own Files tab, under
    // its tab row, never by leaving the worker for the global Files page.
    assert!(
        browse.contains("_peekFilesShow(root)") && !browse.contains("openExplore("),
        "worker file entry must open the worker's Files tab"
    );
    assert!(
        !browse.contains("togglePeekSplit"),
        "worker file entry must not retain the split-pane fork"
    );
    assert!(
        html.contains("_browseWorkerFiles(peekSession,'peek-directory')"),
        "the displayed directory must use the canonical worker file entry"
    );
    assert_eq!(
        html.matches("id=\"peek-worker-menu-btn\"").count(),
        1,
        "peek header action id must be unique"
    );
    assert_eq!(
        html.matches("id=\"peek-composer-more-btn\"").count(),
        1,
        "peek composer action id must be unique"
    );
    assert_eq!(
        html.matches("id=\"peek-more-btn\"").count(),
        0,
        "ambiguous duplicate peek-more-btn returned"
    );
    assert!(
        css.contains(".peek-more-dropdown")
            && css.contains("overflow-y:auto")
            && css.contains("max-height:min(500px"),
        "the complete peek menu must remain scrollable on desktop and mobile"
    );
}

#[test]
fn board_worker_actions_group_wrapped_lines_under_their_timestamp() {
    let app = asset("app.js");
    let start = app
        .find("function _bdParseHistory(log)")
        .expect("board history parser must exist");
    let rest = &app[start..];
    let end = rest
        .find("function _bdWorkerActivity(item)")
        .expect("worker activity parser must follow history parser");
    let parser = &rest[..end];
    assert!(
        parser.contains("const grouped = []"),
        "parser no longer groups physical lines"
    );
    assert!(
        parser.contains("grouped[grouped.length - 1].body += '\\n' + body.trim()"),
        "an untimestamped continuation must append to the preceding timestamped action"
    );
    assert!(
        !parser.contains("split('\\n').filter(l => l.trim()).map(line =>"),
        "the old one-physical-line-equals-one-action parser returned"
    );
}

#[test]
fn messages_link_schedule_ids_to_the_scheduler() {
    let app = asset("app.js");
    let start = app
        .find("async function _openScheduleFromMessage(id)")
        .expect("Messages must expose schedule navigation");
    let tail = &app[start..];
    let end = tail
        .find("function _linkifyUrls")
        .expect("schedule linkifier must precede URL linkification");
    let body = &tail[..end];
    for needle in [
        "switchView('scheduler')",
        "fetchSchedules()",
        "fetchSchedulerRuns()",
        "fetchSchedulerAudit()",
        "openSchedDetail(sid)",
        "function _linkifyScheduleIds(safeHtml)",
    ] {
        assert!(body.contains(needle), "schedule navigation lost `{needle}`");
    }
    assert!(
        app.contains("_linkifyScheduleIds(_linkifyCardIds(safe))"),
        "the shared message-row renderer must link schedule ids in message text"
    );
    assert!(
        app.contains("_linkifyScheduleIds(origin.replace"),
        "scheduled-message origin is where the canonical SCHED-N token lives"
    );
}

#[test]
fn message_card_links_survive_the_capped_board_working_set() {
    let app = asset("app.js");
    let start = app
        .find("function _msgCardChip(cardId, message, linkedCard)")
        .expect("message card chip must accept authoritative card metadata");
    let tail = &app[start..];
    let end = tail
        .find("function _msgCtxPeek")
        .expect("message card chip must precede the shared message renderer");
    let body = &tail[..end];
    for needle in [
        "message.card_title",
        "message.card_status",
        "message.card_archived",
        "message.card_deleted",
        "const recorded = linkedCard ||",
        "const c = live ||",
        "<button type=\"button\" class=\"msg-card-chip\"",
    ] {
        assert!(
            body.contains(needle),
            "message card chip lost authoritative history metadata `{needle}`"
        );
    }
    assert!(
        app.contains("function _msgOpenCard(cardId")
            && app.contains("_bdAudit('message-card-nav'")
            && body.contains("_msgOpenCard("),
        "message-card controls must use the shared navigation helper and emit a durable client-debug verdict"
    );
    assert!(
        app.contains("+ _msgCardChips(e);"),
        "the shared history row must render every authoritative task relation"
    );
    assert!(
        app.contains("card_title: x.card_title, card_status: x.card_status"),
        "normalizing history rows must preserve card metadata"
    );
    assert!(
        app.contains("async function openBoardDetail(id)")
            && app.contains("await apiCall(API + '/api/board/' + encodeURIComponent(id))"),
        "clicking a message's older/terminal task must hydrate it even when the capped board list omitted it"
    );
    assert!(
        !body.contains("<span class=\"msg-card-chip\""),
        "the message-to-card relation must be a semantic keyboard-accessible control, not a click-handled span"
    );
}

#[test]
fn long_shell_runs_have_an_immediate_visible_state() {
    let app = asset("app.js");
    for needle in [
        "case 'running':",
        "Already running on the host",
        "Started on the host",
        "running: 'running'",
        "_schedRunDotClass(r)",
    ] {
        assert!(
            app.contains(needle),
            "the scheduler UI lost its in-progress/overlap rendering `{needle}`"
        );
    }
    let css = asset("app.css");
    assert!(
        css.contains(".sched-run-dot.running"),
        "a durable running row must not render as the unknown grey dot"
    );
}

#[test]
fn cross_group_default_can_initialize_before_the_main_api_constant() {
    let app = asset("app.js");
    let read_start = app
        .find("async function readCrossGroupDefault()")
        .expect("cross-group settings need an authoritative reader");
    let init_end = app[read_start..]
        .find("async function toggleYoloDefault")
        .map(|n| read_start + n)
        .expect("cross-group initialization must precede the next settings helper");
    let early_boot = &app[read_start..init_end];
    let api_decl = app
        .find("const API = ''")
        .expect("the main API transport constant must still exist");

    assert!(
        init_end < api_decl,
        "this regression guard is specifically about the early settings initializer"
    );
    assert!(
        early_boot.contains("fetch('/api/config/cross-group'"),
        "the early reader/writer must use the root-relative endpoint"
    );
    assert!(
        !early_boot.contains("fetch(API + '/api/config/cross-group'"),
        "referencing API before its declaration throws in the temporal dead zone and silently leaves the toggle off"
    );
    for needle in [
        "saved.note || 'Workers may message only workers in a shared group. Direct owner input remains permitted.'",
        "cb.disabled = d.editable === false",
        "Messaging: shared groups only",
        "s.spans_groups_source",
        "s.spans_groups_reason",
        "refused (' + esc(source) + ' deny)",
    ] {
        assert!(
            app.contains(needle),
            "cross-group UI must expose the effective source/reason instead of contradicting enforcement: `{needle}`"
        );
    }
}

#[test]
fn all_worker_backlog_drain_is_a_persistent_settings_control() {
    let app = asset("app.js");
    let html = asset("index.html");
    for needle in [
        "async function readBoardDrainDefault()",
        "async function toggleBoardDrainDefault(checked)",
        "fetch('/api/config/board-drain'",
        "initBoardDrainDefault",
    ] {
        assert!(app.contains(needle), "board-drain settings lost `{needle}`");
    }
    for needle in [
        "board-drain-default-checkbox",
        "Refill To Do from Backlog, all workers",
        "It only takes effect on workers whose",
    ] {
        assert!(html.contains(needle), "worker settings lost `{needle}`");
    }
}

#[test]
fn sse_message_invalidation_refreshes_each_visible_message_surface() {
    let app = asset("app.js");
    let start = app
        .find("if (key === 'messages')")
        .expect("SSE invalidation must recognize committed Messages writes");
    // The whole `{ ... }` block, by brace depth. A fixed 1100-char window broke
    // when e53c57d5 added the uncertain-receipt recheck inside the block and
    // pushed _loadCmdHistoryFromServer() past the cut, a red on a correct file.
    let open = start + app[start..].find('{').expect("block opens");
    let mut depth = 0usize;
    let mut end = app.len();
    for (i, ch) in app[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = open + i + 1;
                    break;
                }
            }
            _ => {}
        }
    }
    let body = &app[start..end];
    for needle in [
        "_messagesLoad(true)",
        "_peekMessagesLoad()",
        "_loadCmdHistoryFromServer()",
        "_renderCmdHistoryList()",
    ] {
        assert!(
            body.contains(needle),
            "message invalidation no longer refreshes `{needle}`"
        );
    }
}

#[test]
fn only_the_explicitly_claimed_card_is_live_without_a_synthetic_unclaimed_state() {
    let app = asset("app.js");
    let index = asset("index.html");
    let helper_start = app.find("function _runtimeBoardCardId(s)").expect(
        "dashboard must derive the live doing card from the server's measured runtime truth",
    );
    let helper_tail = &app[helper_start..];
    let helper_end = helper_tail
        .find("function _nudgeWorkersOnBoardChange()")
        .expect("live-card helper must precede board-change invalidation");
    let helper = &helper_tail[..helper_end];
    for needle in [
        "function _runtimeBoardCardId(s)",
        "truth.measured !== true",
        "truth.status !== 'linked'",
        "truth.card_id",
        "c.id === claimed",
        "c.session === name",
        "c.status === 'doing'",
        "!c.deleted && !c.archived",
    ] {
        assert!(
            helper.contains(needle),
            "live-card selection lost `{needle}`"
        );
    }

    let render_start = app
        .find("function _renderSessionCard(s)")
        .expect("session-card renderer must exist");
    let render = &app[render_start..render_start + 16_000.min(app.len() - render_start)];
    for needle in [
        "const runtimeBoard = _runtimeBoardPresentation(s);",
        "runtimeBoard.cardId",
        "const displayTaskName = s.task_name || runtimeBoard.cardId || '';",
        "_workerExecutionBadge(s, runtimeBoard)",
        "_activeTaskLink(s.name, displayTaskBoardId, displayTaskName)",
    ] {
        assert!(
            render.contains(needle),
            "session card lost live board linkage `{needle}`"
        );
    }
    // Execution badges are shared with worker details; verify the call above
    // and its implementation rather than demanding the old inline expression.
    let badge_start = app
        .find("function _workerExecutionBadge(s, runtimeBoard, opts)")
        .unwrap();
    let badge_tail = &app[badge_start..];
    let badge = &badge_tail[..badge_tail.find("function updatePeekStatus()").unwrap()];
    assert!(badge.contains("runtimeBoard.syncing") && badge.contains("_runtimeBoardSyncBadge(s)"));
    assert!(
        !render.contains("_cardDoingItem(s.name)"),
        "the worker card must not rebuild runtime truth from an independently refreshed boardItems snapshot"
    );
    assert!(
        app.contains("board-card-live-label\"><span class=\"board-live-dot\"></span>Working now"),
        "a live board card needs an explicit visible label, not only a border or tooltip"
    );
    // The rule is that a card says "Working now" only when the runtime truth
    // names THAT card. 6e34096d moved it out of an inline `_liveCard`
    // expression into a named helper, and this assertion kept demanding the old
    // spelling, so it failed on a refactor that preserved the rule exactly. A
    // check pinning a spelling is red for the wrong reason; pin the helper and
    // the identity test inside it, the way the `_workerExecutionBadge` block a
    // few lines above already does.
    let activity_start = app
        .find("function _boardActivityForCard(item)")
        .expect("the live-card decision must live in one named helper");
    let activity_tail = &app[activity_start..];
    let activity = &activity_tail[..activity_tail.find('\n').unwrap_or(0)
        + activity_tail[activity_tail.find('\n').unwrap_or(0)..]
            .find("\n}")
            .expect("helper must be a complete function")];
    assert!(
        activity.contains("id !== item.id") && activity.contains("return null"),
        "the helper must refuse any card the runtime truth does not name"
    );
    assert!(
        app.contains("const _liveNow = !!(_activity && _activity.linked)"),
        "only the explicitly claimed card may say Working now"
    );
    for needle in [
        "function _runtimeBoardSplitBadge(s)",
        "s.status !== 'unattributed'",
        "active-conflicting-claims",
        "automatically reconciles multiple live task claims",
        // `>card syncing</span>` was pinned here by 03061448 and deliberately
        // REMOVED from app.js by 9127257d ("remove false 'card syncing'
        // badges from worker cards"), which named three distinct causes of
        // the badge being wrong and left this needle behind. The test then
        // demanded a treatment the dashboard had stopped rendering on
        // purpose, so it reddened `rust` on main from 9127257d onward while
        // describing the failure as lost functionality.
        "truth.verdict",
    ] {
        assert!(
            app.contains(needle),
            "unattributed runtime lost its server-verdict treatment `{needle}`"
        );
    }
    assert!(
        !app.contains(">card syncing</span>"),
        "normal runtime attribution lag must not manufacture a card-syncing warning"
    );
    assert!(
        app.contains("verdict === 'active-conflicting-claims'")
            && app.contains("automatically reconciles multiple live task claims")
            && app.contains("status-badge waiting"),
        "competing live claims should stay internal while other unattributed idle states remain visible"
    );
    assert!(
        !app.contains(">card conflict</span>"),
        "claim reconciliation is harness work, not a human-facing status"
    );
    assert!(
        !app.contains(">runtime/board split</span>"),
        "a recoverable task-link lag must not be presented as a red runtime failure"
    );
    for needle in [
        "let _sessionsSnapshotEpoch = 0",
        "snapshotEpoch !== _sessionsSnapshotEpoch",
        "let _boardSnapshotEpoch = 0",
        "snapshotEpoch !== _boardSnapshotEpoch",
        "function _runtimeBoardPresentation(s)",
        "if (status !== 'linked' || !cardId)",
        "_runtimeBoardSyncBadge(s)",
    ] {
        assert!(
            app.contains(needle),
            "a stale poll may publish an unmeasured or stale card link without `{needle}`"
        );
    }
    for rejected in [
        "no board task claimed",
        "board-unclaimed-mount",
        "_activeWithoutClaim",
    ] {
        assert!(
            !app.contains(rejected),
            "runtime activity must not manufacture the board pseudo-state `{rejected}`"
        );
        assert!(
            !index.contains(rejected),
            "the removed pseudo-state must not retain a dead mount `{rejected}`"
        );
    }
}

#[test]
fn idle_workers_explain_blocked_and_parked_board_work() {
    let app = asset("app.js");
    let start = app
        .find("function _boardDriveCardReason(drive)")
        .expect("worker cards need a board-drive explanation helper");
    let helper = &app[start..start + 2200.min(app.len() - start)];
    for needle in [
        "all-candidates-refused",
        "(dependency root)",
        "backlog auto-drain off",
        "backlog parked on human/trigger",
        "missing next action",
    ] {
        assert!(
            helper.contains(needle),
            "board-drive explanation lost `{needle}`"
        );
    }

    let render_start = app
        .find("function _renderSessionCard(s)")
        .expect("session-card renderer must exist");
    let render = &app[render_start..render_start + 16_000.min(app.len() - render_start)];
    assert!(
        render.contains("(todo || backlog || d || review) && driveFresh"),
        "the explanation must cover every non-terminal work column, including backlog-only lanes"
    );
    assert!(
        render.contains("_boardDriveCardReason(drive)"),
        "the card must render the mechanism's explanation"
    );
}

/// The parser above must be able to FAIL, or the test above it is theatre —
/// a `const_str` that always returned None would make both sides `expect`-panic,
/// but one that silently returned the same string for everything would make the
/// comparison vacuous.
#[test]
fn the_version_parser_reads_real_values_and_rejects_junk() {
    assert_eq!(
        const_str("const APP_VER = '1.2.3';", "APP_VER").as_deref(),
        Some("1.2.3")
    );
    assert_eq!(
        const_str("const CACHE = \"amux-v1.2.3\";", "CACHE").as_deref(),
        Some("amux-v1.2.3")
    );
    // A trailing comment must not be swallowed into the value — app.js's real
    // line carries one ("// bump together with the sw.js CACHE version").
    assert_eq!(
        const_str("const APP_VER = '9.9.9';   // bump together", "APP_VER").as_deref(),
        Some("9.9.9")
    );
    assert_eq!(
        const_str("const APP_VER = 5;", "APP_VER"),
        None,
        "unquoted is not a version"
    );
    assert_eq!(const_str("nothing here", "APP_VER"), None);
}

/// 3. DUPLICATE TOP-LEVEL FUNCTION NAMES. A third class the parse check cannot
///    see, and the one that shipped a live regression on 2026-08-25.
///
/// AMUX-3715 added `function _renderArchivedSection(container)` for the board's
/// archived section. The SESSIONS view already had a `_renderArchivedSection`
/// eleven thousand lines earlier. Function declarations hoist and the LAST one
/// wins, so the board version silently replaced the sessions version — and every
/// sessions call site passes no arguments, so it hit `container.appendChild` on
/// `undefined` and threw before the loading overlay could be hidden. The main
/// dashboard view was dead. gtm-research diagnosed and fixed it (7607ee46).
///
/// WHY EVERY EXISTING CHECK WAS GREEN, and this is the part worth keeping: the
/// LANGUAGE makes one of the two shapes an error and the other legal. A
/// duplicate `let`/`const` at the same scope is a SyntaxError that `node --check`
/// catches. A duplicate `function` is valid JavaScript. So the parse check gave
/// real coverage on half the failure and none on the other half, and nothing
/// distinguished the two halves from the outside.
///
/// The author's own commit message that day said every function the new code
/// CALLED had been checked to exist — which is the one-directional version of
/// this check, and the direction that was already covered. Every name you call
/// must exist; every name you define must not already. This is the mirror.
/// Body of a top-level `function NAME(` in app.js, brace-matched.
///
/// MATCHES `async function NAME(` TOO (AF-639, 2026-09-10). This helper
/// originally matched only the bare keyword, written against
/// `_staleShellRecover` when it was synchronous. A later, independent fix
/// made that same function `async` to await a real fetch, and this helper
/// went stale silently: `.unwrap_or_else(|| panic!(...))` fires on ANY
/// missing match, so "the function was renamed" and "the function grew an
/// `async` keyword" produce an identical panic, and the message names the
/// former. Confirmed live: `src.find("\nfunction _staleShellRecover(")` is
/// `None` against the current app.js, where the declaration is
/// `async function _staleShellRecover()`. Two-fix rule: search both forms
/// rather than special-case one caller, so the next function that becomes
/// async does not repeat this.
fn fn_body(src: &str, name: &str) -> String {
    let sync_head = format!("\nfunction {name}(");
    let async_head = format!("\nasync function {name}(");
    let i = src
        .find(&sync_head)
        .or_else(|| src.find(&async_head))
        .unwrap_or_else(|| panic!("no top-level function {name} in app.js"));
    let open = src[i..].find('{').expect("function has a body") + i;
    let bytes = src.as_bytes();
    let (mut depth, mut end) = (0usize, open);
    for (k, b) in bytes.iter().enumerate().skip(open) {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    end = k;
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(end > open, "unbalanced braces reading {name}");
    src[open..=end].to_string()
}

/// AF-639. A browser the server refuses to bootstrap 401s on every request for
/// the life of the window, and `_staleShellRecover` was written for a
/// DIFFERENT cause (a service-worker-cached shell holding a rotated-away
/// token) where reloading genuinely fetches a fresh token. Firing it here
/// reloads into an identical tokenless shell, once every ten minutes, forever,
/// with nothing on screen. Measured 2026-09-09: 22.5 hours and 28,355 401s
/// from one laptop, showing a dashboard that looked fine.
#[test]
fn a_shell_the_server_withheld_the_token_from_stops_reloading_and_says_so() {
    let src = asset("app.js");

    // The client must read the server's reason. Deriving it from an empty
    // token is exactly what it cannot do: auth-disabled looks identical and
    // must stay silent.
    assert!(
        src.contains("window._AMUX_AUTH_WITHHELD"),
        "app.js never reads the server's withheld flag, so it cannot tell \
         'auth is off' from 'this browser was refused'"
    );

    let body = fn_body(&src, "_staleShellRecover");
    // THE ANCHOR MOVED AGAIN (2026-12-15, Cloudflare Access sign-in). A
    // withheld shell used to return before the recovery fetch, because nothing
    // a fresh request could bring would differ. Behind a sign-in proxy the
    // server can verify (cf_access.rs) it does differ: the fresh request is
    // signed in and gets the owner bootstrap, while an installed phone app is
    // still running its cached anonymous shell. So a withheld shell now probes
    // ONCE. What this cell protects is unchanged: no repeated 12s probes, no
    // reload storm, and a banner whenever the probe brings no credential.
    let once = body
        .find("if (_authRecoveryAttempted)")
        .expect("_staleShellRecover must probe at most once per page");
    let recovery = body
        .find("fetch('/?_fresh=auth'")
        .expect("the recovery fetch is the other arm; if it moved, re-anchor this deliberately");
    assert!(once < recovery, "the once-guard must precede the recovery fetch");
    let repeat_arm = &body[once..body[once..].find('\n').map_or(body.len(), |i| once + i)];
    assert!(
        repeat_arm.contains("_authWithheld") && repeat_arm.contains("_amuxAuthWithheldBanner")
            && repeat_arm.contains("return"),
        "a repeat call on a withheld shell must show the banner and return, not probe again: {repeat_arm}"
    );
    assert!(
        body[..recovery].find("sessionStorage").is_none(),
        "the reload rate-limiter must only be spent after the probe found a new credential"
    );
    let finally = body.find("finally").expect("the probe's failure arms converge in finally");
    assert!(
        body[finally..].contains("_authWithheld && !recovering") && body[finally..].contains("_amuxAuthWithheldBanner"),
        "every way the probe can fail on a withheld shell (no credential, same credential, \
         network error, rate limit) must leave the banner up"
    );

    // And it must leave something a human can act on, not just skip the
    // reload. A page that silently stops trying is the failure this card is
    // about (ethos rule 6: walk the escape).
    assert!(body.contains("_amuxAuthWithheldBanner"), "{body}");
    let banner = fn_body(&src, "_amuxAuthWithheldBanner");
    assert!(
        !banner.contains("?_token="),
        "the withheld-auth banner must not put the owner token in a URL"
    );
    assert!(
        banner.contains("_openConnectionSecurity(event)")
            && banner.contains("Connection &amp; security · Sign in"),
        "the banner must open the secure Connect sign-in action, not only the diagnosis"
    );
    let open = fn_body(&src, "_openConnectionSecurity");
    assert!(
        open.contains("settings-menu") && open.contains("_settingsTab('integrations')")
            && open.contains("connection-security") && open.contains("scrollIntoView"),
        "clicking the withheld-auth action must take the user to the existing Connection security sign-in panel"
    );
    assert!(
        banner.contains("min-height:44px"),
        "mobile rule: the sign-in controls are touch targets"
    );
    assert!(
        banner.contains("env(safe-area-inset-top"),
        "mobile rule: a fixed top bar must clear the iOS notch"
    );
}

#[test]
fn no_two_top_level_functions_in_app_js_share_a_name() {
    let src = asset("app.js");
    // Column-0 anchored: nested functions are indented, and this file's
    // top-level declarations are not. `const x = function` is not a
    // declaration and cannot collide by hoisting, so it is correctly excluded.
    let mut seen: std::collections::BTreeMap<String, usize> = Default::default();
    for line in src.lines() {
        let rest = match line.strip_prefix("async function ") {
            Some(r) => r,
            None => match line.strip_prefix("function ") {
                Some(r) => r,
                None => continue,
            },
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
            .collect();
        if !name.is_empty() {
            *seen.entry(name).or_insert(0) += 1;
        }
    }

    // PREMISE, asserted: the extractor found the population it is meant to
    // check. An anchor that stopped matching would make this pass over an empty
    // map forever, which is the vacuous green this whole file exists to refuse.
    assert!(
        seen.len() > 200,
        "extracted only {} top-level functions from app.js — the extractor is broken, not the \
         code. Fix it; do not delete the assert.",
        seen.len()
    );
    // And a name known to be there, so a match that silently narrowed is caught
    // as well as one that broke outright.
    assert!(
        seen.contains_key("renderBoard"),
        "extractor regressed: renderBoard not found"
    );

    let dupes: Vec<String> = seen
        .iter()
        .filter(|(_, n)| **n > 1)
        .map(|(k, n)| format!("{k} ({n}x)"))
        .collect();
    assert!(
        dupes.is_empty(),
        "two top-level functions share a name in app.js. Declarations HOIST, so the last one \
         silently replaces the earlier one and every earlier call site starts running the wrong \
         body — `node --check` cannot see this because a duplicate `function` is legal (a \
         duplicate `let` would be a SyntaxError, which is why that half was already covered). \
         Rename one: {}",
        dupes.join(", ")
    );
}

/// The old toggle wrote a preference no Rust consumer read. Do not offer a
/// control that claims to disable the provider's native context management.
#[test]
fn context_management_copy_does_not_offer_an_ineffective_toggle() {
    let html = asset("index.html");
    assert!(html.contains("Claude Code compacts context and continues the task automatically."));
    assert!(html.contains("/config menu"));
    assert!(!html.contains("auto-compact-checkbox"));
    let js = asset("app.js");
    assert!(!js.contains("auto_compact_enabled"));
}

#[test]
fn board_create_uses_the_server_field_names() {
    let app = asset("app.js");
    let start = app
        .find("async function addBoardItem(")
        .expect("addBoardItem exists");
    let tail = &app[start..];
    let end = tail.find("\n}\n").expect("addBoardItem closes") + 3;
    let body = &tail[..end];
    assert!(
        body.contains("session: worker || ''"),
        "board create must send `session`: {body}"
    );
    assert!(
        body.contains("tags: groups || []"),
        "board create must send `tags`: {body}"
    );
    assert!(
        !body.contains("worker: worker || ''") && !body.contains("groups: groups || []"),
        "`worker`/`groups` are UI names, not POST /api/board fields; the server reports them ignored"
    );
}

#[test]
fn board_detail_hydration_refreshes_authoritative_state_and_relations() {
    let app = asset("app.js");
    let start = app
        .find("async function _bdHydrate(")
        .expect("_bdHydrate exists");
    let tail = &app[start..];
    // END AT THIS FUNCTION'S OWN TOP-LEVEL CLOSE, not at the next function's
    // declaration. This used to look for "\n}\n\nfunction openBoardDetail", so it
    // pinned _bdHydrate's extent to the literal TEXT of an unrelated neighbour.
    // c6fd9832 ("fix(ui): open terminal tasks from message history") made
    // openBoardDetail `async`, and main went red with "_bdHydrate closes" — a
    // correct production change failing a test about a function it did not touch.
    // Nothing in _bdHydrate had changed, and the assertions below all still held.
    //
    // A check pinned to the wrong layer is exactly as green as one pinned to the
    // right layer, until it is not (ethos rule 7). "\n}\n" is the function's own
    // terminator: inner braces are indented, so a `}` at column 0 ends it whatever
    // follows.
    let end = tail.find("\n}\n").expect("_bdHydrate closes");
    let body = &tail[..end];
    assert!(
        !body.contains("function openBoardDetail"),
        "the extent ran past _bdHydrate into its neighbour — the anchor is wrong again"
    );
    for needle in [
        "boardDetailStatus = full.status",
        "_populateSessionSelect('bd-session', full.session",
        "_bdRenderMeta(merged)",
        "previewTab.classList.contains('active')",
        "renderMarkdown(d.value)",
        "full.due_time",
        "full.tags",
    ] {
        assert!(
            body.contains(needle),
            "hydration still leaves `{needle}` stale"
        );
    }
}

#[test]
fn board_detail_leads_with_actionable_task_context() {
    let html = asset("index.html");
    let meta = html.find("id=\"bd-meta\"").expect("task context container");
    let tabs = html
        .find("class=\"board-detail-tabs\"")
        .expect("detail tabs");
    let edit = html
        .find("id=\"bd-edit-fields\"")
        .expect("edit-only fields");
    assert!(
        tabs < meta && meta < edit,
        "Details must lead with source, epic, gates and assets before edit-only controls"
    );
    assert!(html.contains(">Details</button>"));
    assert!(html.contains(">Worker actions<span id=\"bd-hist-n\""));
    assert!(html.contains("id=\"bd-edit-fields\" style=\"display:none;\""));
    assert!(html.contains("id=\"bd-edit-footer\"") && html.contains("id=\"bd-delete\""));
    assert!(
        !html.contains("id=\"bd-tab-lineage\""),
        "database lineage is not the task card's primary content"
    );

    let app = asset("app.js");
    assert!(
        !app.contains("_bdRenderLineage") && !app.contains("_bdLineageHtml"),
        "the retired Lineage tab must not leave a hidden renderer or network path"
    );
    assert!(
        app.contains("maybeTab === 'lineage' ? 'preview'"),
        "old Lineage deep links must still resolve to the card's Details view"
    );
    for needle in [
        "item.gate_requirements",
        "item.asset_links",
        "a.resolved_ref",
        "_bdArtifactHref(",
        "window.location.origin",
        "Retired artifacts (",
        "const retiredArtifacts =",
        "const explicitPath =",
        "const serverResolvedPath =",
        "<button type=\"button\" class=\"file-link board-artifact-file\"",
        "targetPath = target.replace(/#.*$/",
        "Produced assets (",
        "Source message",
        "Worker request",
        "Terminal callback",
        "item.requested_by",
        "_bdOpenMessage(",
        "_bdWorkerActivity(",
        "Worker actions",
    ] {
        assert!(app.contains(needle), "card detail omitted `{needle}`");
    }
    let summary = app.find("const summary = [").expect("work summary");
    let assets = app[summary..]
        .find("const artifacts = []")
        .expect("asset section")
        + summary;
    assert!(
        !app[summary..assets].contains("['Evidence', item.evidence]"),
        "raw shell evidence must not dominate the default card"
    );
}

#[test]
fn group_suggestions_are_autocomplete_not_an_unprompted_wall() {
    let app = asset("app.js");
    let start = app
        .find("function _beTagInputUpdate(prefix)")
        .expect("tag autocomplete exists");
    let body = &app[start..start + 900.min(app.len() - start)];
    let empty = body
        .find("if (!q) { el.innerHTML = ''; return; }")
        .expect("empty-query guard");
    let suggest = body
        .find("_tagSuggestions(prefix, q)")
        .expect("typed suggestions remain");
    assert!(
        empty < suggest,
        "the empty query must stop before fleet groups are suggested"
    );
}

#[test]
fn worker_cards_do_not_call_parked_work_active() {
    let app = asset("app.js");
    let start = app
        .find("const byStatus = _cardBoardStatusCounts(s.name)")
        .expect("worker card status breakdown exists");
    let body = &app[start..start + 1800.min(app.len() - start)];
    for label in ["backlog", "needs you", "review", "done"] {
        assert!(body.contains(label), "worker card omitted `{label}` count");
    }
    assert!(
        !body.contains("${active}</span> active"),
        "parked and done cards must not be collapsed into a misleading active count"
    );
}

#[test]
fn worker_configurations_are_editable_from_backlog_through_terminal_states() {
    let html = asset("index.html");
    assert!(
        html.contains("<span class=\"tab-lbl\">Configurations</span>"),
        "the worker surface must be named for what a user can do there"
    );

    let app = asset("app.js");
    // a4371f28 ("Hide unused harness configuration for raw workers"): an
    // ISOLATED worker takes no harness automation, so its Configurations show
    // only env and skin. Every other worker still sees every capability the
    // server returns.
    assert!(
        app.contains("const _visCaps = _visibleScopeCapabilities(lvl, sessions.find(s => s.name === w)?.isolated, d.capabilities);"),
        "worker Configurations must filter capabilities through the one shared predicate"
    );
    let vis = app
        .find("function _visibleScopeCapabilities(level, isolated, capabilities)")
        .map(|i| &app[i..i + 300.min(app.len() - i)])
        .expect("capability visibility predicate exists");
    assert!(
        vis.contains("level === 'worker' ? (isolated ? ['env', 'skin'] : null)")
            && vis.contains("keys ? capabilities.filter(c => keys.includes(c.key)) : capabilities"),
        "a non-isolated worker must see every capability; an isolated one only env and skin"
    );
    assert!(
        !app.contains("Edited where it lives"),
        "a writable worker configuration must not send the user to an unnamed second UI"
    );
    for needle in [
        "Every durable worker setting, grouped by what it changes",
        "Identity & organization",
        "Runtime & model",
        "Permissions & communication",
        "Display & advanced",
        "Board and this worker",
        "_workerConfigurationRow('name'",
        "_workerConfigurationRow('provider'",
        "_workerConfigurationRow('model'",
        "_workerConfigurationRow('mcp'",
        "_workerConfigurationRow('cross_group'",
        "_workerConfigurationRow('external_email'",
        "_workerConfigurationSection('environment', 'Environment'",
        "_scopeEditOpen(\\'",
        "skin: 'JSON object",
        "connectors: 'JSON object",
        "Refill To Do from Backlog",
        "Start To Do cards when idle",
        "Keep going on unfinished cards",
        "Board steers this worker",
        "Status availability and Board gates below define transition requirements",
        "external_email_allowed",
        "Send external email without approval",
    ] {
        assert!(app.contains(needle), "Configurations omitted `{needle}`");
    }
    for field in [
        "auto_drain_backlog",
        "board_auto_pickup",
        "board_auto_continue",
        "board_force_adherence",
    ] {
        assert!(
            app.contains(&format!("field: '{field}'")),
            "missing runtime control for {field}"
        );
    }
    assert!(
        app.contains("if (!present.has(k)) out[k] = null"),
        "removing a masked environment row must delete that worker-level key"
    );
    assert!(
        app.contains("if (z && typeof z === 'object') return Object.keys(z).length > 0"),
        "nested skin/connector settings must not render as an unset configuration"
    );
    // The way back to inherited configuration is the Scope tab: removing a
    // worker-level row deletes that key (asserted just above). The Board tab's
    // own Inherit button was removed on 2026-10-24 (owner: "we should have had
    // one toggle for enable/disable board"), so it must not come back beside
    // the switch.
    assert!(
        !app.contains("_boardOneSet(\\'' + escJs(name) + '\\',null)"),
        "the Board tab is one switch; inherited configuration is reached from Scope"
    );
    let css = asset("app.css");
    for needle in [
        ".worker-config-grid",
        ".worker-config-section",
        ".worker-config-row",
        "grid-template-columns:repeat(2,minmax(0,1fr))",
    ] {
        assert!(
            css.contains(needle),
            "Configurations layout lost `{needle}`"
        );
    }
}

#[test]
fn worker_board_opens_current_work_without_expanding_every_idle_lane() {
    let app = asset("app.js");
    let start = app
        .find("function toggleSessionGroup(name, currentlyCollapsed)")
        .expect("worker board needs a visible-state toggle");
    let tail = &app[start..];
    let end = tail
        .find("function _issueRowHTML")
        .expect("collapse predicate must remain in the board-view section");
    let board = &tail[..end];

    assert!(
        board.contains("Object.prototype.hasOwnProperty.call(_sessionGroupCollapsed, name)"),
        "a saved user choice must beat the automatic default"
    );
    assert!(
        board.contains("status === 'doing' || status === 'review'"),
        "in-flight work must default open"
    );
    assert!(
        board.contains("_sessionGroupCollapsed[name] = !currentlyCollapsed"),
        "the first click must invert the state on screen, including a default-closed group"
    );
    assert!(
        app.contains("kind: 'board-worker-density'")
            && app.contains("verdict: 'idle-history-collapsed'")
            && app.contains("n_considered: sessionNames.length"),
        "the density fix needs a measured client-log signal"
    );
    assert!(
        !board.contains("const collapsed = _sessionGroupCollapsed[name || '__none__']"),
        "the old undefined-means-every-worker-open default returned"
    );
}

/// AF-390 fixed `#email-approvals-banner` swallowing clicks on the peek
/// overlay's fixed-position controls (`.overlay { z-index: 100 }`): an
/// in-flow global banner with `z-index: 200` painted over it once the banner
/// grew tall enough (narrow viewport -> its text wraps -> its box reaches
/// further down the screen). The fix set that ONE banner to `z-index: 90`
/// and left a comment stating the rule for every future one: "NOTHING IN
/// NORMAL FLOW MAY OUTRANK THESE TWO... If you add another global strip, put
/// it under 100 too."
///
/// AMUX-126 (2026-09-07): three more global banners violated exactly that
/// rule — `#no-apikey-banner`, `#org-banner`, `#org-invite-banner` all still
/// carried `z-index: 200`, inherited from before AF-390 landed and never
/// updated to match. CI caught the symptom (a real `locator.click` timeout on
/// mobile/ios-safari in `terminal-message-navigation.spec.ts`, `#no-apikey-
/// banner` named in the error as the element "intercepting pointer events")
/// but nothing had checked the RULE itself — a comment stating an invariant
/// is not a check that can fail (ethos rule 7). This scans every global
/// banner div for its inline z-index and fails if a new one is ever added (or
/// an old one edited) above the overlay's own 100.
/// The peek toolbar's message filter is a BUTTON, and a `<select>` must not
/// come back into that band (AF-591, AMUX-4242).
///
/// The old control was `<label class="peek-msg-filter" for="peek-msg-kind">`
/// wrapping a full-width `<select>`, which spent over half the toolbar's width
/// on one input and squeezed up, down, find, worker-menu and close to the right
/// edge. `amux` replaced it in c07923e6 with a funnel button plus a filter
/// panel, keeping the count badge so the number was not dropped.
///
/// This is the half that shipped without a signal. The UI fix is real and there
/// was nothing to catch it regressing: a later edit could reintroduce a select
/// into that band and every test would stay green. The two-fix rule asks for the
/// fix AND the thing that self-announces, and the spec for this change named
/// exactly this check as the one worth adding.
///
/// It slices the BAND rather than the file, because the dashboard has a dozen
/// legitimate `<select>` elements elsewhere (settings, library facets, proxy
/// form) and a file-wide assertion would either be false or have to whitelist
/// them, which is a list that rots.
#[test]
fn the_peek_toolbar_filter_is_a_button_and_not_a_select() {
    let index = asset("index.html");
    let lines: Vec<&str> = index.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.contains(r#"class="peek-toolbar""#))
        .expect("the peek toolbar band is gone from index.html; did the class change?");
    let end = lines[start..]
        .iter()
        .position(|l| l.contains("peek-find-wrap"))
        .map(|offset| start + offset)
        .expect("the find-wrap that closes the toolbar band is gone; re-anchor this test");
    let band = lines[start..end].join("\n");

    assert!(
        !band.contains("<select"),
        "a <select> is back in the peek toolbar band. It is the control this change removed, \
         because at full width it leaves no room for up/down/find/menu/close:\n{band}"
    );

    // POSITIVE CONTROLS. Without these, deleting the whole band passes the
    // assertion above, and so does a button that silently dropped the count.
    // Matched as the full id ATTRIBUTE, not as a substring. `contains("peek-msg
    // -count")` still matches `peek-msg-count-gone`, so a rename would have
    // slipped through: caught by mutating exactly that and watching this cell
    // stay green.
    assert!(
        band.contains(r#"id="peek-filter-btn""#),
        "the filter BUTTON is missing from the toolbar band:\n{band}"
    );
    assert!(
        band.contains(r#"id="peek-msg-count""#),
        "the message count badge was dropped; the number the <select> used to show must survive:\n{band}"
    );
    // And the band must still hold the actions the select was crowding out.
    for needle in ["peekMsgPrev", "peekMsgNext", "togglePeekFind", "closePeek"] {
        assert!(
            band.contains(needle),
            "the toolbar lost `{needle}`, which is what the space was reclaimed FOR:\n{band}"
        );
    }
}

#[test]
fn global_banners_never_outrank_the_peek_overlay() {
    let html = asset("index.html");
    // Every id in this list is a banner that renders in NORMAL DOCUMENT FLOW
    // (not `position: fixed`) at the top of the page, in the same screen band
    // as `.overlay` (z-index 100) and `#board-detail-overlay` (z-index 150) —
    // exactly the AF-390 hazard. A banner added under a NEW id needs adding
    // here too, or this test cannot see it.
    let banner_ids = [
        "no-apikey-banner",
        "org-banner",
        "org-invite-banner",
        "email-approvals-banner",
    ];
    for id in banner_ids {
        let needle = format!("id=\"{id}\" style=\"");
        let start = html.find(&needle).unwrap_or_else(|| {
            panic!("banner #{id} not found in index.html — did it move or get renamed?")
        });
        let tail = &html[start..];
        let tag_end = tail.find('>').expect("unterminated div tag");
        let style_attr = &tail[..tag_end];
        let zi_key = "z-index:";
        let zi_start = style_attr
            .find(zi_key)
            .unwrap_or_else(|| panic!("banner #{id} has no inline z-index at all — add one under 100, don't rely on the cascade default"))
            + zi_key.len();
        let zi_rest = &style_attr[zi_start..];
        let zi_end = zi_rest.find(';').unwrap_or(zi_rest.len());
        let z: i32 = zi_rest[..zi_end]
            .trim()
            .parse()
            .unwrap_or_else(|e| panic!("banner #{id}'s z-index isn't a plain integer: {e}"));
        assert!(
            z < 100,
            "banner #{id} has z-index:{z} -- AF-390's rule is nothing in normal flow may outrank \
             the peek overlay (z-index:100); a tall-wrapped banner at {z} will paint over and \
             swallow clicks on the overlay's own controls exactly like AF-390 did. Use 90, matching \
             #email-approvals-banner."
        );
    }
}

#[test]
fn workspace_invites_and_members_are_assigned_through_scoped_teams() {
    let app = asset("app.js");
    let html = asset("index.html");
    for needle in [
        "function openTeamEditor",
        "fetch('/api/org/teams')",
        "JSON.stringify({email, team_id, grant_host_access: hostAck()})",
        "JSON.stringify({team_id, grant_host_access: memberAck()})",
        "grant_host_access:teamAck()",
        "_workspaceTeamScope",
    ] {
        assert!(app.contains(needle), "workspace team UI lost `{needle}`");
    }
    // AMUX-5334: Global is host-level access, so the invite never preselects
    // the Global "Everyone" team and the dialogs say what Global grants.
    assert!(
        !app.contains("_workspaceTeamOptions('team_global')"),
        "the invite dialog preselects the Global team again (host-level access by default)"
    );
    assert!(app.contains("_HOST_ACCESS_TEXT") && app.contains("function _wireHostAccess"));
    for needle in [
        "Workspace access",
        "settings-teams-list",
        "+ Team",
        "+ Invite",
    ] {
        assert!(
            html.contains(needle),
            "workspace access shell lost `{needle}`"
        );
    }
    assert!(
        !app.contains("JSON.stringify({email, scope_level, scope_name})"),
        "the invite UI regressed to copying a one-off scope onto the user instead of assigning a team"
    );
}

/// The owner, 2026-09-11 22:42, phone screenshot with the composer circled: the
/// input on its own row and ⋮ + Send on a second row. The one-line rule
/// shipped in acbad74e and was deleted nine minutes later by 241b92ac, so the
/// phone went straight back. Two lanes disagreeing in CSS is settled here,
/// where the next deletion turns CI red instead of a screenshot.
#[test]
fn the_phone_composer_keeps_input_and_actions_on_one_line() {
    let css = asset("app.css");
    assert!(
        css.contains(".peek-cmd-row .ac-wrap { flex: 1 1 0; min-width: 0; }"),
        "the phone composer input must flex beside ⋮ and Send (one line); \
         this rule was removed once already (241b92ac) and the owner asked for it back"
    );
    assert!(
        !css.contains(".peek-composer-input { flex: 1 0 100%; }"),
        "the full-row input rule is back: it puts ⋮ and Send on their own row, \
         the layout the owner circled on 2026-09-11"
    );
}

/// The worker tab customizer is the grid glyph, like the one on the workers
/// list. It shipped as ⊞ in 020df94b and came back as the word "Tabs ▾" in
/// fe8cd4d4; the owner asked for the glyph four separate times that day.
#[test]
fn the_worker_tab_customizer_is_the_grid_glyph() {
    let html = asset("index.html");
    let i = html
        .find("id=\"peek-tab-customize\"")
        .expect("the peek tab customizer button exists");
    let btn = &html[i..];
    let end = btn.find("</button>").expect("the button closes");
    let inner = &btn[..end];
    assert!(
        inner.contains("data-ic=\"grid-2x2-plus\"") || inner.ends_with("&#x229E;"),
        "the peek tab customizer must show the grid icon, not a word: got {:?}",
        &inner[inner.len().saturating_sub(24)..]
    );
    assert!(
        !inner.contains("Tabs"),
        "the label \"Tabs\" is back on the peek tab customizer"
    );
}

/// A slow /send is not an offline /send. With a 10s client abort, every send
/// the server took longer than 10s to accept fell into the outbox, replayed
/// into the dedup gate, and after two minutes became a BLOCKED op with a red
/// banner over a message the worker already had (2026-09-11, two workers).
#[test]
fn a_slow_send_has_a_bounded_outer_deadline() {
    let js = asset("app.js");
    let i = js.find("async function doSend(").expect("doSend exists");
    let j = js[i..]
        .find("async function doKeys(")
        .expect("doKeys follows doSend");
    let body = &js[i..i + j];
    assert!(
        !body.contains("AbortSignal.timeout(10000)"),
        "doSend aborts at 10s again; on this host /send routinely exceeds that"
    );
    assert!(
        body.contains("AbortSignal.timeout(90000)"),
        "doSend keeps a 90s ceiling for a hung server"
    );
    // Uncertain delivery must retain the original durable intent. The executable
    // dashboard-outage-recovery.mjs contract tests the real response path and
    // checkmark state, including a negative control restoring the old drop.
    // Receipt-only automatic retries are covered by e2e/outbox-acceptance-recovery.test.mjs.
}

/// A card-composer send must remove its sent attachments DURABLY (via
/// _cancelUpload, which deletes the IndexedDB upload row), not just filter the
/// in-memory array. A plain filter left the durable row behind and
/// _attachmentRestore re-hydrated every sent file on the next reload, so card
/// attachment chips piled up with green ticks despite having been delivered
/// (owner, 2026-09-12). sendPeekCmd already did this; the card path had drifted.
#[test]
fn a_card_send_clears_its_attachments_durably() {
    let js = asset("app.js");
    let i = js
        .find("async function sendFromInput(")
        .expect("sendFromInput exists");
    let j = js[i..].find("\n}\n").map(|k| i + k).unwrap_or(js.len());
    let body = &js[i..j.min(i + 4000)];
    assert!(
        body.contains("_cancelUpload(f)"),
        "sendFromInput must call _cancelUpload on each sent attachment so the durable \
         IndexedDB row is removed; a bare array filter leaks it and the chip returns on reload"
    );
}

/// A session change must refresh the OPEN worker-details view, not just the
/// list. The server pushes invalidate:['sessions'] and the client answers with
/// fetchSessions (AMUX-3503); fetchSessions only re-rendered the list, so the
/// open peek stayed stale until its own poll or a manual reload (owner,
/// 2026-09-12: "there's a delay and i have to refresh page to see it"). Both the
/// fetch path and the direct-payload SSE branch must route through the one
/// helper so they cannot drift.
#[test]
fn a_session_update_refreshes_the_open_details_view() {
    let js = asset("app.js");
    assert!(
        js.contains("function _refreshOpenPeekOnSessions"),
        "the shared open-peek refresh helper must exist so list and details update from one event"
    );
    // The helper is CALLED from both the fetch path and the SSE branch (two
    // call sites, `_refreshOpenPeekOnSessions();`), separate from its one
    // definition (`function _refreshOpenPeekOnSessions()`). If either call site
    // is dropped, a session change refreshes only one surface.
    let calls = js.matches("_refreshOpenPeekOnSessions();").count();
    assert!(
        calls >= 2,
        "expected the open-details refresh to be called from both the fetch path and the SSE \
         branch (>=2 call sites); found {calls} — a status/queue change would update the list \
         while the peek stays stale until a manual refresh"
    );
}

/// Reconnecting must show the sync checklist draining item by item — the
/// checkmark list (owner, 2026-09-12: "when reconnecting it should show that
/// list of checkboxes and check marks of different synced things"). The
/// mechanism (renderBanner's per-item ✔/✘/➤ states) already existed but was
/// gated behind !quiet, and the reconnect drain ran quiet, so it never showed.
#[test]
fn reconnect_shows_the_sync_checklist() {
    let js = asset("app.js");
    // The reconnect edge (setOnline false->true) raises the banner non-quiet.
    let so = js.find("function setOnline(").expect("setOnline exists");
    let so_end = js[so..].find("\n}\n").map(|k| so + k).unwrap_or(js.len());
    assert!(
        js[so..so_end].contains("runSyncBanner(false)"),
        "reconnect must raise the sync banner non-quiet so the checklist is visible"
    );
    // Superseded 2026-09-24 by two owner decisions: routine syncs stay in the
    // connection pill ("this keeps popping up ... just keep it in the
    // pending/live status at the top"), and a RECONNECT with a backlog raises
    // the checklist on the home page ("bring the animation up that goes thru
    // each one by one with check boxes ... on the homepage visible"). So the
    // reconnect edge arms the auto flag, and the show rule honours it only
    // outside a worker terminal, or when the pill was tapped.
    assert!(
        js[so..so_end].contains("_syncBannerAuto = true;"),
        "reconnect must arm the auto-show so the checklist appears on the home page"
    );
    assert!(
        js.contains("const show = _syncBannerRequested || (_syncBannerAuto && !peekSession);"),
        "the checklist shows on a pill tap, or on reconnect outside a worker terminal, and not for routine syncs"
    );
    // The per-item checkmark states must still exist.
    assert!(
        js.contains("i.status === 'done' ? (_icon('check'))"),
        "the checklist must mark each item done with a checkmark as it syncs"
    );
}

/// The worker-LIST card composer has no "Attach file" button (owner,
/// 2026-09-12: "remove the attach file button we don't need that from worker
/// list page"). Attaching on a card still works by drag-and-drop and paste; the
/// standalone 📎 button was the redundant surface. The peek composer keeps its
/// own attach affordance — this guard is scoped to the card picker class.
#[test]
fn the_worker_list_card_has_no_attach_file_button() {
    let js = asset("app.js");
    assert!(
        !js.contains("card-file-picker"),
        "the card composer's standalone Attach-file button is back; the owner removed it \
         (drag-and-drop + paste still attach)"
    );
}

/// Settings is a full page (owner, 2026-12-22: "the settings popup should be full
/// screen") and a child of the sticky .header-row, whose stacking level once hid it
/// behind the session view (owner, 2026-09-12: "when I press the settings button on
/// mobile I don't see anything"). So it is fixed at every size and the header is
/// lifted while it is open. e2e/settings-in-view.spec.ts looks at the result.
#[test]
fn settings_is_a_fixed_page_lifted_out_of_the_sticky_header() {
    let css = asset("app.css");
    let menu = regex::Regex::new(r"(?s)\n\s*\.settings-menu\s*\{([^}]+)\}")
        .unwrap()
        .captures(&css)
        .expect("the settings-menu rule must be present")[1]
        .to_string();
    assert!(
        menu.contains("position: fixed") && menu.contains("inset:"),
        "Settings must fill the window: {menu}"
    );
    assert!(
        regex::Regex::new(r"\.header-row:has\(\.settings-menu\.open\)\s*\{\s*z-index:")
            .unwrap()
            .is_match(&css),
        "the sticky header must be lifted while Settings is open, or it traps the page behind the view"
    );
}

/// AMUX-4475: the interaction-feedback "Actions/Confirmed" hub (state/feedback.mjs
/// appends it to .header-row) orphaned itself at the header's right edge and left
/// the toolbar crammed in the corner. The owner, 2026-09-12: "get rid of this and make
/// the toolbar use the real estate we have." It is hidden in CSS (feedback still
/// surfaces via toasts); pin that so a refactor cannot silently restore the clutter.
#[test]
fn the_interaction_feedback_hub_is_hidden_from_the_header() {
    let css = asset("app.css");
    let rule = regex::Regex::new(r"#interaction-feedback\s*\{[^}]*display:\s*none").unwrap();
    assert!(
        rule.is_match(&css),
        "the interaction-feedback hub must be hidden (#interaction-feedback{{display:none}}) \
         so it stops orphaning the header toolbar (AMUX-4475)"
    );
}

/// AMUX-4475 "weird blue highlighting": .tab-bar is overflow-x:auto, which per the
/// overflow spec forces overflow-y:auto, so a focused tab's focus ring gets its top
/// and bottom clipped by the scroll box — leaving two stray blue vertical bars. The
/// fix insets the ring (negative outline-offset) so it draws as a clean box and is
/// never clipped. Pin the negative offset on the tab focus-visible rule.
#[test]
fn the_tab_focus_ring_is_inset_so_it_is_not_clipped_into_blue_bars() {
    let css = asset("app.css");
    let rule = regex::Regex::new(r"(?s)\.tab-bar\s+button:focus-visible\s*\{([^}]*)\}").unwrap();
    let block = rule
        .captures(&css)
        .expect("a .tab-bar button:focus-visible rule must exist (AMUX-4475)");
    let decls = &block[1];
    let off = regex::Regex::new(r"outline-offset:\s*(-?\d+)")
        .unwrap()
        .captures(decls)
        .and_then(|c| c[1].parse::<i32>().ok())
        .expect("the focus-visible rule must set outline-offset");
    assert!(
        off < 0,
        "the tab focus ring must be INSET (negative outline-offset) so overflow-y:auto \
         cannot clip it into stray blue vertical bars (AMUX-4475); got {off}"
    );
}

/// AMUX-4476: clicking into a worker's Messages was slow because the surfaces
/// fetched a 200-row first page, and /api/history is 12-120s under this host's
/// read-pool contention (the wall-clock scales with row count). A small first
/// page paints fast; "Load older" pages the rest. Pin the first-page ceiling so a
/// later edit cannot quietly restore the 200-row wait.
#[test]
fn the_message_tabs_load_a_small_first_page() {
    let js = asset("app.js");
    for name in ["_PEEK_MSG_PAGE", "_MSGS_PAGE"] {
        let re = regex::Regex::new(&format!(r"const\s+{name}\s*=\s*(\d+)")).unwrap();
        let n = re
            .captures(&js)
            .and_then(|c| c[1].parse::<i32>().ok())
            .unwrap_or_else(|| panic!("{name} constant must exist (AMUX-4476)"));
        assert!(
            n <= 100,
            "{name} is {n}; the message first page must stay small (<=100) so click-to-display \
             is fast under read-pool contention (AMUX-4476)"
        );
    }
}

/// AMUX-4475: the toolbar controls must read as one consistent bordered set
/// (owner, 2026-09-12: "borders around buttons too", "make the components all
/// consistent", flat emoji throughout). The AF-750 header refinement had made
/// the icon/count buttons borderless (border-color:transparent). Pin the boxed
/// styling back so a later refactor cannot silently flatten them again.
#[test]
fn the_toolbar_buttons_are_boxed_not_borderless() {
    let css = asset("app.css");
    // The header override must NOT strip the border to transparent.
    assert!(
        !css.contains("border-color:transparent; background:transparent"),
        "the header buttons are borderless again (border-color:transparent) — the owner asked \
         for borders around the toolbar buttons (AMUX-4475)"
    );
    // notif bell must carry a real border in the header.
    let notif = regex::Regex::new(r"\.header-row #notif-btn \{[^}]*\}")
        .unwrap()
        .find(&css)
        .map(|m| m.as_str().to_string())
        .expect(".header-row #notif-btn rule must exist");
    assert!(
        notif.contains("border:1px solid var(--border)"),
        "the notification bell must be a bordered box in the toolbar (AMUX-4475); got: {notif}"
    );
    // active + settings must be bordered boxes too.
    let box_rule =
        regex::Regex::new(r"\.header-row \.btn-active, \.header-row \.settings-btn \{[^}]*\}")
            .unwrap()
            .find(&css)
            .map(|m| m.as_str().to_string())
            .expect(".header-row .btn-active, .settings-btn rule must exist");
    assert!(
        box_rule.contains("border:1px solid var(--border)"),
        "the active/settings toolbar buttons must be bordered boxes (AMUX-4475); got: {box_rule}"
    );
}

/// AMUX-4475: flat emoji throughout the toolbar (The owner's choice). The settings
/// gear was a monochrome text glyph (U+2699) while the bell was a colour emoji;
/// the gear now carries VARIATION SELECTOR-16 (U+FE0F) so it renders as an emoji
/// to match. Also: the bell button must not re-add an inline border:none that
/// would beat the stylesheet box.
#[test]
fn the_toolbar_icons_are_one_line_icon_set() {
    let html = asset("index.html");
    // Owner, 2026-12-22: "way too colorful and playful", so no emoji on the toolbar.
    for id in ["settings-btn", "notif-btn", "cmdk-btn"] {
        let btn = regex::Regex::new(&format!(r#"(?s)id="{id}"[^>]*>(.*?)</button>"#))
            .unwrap()
            .captures(&html)
            .map(|c| c[1].to_string())
            .unwrap_or_else(|| panic!("{id} must exist"));
        assert!(btn.trim_start().starts_with("<svg class=\"ic\""), "{id} draws a line icon, not an emoji: {btn:?}");
    }
    let notif = regex::Regex::new(r#"id="notif-btn"[^>]*style="([^"]*)""#)
        .unwrap()
        .captures(&html)
        .map(|c| c[1].to_string())
        .expect("notif-btn must exist");
    assert!(
        !notif.contains("border:none"),
        "the bell must not carry an inline border:none — it beats the toolbar box border (AMUX-4475); got: {notif}"
    );
}

/// AMUX-4477: the MDAI viewer built a file's absolute path by joining the list
/// path onto _AMUX_HOME ($HOME). But the list returns paths relative to the
/// `.mdai` SCAN ROOT, which a `mdai_root` pref can move into a sub-vault (e.g.
/// ~/.amux/local). There, joining onto $HOME produced /Users/x/Foo.mdai for a
/// file at /Users/x/.amux/local/Foo.mdai, so EVERY open hit "no such path". The
/// fix serves the real root as window._AMUX_MDAI_ROOT and _mdaiAbs prefers it.
/// Pin both halves so a refactor cannot silently reintroduce the $HOME-only join.
#[test]
fn the_mdai_viewer_resolves_paths_against_the_scan_root() {
    let js = asset("app.js");
    let abs = regex::Regex::new(r"(?s)function _mdaiAbs\([^)]*\)\s*\{(.*?)\n\}")
        .unwrap()
        .captures(&js)
        .map(|c| c[1].to_string())
        .expect("_mdaiAbs must exist");
    assert!(
        abs.contains("_AMUX_MDAI_ROOT"),
        "_mdaiAbs must join list paths onto _AMUX_MDAI_ROOT (the scan root), not just \
         _AMUX_HOME, or every open under a mdai_root sub-vault hits 'no such path' (AMUX-4477)"
    );
}

/// AMUX-4801: the UI's closed-status set and the server's derivation are one
/// fact, so they are compared rather than trusted.
///
/// This fact previously lived in NINE places in app.js in four spellings, all
/// of them wrong in at least one way: every copy omitted `quarantined` (what
/// `amux board fail` produces, parked for the OWNER, so it rendered as still
/// open), two invented `cancelled` (not in TaskStatus at all, an arm that could
/// never match), and one was `['done','verified']`, treating discarded cards as
/// open. Consolidating without pinning would leave one copy that is merely
/// wrong in one place instead of nine.
///
/// Compared against `claims_live_work` by COMPLEMENT: a status is closed here
/// exactly when the server says a lane can no longer act on it. Deliberately
/// NOT `is_terminal`, which excludes `done` because done still awaits
/// verification; the two predicates disagree on `done` and `armed`, and sharing
/// the word "terminal" is how a reader picks the wrong one.
#[test]
fn the_ui_closed_statuses_match_the_servers_derivation() {
    let app = asset("app.js");
    let line = app
        .lines()
        .find(|l| l.trim_start().starts_with("const _CLOSED_STATUSES"))
        .expect("app.js must declare `const _CLOSED_STATUSES`");
    let inner = line
        .split_once('[')
        .and_then(|(_, r)| r.split_once(']'))
        .map(|(v, _)| v)
        .expect("_CLOSED_STATUSES must be an array literal");
    let mut from_js: Vec<String> = inner
        .split(',')
        .map(|p| p.trim().trim_matches('\'').trim_matches('"').to_string())
        .filter(|p| !p.is_empty())
        .collect();

    let mut from_server: Vec<String> = amux_core::board::TaskStatus::ALL
        .iter()
        .filter(|s| !s.claims_live_work())
        .map(|s| {
            // The DB spelling, which is what the API returns and what the UI
            // compares against after `_statusCanon`.
            format!("{s:?}").to_lowercase()
        })
        .collect();

    from_js.sort();
    from_server.sort();
    assert_eq!(
        from_js, from_server,
        "app.js's _CLOSED_STATUSES has drifted from TaskStatus::claims_live_work's complement"
    );
    // The two the old literals got wrong, named so a regression says which.
    assert!(from_js.contains(&"quarantined".to_string()), "{from_js:?}");
    assert!(from_js.contains(&"armed".to_string()), "{from_js:?}");
    assert!(
        !from_js.contains(&"cancelled".to_string()),
        "cancelled is not a status: {from_js:?}"
    );
    // And the count is not a coincidence of two short lists.
    assert!(from_js.len() >= 5, "{from_js:?}");
}

/// AMUX-5011. `delivery='board'` means amux read the message as a work request
/// and DELIBERATELY did not send its text to the lane. That value was missing
/// from `_msgDeliveryChip`'s ladder, so it fell to the trailing arm and
/// rendered as `direct?` over a tooltip saying the delivery path was not
/// recorded. It was recorded, and it was the one path that delivers no text.
///
/// The owner hit exactly that on MSG-68459: the row read `direct?`, he read it as
/// sent, and reported the message as vanished. It had become AMUX-5008.
///
/// A source guard rather than a render test because this file is where the
/// dashboard's shipped bytes are already checked, and the failure being
/// guarded is the arm going missing again.
/// AMUX-5020. A saved profile whose DIRECTORY is gone must not render as a
/// normal signed-in one.
///
/// The registry keeps `domains` forever, so `⭐ PostHog (owner-posthog) —
/// us.posthog.com` is exactly what the picker drew for a profile with nothing
/// behind it. Choosing it creates an empty directory and the session is logged
/// out, with every visible field having said otherwise. Measured live: 11
/// registry entries, 2 of them with no directory.
///
/// `last_used` cannot carry this, which is why the server grew `on_disk`: None
/// there also means "created and never opened".
/// AMUX-5033. A message from another Claude session read "Unclassified" in
/// peek, directly above a block naming its sender in an attribute.
///
/// The owner's constraint is that classification is the ONE thing peek may change,
/// so a classifier that gives up on a message whose sender is written in the
/// text is the defect. Claude Code delivers a peer message as the literal
/// sentence "Another Claude session sent a message:" followed by a
/// `<cross-session-message ... from-name="<lane>">` block. amux never sees it
/// as a send, so no Messages row exists to match against and the row-matching
/// path cannot classify it.
/// AMUX-5030. A self-send is recorded as `session`, and `session` must stay in
/// the classifier's allowlist or the row renders "Unclassified".
///
/// The server now writes a `cmd_history` row for `origin == name` (a lane
/// sending to itself), which previously produced no row at all. That row's type
/// is `session` deliberately: a new type would fall through `_msgKind`'s
/// allowlist to `unknown`, which is the badge the owner reported, so the fix would
/// have traded an absent message for an unclassified one.
#[test]
fn the_type_a_self_send_is_recorded_under_is_one_the_classifier_knows() {
    let app = asset("app.js");
    let start = app
        .find("function _msgKind(e) {")
        .expect("_msgKind is gone from the bundle");
    let end = app[start..]
        .find("\n}\n")
        .map(|i| start + i + 3)
        .expect("_msgKind has no closing brace");
    let body = &app[start..end];

    assert!(
        body.contains("t === 'session'"),
        "_msgKind no longer recognises 'session', so every peer AND self-send row \
         renders Unclassified"
    );
    // The fallthrough must stay `unknown` rather than `human`: 355 rows once wore
    // a Human badge that way (AMUX-3737), and a self-send is not a person.
    assert!(
        body.contains("return 'unknown';"),
        "the allowlist's fallthrough is no longer 'unknown'; an unrecognised type \
         must not be given a person's badge"
    );
}

#[test]
fn a_peer_message_from_another_claude_session_is_classified_not_unknown() {
    let app = asset("app.js");
    let start = app
        .find("const _NON_HUMAN_PROMPT_MARKS = [")
        .expect("_NON_HUMAN_PROMPT_MARKS is gone from the bundle");
    let end = app[start..]
        .find("\n];\n")
        .map(|i| start + i + 4)
        .expect("_NON_HUMAN_PROMPT_MARKS has no closing bracket");
    let table = &app[start..end];

    // MATCH THE ENTRY, NOT THE PROSE. The first draft of this test searched for
    // the bare string and found it inside the comment directly above the entry,
    // written in the same sitting — the self-matching trap ethos rule 7 names.
    // A table ENTRY is `['<mark>', '<kind>'],`, so the leading `['` is what
    // makes the needle an entry rather than a mention.
    for mark in [
        "['Another Claude session sent a message:'",
        "['<cross-session-message'",
    ] {
        let at = match table.find(mark) {
            Some(i) => i,
            None => panic!(
                "the marker table no longer lists {mark}, so a message from another \
                 Claude session falls through to Unclassified"
            ),
        };
        let line_end = table[at..].find('\n').map(|i| at + i).unwrap_or(table.len());
        // Must map to `session`, the peer bucket. Landing it in `amux` would say
        // the harness wrote it, which is a different and wrong claim.
        assert!(
            table[at..line_end].contains("'session'"),
            "{mark} is classified as something other than 'session': {}",
            &table[at..line_end]
        );
    }
}

#[test]
fn the_profile_picker_marks_a_saved_profile_whose_directory_is_gone() {
    let app = asset("app.js");
    let start = app
        .find("async function _bwLoadProfiles() {")
        .expect("_bwLoadProfiles is gone from the bundle");
    let end = app[start..]
        .find("\n}\n")
        .map(|i| start + i + 3)
        .expect("_bwLoadProfiles has no closing brace");
    let body = &app[start..end];

    assert!(
        body.contains("p.on_disk === false"),
        "the picker no longer reads on_disk, so a profile with no directory renders \
         exactly like a signed-in one"
    );
    assert!(
        body.contains("starts logged out"),
        "the option text must say what picking it will do; a neutral label here is the \
         whole defect"
    );
    assert!(
        !body.contains("p.on_disk == false") && !body.contains("!p.on_disk"),
        "use a STRICT `=== false`. An older server omits the field entirely, and a \
         loose test would mark every profile in that listing as missing"
    );
}

#[test]
fn the_delivery_chip_still_handles_a_message_routed_to_the_board() {
    let app = asset("app.js");
    let start = app
        .find("function _msgDeliveryChip(e) {")
        .expect("_msgDeliveryChip is gone from the bundle");
    let end = app[start..]
        .find("\n}\n")
        .map(|i| start + i + 3)
        .expect("_msgDeliveryChip has no closing brace");
    let body = &app[start..end];

    assert!(
        body.contains("rec === 'board'"),
        "_msgDeliveryChip no longer handles delivery='board'. Without that arm an \
         intercepted message renders as `direct?` — \"inferred from its type\" — which \
         is how a message that was deliberately never delivered reads as sent."
    );
    assert!(
        body.contains("NOT delivered as text"),
        "the board arm must say the text was not delivered; a neutral label here is the \
         whole defect"
    );
    assert!(
        body.contains("card_id"),
        "the board arm must name the card the message became, or the reader has no way \
         to find where their request went"
    );
}

/// AMUX-5017. The owner's own message rendered as "Unclassified" in peek, and his
/// constraint is that classification is the ONLY thing peek may change about
/// the terminal's content — so it has to be right.
///
/// amux stamps every message a human sends through it with `[H:MM AM]`. That
/// is a POSITIVE signal, where the previous fallback reasoned from an absence
/// ("not in the loaded history window") and therefore labelled every human
/// message outside the fetched page as unclassifiable.
///
/// THE ORDER IS THE CORRECTNESS ARGUMENT. An amux notice carries the same
/// stamp, so `[05:27 PM] [amux] Idle with...` must match the marker table
/// FIRST and classify as harness. This pins both the test and its position.
#[test]
fn a_stamped_prompt_is_human_and_the_marker_table_still_wins() {
    let app = asset("app.js");
    let start = app
        .find("function _classifyPromptKind(promptText) {")
        .expect("_classifyPromptKind is gone from the bundle");
    let end = app[start..]
        .find("\n}\n")
        .map(|i| start + i + 3)
        .expect("_classifyPromptKind has no closing brace");
    let body = &app[start..end];

    let marker_at = body.find("_NON_HUMAN_PROMPT_MARKS").expect(
        "the marker table is no longer consulted — every harness notice would read as human",
    );
    let stamp_at = body.find("return 'human';").expect(
        "a timestamp-stamped prompt no longer classifies as human; the owner's own messages \
                 would read as Unclassified again",
    );
    assert!(
        marker_at < stamp_at,
        "the timestamp test runs BEFORE the marker table, so an amux notice — which carries the \
         same [H:MM AM] stamp — would be attributed to a human"
    );
    assert!(
        body.contains("return 'unknown';"),
        "unknown must remain reachable: a prompt with no row, no marker and no stamp genuinely \
         cannot be told, and saying so is the honest answer"
    );
}

/// AMUX-4808: the connection history/error dialog is the one the user opens
/// when sync is already broken, so it must remain readable on a phone and under
/// a keyboard. Keep its shell in CSS classes, not inline JavaScript styles, so
/// the shared modal viewport guard can size it and this test can pin the shape.
#[test]
fn connection_history_modal_uses_the_mobile_dialog_shell() {
    let js = asset("app.js");
    let css = asset("app.css");

    for needle in [
        "modal.className = 'conn-hist-overlay'",
        "class=\"conn-hist-box\" role=\"dialog\" aria-modal=\"true\"",
        "aria-labelledby=\"conn-modal-title\"",
        "class=\"modal-close conn-hist-close\"",
    ] {
        assert!(
            js.contains(needle),
            "connection modal lost its classed, accessible shell: {needle}"
        );
    }
    assert!(
        !js.contains("modal.style.cssText = 'position:fixed;inset:0;z-index:2200"),
        "the connection modal shell must not be hidden in inline styles; CSS owns the mobile layout"
    );
    for needle in [
        "#conn-hist-modal.conn-hist-overlay",
        "#conn-hist-modal .conn-hist-box",
        "max-height: calc(var(--dialog-viewport-height, 100dvh) - 16px)",
        "@media (max-width:600px)",
        "#conn-hist-modal .conn-hist-close",
        "min-height: 44px",
        "position: sticky",
        "-webkit-overflow-scrolling: touch",
    ] {
        assert!(
            css.contains(needle),
            "connection modal CSS lost mobile-safe layout detail: {needle}"
        );
    }
}

/// JavaScript has no `\UXXXXXXXX` escape: `'\U0001f535'` is the literal text
/// "U0001f535". Six notification icons were written in Python's spelling when
/// the dashboard was extracted (3976de4f, 2026-08-09) and every toast showed
/// that text instead of its emoji until 2026-09-27. Use `\u{1f535}`.
#[test]
fn no_python_style_unicode_escapes_in_client_js() {
    for name in ["app.js", "sw.js"] {
        let src = asset(name);
        let bad: Vec<String> = src
            .lines()
            .enumerate()
            .filter(|(_, l)| {
                l.as_bytes().windows(10).any(|w| {
                    w[0] == b'\\' && w[1] == b'U' && w[2..].iter().all(|c| c.is_ascii_hexdigit())
                })
            })
            .map(|(i, l)| format!("{name}:{}: {}", i + 1, l.trim()))
            .collect();
        assert!(bad.is_empty(), "Python-style \\U escapes render as literal text in JS:\n{}", bad.join("\n"));
    }
}

/// Every function an inline handler in index.html calls must be defined by a
/// script the page loads. On 2026-09-28 a merge (8418e2fc) resolved an app.js
/// conflict by taking an older file, and the Needs input pill's
/// `onclick="...openNeedsInput()"` pointed at a function that no longer
/// existed: Safari showed "Can't find variable: openNeedsInput" and the
/// triage sheet never opened. spa-lint's no-undef covers app.js, not the
/// handlers written into index.html, so nothing caught it.
#[test]
fn every_inline_handler_in_index_html_calls_a_defined_function() {
    let html = asset("index.html");
    let defined_in = [asset("app.js"), asset("state/kernel.js")].join("\n");
    let attr = regex::Regex::new(r#"\son[a-z]+="([^"]*)""#).unwrap();
    let call = regex::Regex::new(r"(^|[^.\w$])([A-Za-z_$][\w$]*)\s*\(").unwrap();
    // Language keywords and browser globals an inline handler may call.
    let builtin = [
        "if", "else", "for", "while", "switch", "return", "typeof", "function", "new", "try", "catch", "void",
        "alert", "confirm", "prompt", "setTimeout", "clearTimeout", "fetch",
        "encodeURIComponent", "decodeURIComponent", "parseInt", "parseFloat",
        "Number", "String", "Boolean", "Array", "Object", "Promise", "open",
    ];
    let mut missing: Vec<String> = Vec::new();
    for a in attr.captures_iter(&html) {
        for c in call.captures_iter(&a[1]) {
            let name = &c[2];
            if builtin.contains(&name) {
                continue;
            }
            let defined = defined_in.contains(&format!("function {name}("))
                || defined_in.contains(&format!("function {name} ("))
                || defined_in.contains(&format!("{name} = "))
                || defined_in.contains(&format!("window.{name}="));
            if !defined && !missing.iter().any(|m| m == name) {
                missing.push(name.to_string());
            }
        }
    }
    assert!(
        missing.is_empty(),
        "index.html inline handlers call functions no loaded script defines: {missing:?}"
    );
}

/// The schedule dialog's action row must be INSIDE its box. One stray `</div>`
/// closed the box early and left Cancel/Save as a sibling of it in the
/// overlay's row-flex, which on a phone split the screen in half: a 187px
/// dialog and a detached button block (owner, 2026-09-30 screenshot). The
/// markup still parses, so nothing else notices.
#[test]
fn the_schedule_dialog_keeps_its_action_row_inside_the_box() {
    let html = asset("index.html");
    let start = html.find("<div id=\"sched-overlay\"").expect("schedule overlay");
    let end = start + html[start..].find("<!-- Board card \"add\" small modal -->").expect("next modal");
    let seg = &html[start..end];
    let opens = seg.matches("<div").count();
    let closes = seg.matches("</div>").count();
    assert_eq!(opens, closes, "schedule dialog divs do not balance: {opens} opens, {closes} closes");
    // Walk the nesting: the action row must open at depth 3 (overlay > box > row).
    let foot = seg.find("class=\"sched-modal-foot\"").expect("action row");
    let before = &seg[..foot];
    let depth = before.matches("<div").count() as i64 - before.matches("</div>").count() as i64;
    assert_eq!(depth, 3, "the action row opens at depth {depth}; it must be a child of the box (3)");
}

/// OFFLINE: every CDN file index.html loads is CORS-requested and pre-cached by
/// the service worker. Without `crossorigin` the response is opaque, sw.js
/// declines to cache it, and an offline start with the browser HTTP cache
/// evicted lost the editor, charts, terminal, map and calendar (2026-10-01).
#[test]
fn every_cdn_asset_is_cors_and_precached_for_offline() {
    let html = asset("index.html");
    let sw = asset("sw.js");
    let mut seen = 0;
    let mut problems = Vec::new();
    for tag in html.split('<').filter(|t| t.starts_with("script ") || t.starts_with("link ")) {
        let tag = tag.split('>').next().unwrap_or("");
        let Some(url) = ["src=\"", "href=\""].iter().find_map(|k| {
            tag.find(k).map(|i| &tag[i + k.len()..]).and_then(|r| r.split('"').next())
        }) else { continue };
        if !["https://cdn.jsdelivr.net/", "https://unpkg.com/", "https://cdnjs.cloudflare.com/"]
            .iter().any(|h| url.starts_with(h)) { continue }
        seen += 1;
        if !tag.contains("crossorigin") { problems.push(format!("no crossorigin: {url}")); }
        if !sw.contains(&format!("'{url}'")) { problems.push(format!("not in sw.js CDN_URLS: {url}")); }
    }
    // View-only libraries load on first use through app.js's _LAZY_LIBS table
    // rather than a tag, and an offline open needs them precached just the same.
    let app = asset("app.js");
    let start = app.find("const _LAZY_LIBS = {").expect("_LAZY_LIBS table in app.js");
    let table = &app[start..start + app[start..].find("\n};").expect("end of _LAZY_LIBS")];
    let mut lazy = 0;
    for url in table.split('\'').filter(|s| s.starts_with("https://")) {
        lazy += 1;
        if !sw.contains(&format!("'{url}'")) { problems.push(format!("lazy lib not in sw.js CDN_URLS: {url}")); }
    }
    assert!(lazy >= 8, "found only {lazy} URLs in _LAZY_LIBS; the scan is broken, not the table");
    seen += lazy;
    assert!(seen >= 10, "found only {seen} CDN assets; the scan is broken, not the page");
    assert!(problems.is_empty(), "offline would lose these libraries:\n{}", problems.join("\n"));
}

/// NOTIFICATIONS OBEY ONE GATE. The header switches (in-app pop-ups, native) are
/// read only by the gate `amuxNotifyAllowed`, the switches' own toggle/render
/// functions, the test-send, and the two that keep the switch in step
/// (`_notifDesktopState`, `_pushReconcile`). Any other reader is an emitter deciding for
/// itself, which is how a press-layer "...: done" toast appeared with in-app
/// pop-ups off (2026-10-01). The press layer's success toast must ask the gate.
#[test]
fn every_notification_emitter_goes_through_the_shared_gate() {
    let app = asset("app.js");
    let allowed = [
        "amuxNotifyAllowed", "_notifToggleNative", "_notifUpdateNativeBtn",
        "_notifToggleBanners", "_notifUpdateBannerBtn", "_notifSendTest",
        // The Mac app's answer that sets the native switch, and the load-time
        // check that makes this device's push subscription match it. Both keep
        // the switch itself in step and raise nothing (2eb8f94ce).
        "_notifDesktopState", "_pushReconcile",
        // Reports "this device has amux in front" to the server so it holds
        // web pushes back; with the switch off there is nothing to hold, and
        // it raises nothing itself (push/mod.rs presence).
        "_pushPresenceBeat",
    ];
    let mut current = String::from("<top level>");
    let mut offenders = Vec::new();
    let mut reads = 0;
    for (i, line) in app.lines().enumerate() {
        let trimmed = line.trim_start();
        if line.starts_with("function ") || line.starts_with("async function ") {
            let rest = trimmed.trim_start_matches("async ").trim_start_matches("function ");
            current = rest.split('(').next().unwrap_or("").trim().to_string();
        }
        if (line.contains("_notifBanners") || line.contains("_notifsNative"))
            && !trimmed.starts_with("let _notif")
            && !trimmed.starts_with("//")
        {
            reads += 1;
            if !allowed.contains(&current.as_str()) {
                offenders.push(format!("app.js:{} in {}", i + 1, current));
            }
        }
    }
    assert!(reads >= 5, "found only {reads} reads of the notification switches; the scan is broken");
    assert!(offenders.is_empty(), "notification switch read outside the gate; call amuxNotifyAllowed(kind):\n{}", offenders.join("\n"));
    assert!(app.contains("if (!amuxNotifyAllowed('banner')) return;"), "_notifShowBanner must ask the gate");
    assert!(app.contains("if (!amuxNotifyAllowed('native')) return;"), "_notifFireNative must ask the gate");
    let feedback = asset("state/feedback.mjs");
    assert!(feedback.contains("amuxNotifyAllowed?.('toast')"), "the press layer's success toast must ask the gate");
}

/// A server with no model must lead to "Sign in with Claude", not only to an API
/// key. On an amux Cloud server the first-run window opened only for the old
/// shared gateway (`is_cloud`), and the banner pointed at the Vault's API keys,
/// so a customer could not connect a subscription at all (2026-10-19).
#[test]
fn no_model_leads_to_the_window_with_the_subscription_sign_in() {
    let html = asset("index.html");
    let app = asset("app.js");
    let banner_start = html.find("id=\"no-apikey-banner\"").expect("banner");
    let banner = &html[banner_start..banner_start + html[banner_start..].find("</div>").unwrap()];
    assert!(
        banner.contains("getElementById('apikey-setup-modal').style.display='flex'"),
        "the no-model banner opens the first-run window: {banner}"
    );
    let modal_start = html.find("id=\"apikey-setup-modal\"").expect("modal");
    let modal_end = modal_start + html[modal_start..].find("id=\"apikey-setup-input\"").unwrap();
    assert!(html[modal_start..modal_end].contains("modelLogin('claude')"), "the window offers Sign in with Claude");
    assert!(
        app.contains("if (d.is_cloud || d.account_url) {"),
        "a Cloud server's owner (account_url) gets the first-run window on load"
    );
}

/// Every dashboard dialog goes through the shared `showConfirm` / `showPrompt`
/// / `showAlert`. A native `confirm()`, `prompt()` or `alert()` is blocked in
/// the installed PWA: the iOS app's web view returns from it with no box
/// shown, so the control silently does nothing there. The primitive integrity
/// audit (2026-11-26, P2) found 30 native confirms, 16 prompts and 16 alerts
/// beside 53 `showConfirm` calls.
///
/// The scan drops comments and keeps string contents, so an inline handler
/// written into markup (`onclick="if(confirm(...))"`) is still caught. A
/// method on another object (`x.confirm(`) and a longer name (`showConfirm(`)
/// are not native calls and are not flagged; `window.confirm(` is.
#[test]
fn dashboard_dialogs_never_use_the_native_confirm_prompt_or_alert() {
    fn files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot list {}: {e}", dir.display())) {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            if p.is_dir() {
                // Third-party and prebuilt bundles are not ours to rewrite.
                if name != "vendor" && name != "assets" {
                    files(&p, out);
                }
            } else if name.ends_with(".js") || name.ends_with(".mjs") || name.ends_with(".html") {
                out.push(p);
            }
        }
    }
    /// The source with comments blanked out, line by line (so line numbers
    /// hold). Quotes are tracked within a line only, so a `//` inside a string
    /// is not a comment; a template literal spanning lines, or one nesting
    /// another, cannot desynchronise the rest of the file. A mistake here can
    /// only keep too much, which shows up as an offender, never hide one.
    fn strip_comments(src: &str) -> String {
        let mut out = String::with_capacity(src.len());
        let mut in_block = false;
        for line in src.lines() {
            let b: Vec<char> = line.chars().collect();
            let (mut i, mut quote) = (0usize, None::<char>);
            while i < b.len() {
                let c = b[i];
                let next = b.get(i + 1).copied();
                if in_block {
                    if c == '*' && next == Some('/') {
                        in_block = false;
                        i += 1;
                    }
                } else if let Some(q) = quote {
                    out.push(c);
                    if c == '\\' {
                        if let Some(n) = next {
                            out.push(n);
                        }
                        i += 1;
                    } else if c == q {
                        quote = None;
                    }
                } else if c == '/' && next == Some('/') {
                    break;
                } else if c == '/' && next == Some('*') {
                    in_block = true;
                    i += 1;
                } else {
                    if c == '\'' || c == '"' || c == '`' {
                        quote = Some(c);
                    }
                    out.push(c);
                }
                i += 1;
            }
            out.push('\n');
        }
        out
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../amux-dashboard/static");
    let mut all = Vec::new();
    files(&root, &mut all);
    all.sort();
    let mut scanned = 0usize;
    let mut offenders = Vec::new();
    for p in &all {
        let src = std::fs::read_to_string(p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()));
        // HTML comments are not JS comments; only scan JS files through the
        // stripper, and HTML as-is (its inline handlers are what matter).
        let code = if p.extension().is_some_and(|x| x == "html") { src.clone() } else { strip_comments(&src) };
        scanned += 1;
        for (n, line) in code.lines().enumerate() {
            for name in ["confirm", "prompt", "alert"] {
                let mut from = 0;
                while let Some(k) = line[from..].find(name) {
                    let at = from + k;
                    from = at + name.len();
                    let rest = line[from..].trim_start();
                    if !rest.starts_with('(') {
                        continue;
                    }
                    let before = line[..at].chars().next_back();
                    let native = match before {
                        None => true,
                        Some(ch) if ch.is_alphanumeric() || ch == '_' || ch == '$' => false,
                        Some('.') => ["window.", "self.", "globalThis."].iter().any(|g| line[..at].ends_with(g)),
                        Some(_) => true,
                    };
                    // `function confirm(` would be a definition, not a call.
                    if native && !line[..at].trim_end().ends_with("function") {
                        let rel = p.strip_prefix(&root).unwrap_or(p).display().to_string();
                        offenders.push(format!("  static/{rel}:{}: native {name}(): {}", n + 1, line.trim()));
                    }
                }
            }
        }
    }
    assert!(scanned >= 5, "scanned only {scanned} dashboard files; the walk is broken");
    assert!(
        offenders.is_empty(),
        "native dialog call in the dashboard; use await showConfirm / showPrompt / showAlert \
         (a native one is blocked in the installed PWA):\n{}",
        offenders.join("\n")
    );
}

/// The page's "finished its goal" notification and goal_keeper's web push for
/// the same event share one tag, so a device that gets both shows one (a
/// desktop tab in the background got it twice). Renaming either side alone
/// brings the duplicate back; this names both.
#[test]
fn the_goal_met_notification_tag_matches_the_servers_push() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let keeper = std::fs::read_to_string(root.join("src/runtime_jobs/goal_keeper.rs")).unwrap();
    let app = std::fs::read_to_string(root.join("../amux-dashboard/static/app.js")).unwrap();
    let sw = std::fs::read_to_string(root.join("../amux-dashboard/static/sw.js")).unwrap();
    assert!(keeper.contains(r#"&format!("goal-met:{name}")"#), "goal_keeper.rs no longer pushes with tag goal-met:<name>");
    assert!(app.contains("kind === 'goal' && session ? 'goal-met:' + session"), "app.js no longer tags a goal notification goal-met:<name>");
    assert!(sw.contains("tag.startsWith('goal-met:')") && sw.contains("renotify: !shown.some(repeat)"), "sw.js no longer replaces an already-shown notification quietly");
}

/// `esc()` leaves `'` alone, so inside `onclick="f('...')"` a value holding one
/// ends the string and the rest runs as script in the page that holds the owner's
/// token. A git branch may be named `x');alert(1);('`, and a program in a terminal
/// picks its own title; both were listed this way until 2026-12-19. `escJs()` is
/// the one for that place.
#[test]
fn values_inside_an_inline_handler_string_are_escaped_for_javascript() {
    let template = regex::Regex::new(r"'\$\{esc\((?:[^()]|\([^()]*\))*\)\}'").unwrap();
    let joined = regex::Regex::new(r"\\'' *\+ *esc\(").unwrap();
    let handler = regex::Regex::new(r#"\bon[a-z]+=""#).unwrap();
    let hole = regex::Regex::new(r"\$\{[^}]*\}").unwrap();
    // A single-quoted attribute has the same hole, and needs no click.
    let attribute = regex::Regex::new(r"\b[a-z-]+=(?:\\'' *\+ *esc\(|'\$\{ *esc\()").unwrap();
    let find = |src: &str| -> Vec<String> {
        let mut bad = vec![];
        for (n, line) in src.lines().enumerate().filter(|(_, l)| !l.trim_start().starts_with("//")) {
            bad.extend(attribute.find_iter(line).map(|m| format!("{}: {}", n + 1, m.as_str())));
            for m in template.find_iter(line).chain(joined.find_iter(line)) {
                let before = &line[..m.start()];
                let open = handler.find_iter(before).last()
                    .is_some_and(|h| !hole.replace_all(&before[h.end()..], "").contains('"'));
                if open {
                    bad.push(format!("{}: {}", n + 1, m.as_str()));
                }
            }
        }
        bad
    };
    // The check itself: both spellings are seen, and neither safe use is.
    assert_eq!(find(r#"`<b onclick="f('${esc(b)}')">`"#).len(), 1);
    assert_eq!(find(r#"'<b onclick="f(\'' + esc(b) + '\')">'"#).len(), 1);
    assert_eq!(find(r#"'<b data-x=\'' + esc(b) + '\'>'"#).len(), 1);
    assert!(find(r#"`<b onclick="f('${escJs(b)}')" title="'${esc(b)}'">`"#).is_empty());
    let bad = find(&asset("app.js"));
    assert!(bad.is_empty(), "use escJs() inside a handler's quoted string, and double quotes around an attribute:\n{}", bad.join("\n"));
}
