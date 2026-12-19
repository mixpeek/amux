//! The question a worker is waiting on, as data (owner, 2026-12-09, via Muse:
//! "troubleshoot, figure out, and fix" after Muse told him a four-option menu
//! had only options 3 and 4).
//!
//! A session record carried `preview_lines`, the last five readable lines of
//! the pane, and nothing saying they were a tail. A Claude Code question menu
//! is an ask, a question and numbered options with descriptions, so the tail
//! held options 3-4 and the footer, and an outside agent reading it reported
//! that options 1-2 did not exist.
//!
//! `pending_question` is that menu: the header, the question, every option
//! with its number, label and description, and which one is highlighted.
//! Its source is the question Claude Code reported through the PreToolUse
//! hook (`scripts/hooks/ask-guard.py` posts AskUserQuestion's `tool_input`
//! to `/owner-ask`, [`record_ask`]) when the menu on screen is that question,
//! and the screen itself otherwise (other providers, permission prompts, a
//! lane without the hook). It is only present while a menu footer is the live
//! bottom of the pane. `POST /api/sessions/<n>/answer` answers it by option,
//! free text or cancel, and reports whether the worker resumed
//! ([`super::session_verbs::answer_verb`]).

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// A recorded question older than this is not trusted to be the one on screen.
const ASK_TTL_S: f64 = 24.0 * 3600.0;

fn asks() -> &'static Mutex<HashMap<String, (f64, Value)>> {
    static A: OnceLock<Mutex<HashMap<String, (f64, Value)>>> = OnceLock::new();
    A.get_or_init(Default::default)
}

/// Keep the AskUserQuestion input a worker's hook reported.
pub(crate) fn record_ask(name: &str, tool_input: &Value) {
    if tool_input["questions"].as_array().is_none_or(|q| q.is_empty()) {
        return;
    }
    if let Ok(mut a) = asks().lock() {
        a.insert(name.to_string(), (crate::config::now_f64(), tool_input.clone()));
    }
    tracing::info!(session = %name, measured = true, n_considered = 1, verdict = "pending_question_recorded",
        "a worker's AskUserQuestion was recorded so its menu can be read as data");
}

fn recorded(name: &str, now: f64) -> Option<(f64, Value)> {
    let a = asks().lock().ok()?;
    let (at, v) = a.get(name)?;
    (now - at < ASK_TTL_S).then(|| (*at, v.clone()))
}

/// A menu footer: Claude Code's "Enter to select", Codex's "Press enter".
fn is_footer(l: &str) -> bool {
    let l = l.to_lowercase();
    l.contains("enter to select") || l.contains("to navigate") || l.contains("press enter to")
}

const MARKS: [char; 4] = ['\u{276f}', '\u{203a}', '\u{25cf}', '>'];

/// `❯ 1. Label` -> (1, "Label", highlighted).
fn option_line(l: &str) -> Option<(usize, String, bool)> {
    let t = l.trim_start_matches(['\u{2502}', ' ']).trim_start();
    let (marked, t) = match t.chars().next() {
        Some(c) if MARKS.contains(&c) => (true, t[c.len_utf8()..].trim_start()),
        _ => (false, t),
    };
    let dot = t.find(". ")?;
    let n: usize = t[..dot].parse().ok()?;
    let label = t[dot + 2..].trim().to_string();
    (n > 0 && n < 100 && !label.is_empty()).then_some((n, label, marked))
}

/// The menu at the bottom of a pane, read from the screen. `clean` has no ANSI.
pub(crate) fn parse_screen(clean: &str) -> Option<Value> {
    let lines: Vec<&str> = clean.lines().collect();
    let foot = lines.iter().rposition(|l| is_footer(l))?;
    // Nothing but blank lines, rules and amux's own footer text may follow it.
    if lines[foot + 1..].iter().any(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('\u{2500}') && !t.starts_with('\u{2501}') && !t.contains("[amux")
    }) {
        return None;
    }
    // Up from the footer to option 1. Lines between options are their
    // descriptions (gathered below), and 60 lines is more than any menu
    // Claude Code draws. A rule between options does not end it: a question
    // with several tabs draws one above "Chat about this" (mxp-tailspin,
    // 2026-12-10, where reading it as the end left only option 5).
    let mut options: Vec<(usize, String, String, bool)> = Vec::new();
    let mut first = foot;
    for i in (foot.saturating_sub(60)..foot).rev() {
        let l = lines[i];
        if let Some((n, label, marked)) = option_line(l) {
            if options.last().is_some_and(|o| o.0 <= n) {
                break; // an older list above this menu
            }
            options.push((n, label, String::new(), marked));
            first = i;
            if n == 1 {
                break;
            }
        }
    }
    if options.is_empty() {
        return None;
    }
    options.reverse();
    // Descriptions: the indented lines between an option and the next one.
    let mut cur: Option<usize> = None;
    for l in &lines[first..foot] {
        if let Some((n, _, _)) = option_line(l) {
            cur = options.iter().position(|o| o.0 == n);
        } else if let Some(k) = cur {
            let t = l.trim();
            if !t.is_empty() && !t.starts_with('\u{2500}') && !t.starts_with('\u{2501}') {
                let d = &mut options[k].2;
                if !d.is_empty() {
                    d.push(' ');
                }
                d.push_str(t);
            }
        }
    }
    // The prompt: the lines above option 1, up to a rule or a second blank
    // gap (Claude Code puts one blank line between the header and the question).
    let mut prompt: Vec<String> = Vec::new();
    let mut gaps = 0;
    for l in lines[..first].iter().rev() {
        let t = l.trim().trim_start_matches('\u{2502}').trim();
        if t.is_empty() {
            if !prompt.is_empty() {
                gaps += 1;
                if gaps > 1 {
                    break;
                }
            }
            continue;
        }
        if t.starts_with('\u{2500}') || t.starts_with('\u{2501}') {
            break;
        }
        if !t.is_empty() {
            prompt.push(t.to_string());
        }
        if prompt.len() >= 12 {
            break;
        }
    }
    prompt.reverse();
    // "Ask · topic", or a several-question menu's tabs ("← ☐ Terms ☐ Format ✔ Submit →").
    let is_tabs = |h: &str| h.contains('\u{2610}') || h.contains('\u{2612}') || h.contains('\u{2714}');
    let header = prompt.first().filter(|h| h.contains(" \u{00b7} ") || h.starts_with("Ask") || is_tabs(h))
        .map(|h| h.trim_matches(['\u{2190}', '\u{2192}', ' ']).to_string());
    let question = prompt.iter().skip(usize::from(header.is_some())).cloned().collect::<Vec<_>>().join(" ");
    let complete = options.first().is_some_and(|o| o.0 == 1)
        && options.windows(2).all(|w| w[1].0 == w[0].0 + 1);
    Some(json!({
        "source": "screen",
        "header": header,
        "question": question,
        "options": options.iter().map(|(n, l, d, _)| json!({"index": n, "label": l, "description": d})).collect::<Vec<_>>(),
        "selected": options.iter().find(|o| o.3).map(|o| o.0),
        "complete": complete,
    }))
}

/// The question a worker is waiting on, or None when no menu is on screen.
pub(crate) fn pending_question(name: &str, clean: &str, now: f64) -> Option<Value> {
    let mut q = parse_screen(clean)?;
    if let Some((at, input)) = recorded(name, now) {
        let screen: Vec<String> = q["options"].as_array().into_iter().flatten()
            .filter_map(|o| o["label"].as_str().map(str::to_string)).collect();
        // The recorded question whose options are the ones on screen.
        let hit = input["questions"].as_array().into_iter().flatten().find(|rq| {
            let labels: Vec<&str> = rq["options"].as_array().into_iter().flatten().filter_map(|o| o["label"].as_str()).collect();
            !labels.is_empty() && labels.iter().all(|l| screen.iter().any(|s| s == l || s.starts_with(l)))
        });
        if let Some(rq) = hit {
            let described: HashMap<&str, &str> = rq["options"].as_array().into_iter().flatten()
                .filter_map(|o| Some((o["label"].as_str()?, o["description"].as_str().unwrap_or(""))))
                .collect();
            if let Some(opts) = q["options"].as_array_mut() {
                for o in opts.iter_mut() {
                    let label = o["label"].as_str().unwrap_or("").to_string();
                    if let Some((_, d)) = described.iter().find(|(l, _)| label == **l || label.starts_with(**l)) {
                        o["description"] = json!(d);
                    }
                }
            }
            q["source"] = json!("hook");
            q["header"] = rq["header"].clone();
            q["question"] = rq["question"].clone();
            q["multi_select"] = rq["multiSelect"].clone();
            q["asked_at"] = json!(at as i64);
            q["questions_total"] = json!(input["questions"].as_array().map_or(0, Vec::len));
        }
    }
    q["answer"] = json!({
        "method": "POST", "path": format!("/api/sessions/{name}/answer"),
        "bodies": {"choose": {"option": "<index>"}, "free_text": {"text": "<words>"}, "cancel": {"cancel": true}},
        "returns": "effect (menu_closed, next_question, menu_still_open, cancelled), status and resumed, read from the pane after the keys",
    });
    Some(q)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MENU: &str = concat!(
        "\u{23fa} This turns on what you meant by \"done\".\n",
        "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n",
        "  Ask \u{00b7} Wingtip 85%\n",
        "\n",
        "  \u{2502} The annotations goal is built. Should this lane\n",
        "  \u{2502} also push Wingtip to 85%?\n",
        "  \u{276f} 1. Leave it to presales (Recommended)\n",
        "       Treat the annotations goal as done.\n",
        "    2. Push it here\n",
        "       Build the learned no-match flag in this lane.\n",
        "    3. Coordinate with presales\n",
        "       You relay to mxp-presales.\n",
        "    4. Type something else\n",
        "\n",
        "  \u{2191}/\u{2193} to navigate \u{00b7} Enter to select \u{00b7} Esc to cancel\n",
        "\u{2500}\u{2500}\u{2500}\u{2500} [amux receipts] Held so they would not wake you",
    );

    #[test]
    fn a_four_option_menu_reads_whole_with_the_ask_and_the_highlight() {
        let q = parse_screen(MENU).expect("a menu");
        let o = q["options"].as_array().unwrap();
        assert_eq!(o.len(), 4, "{q}");
        assert_eq!(o[0]["label"], "Leave it to presales (Recommended)");
        assert_eq!(o[0]["description"], "Treat the annotations goal as done.");
        assert_eq!(o[1]["label"], "Push it here");
        assert_eq!(o[3]["label"], "Type something else");
        assert_eq!(q["selected"], 1);
        assert_eq!(q["complete"], true);
        assert_eq!(q["header"], "Ask \u{00b7} Wingtip 85%");
        assert!(q["question"].as_str().unwrap().contains("also push Wingtip to 85%?"), "{q}");
    }

    #[test]
    fn a_tabbed_menu_with_a_rule_before_chat_about_this_reads_all_five_options() {
        let screen = concat!(
            "\u{23fa} Re-creating the worktree to land the two documents.\n",
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n",
            "\u{2190}  \u{2610} Terms  \u{2610} Format  \u{2714} Submit  \u{2192}\n",
            "\n",
            "\u{2502} For Moshe's one-pager, what commercial terms should replace the placeholder line?\n",
            "\n",
            "\u{276f} 1. Free until live (Recommended)\n",
            "     \"You don't pay for any month before Flawless runs on Mixpeek.\"\n",
            "  2. Credit Dec + Jan\n",
            "     \"If the checklist isn't signed off by Jan 15, December and January are credited.\"\n",
            "  3. No offer in the doc\n",
            "     Drop the line; you discuss money on the call yourself.\n",
            "  4. Type something.\n",
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n",
            "  5. Chat about this\n",
            "\n",
            "Enter to select \u{00b7} Tab/Arrow keys to navigate \u{00b7} Esc to cancel\n",
            "\u{2500}\u{2500}\u{2500}\u{2500} mxp-tailspin \u{2500}",
        );
        let q = parse_screen(screen).expect("a menu");
        let labels: Vec<&str> = q["options"].as_array().unwrap().iter().map(|o| o["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["Free until live (Recommended)", "Credit Dec + Jan", "No offer in the doc", "Type something.", "Chat about this"], "{q}");
        assert_eq!(q["complete"], true);
        assert_eq!(q["selected"], 1);
        assert_eq!(q["header"], "\u{2610} Terms  \u{2610} Format  \u{2714} Submit");
        assert!(q["question"].as_str().unwrap().starts_with("For Moshe's one-pager"), "{q}");
        assert!(q["options"][1]["description"].as_str().unwrap().contains("Jan 15"));
        assert_eq!(q["options"][3]["description"], "", "the rule is not option 4's description");
    }

    #[test]
    fn no_menu_and_a_menu_scrolled_above_new_output_read_as_none() {
        assert!(parse_screen("\u{276f} \n? for shortcuts").is_none());
        assert!(parse_screen(&format!("{MENU}\n\u{23fa} I picked option 1 and went on.")).is_none());
    }

    #[test]
    fn the_hook_record_supplies_full_descriptions_when_it_is_the_menu_on_screen() {
        let name = "pq-test-hook";
        record_ask(name, &json!({"questions": [{"header": "Wingtip 85%", "question": "Should this lane also push Wingtip to 85%?",
            "multiSelect": false, "options": [
                {"label": "Leave it to presales (Recommended)", "description": "Treat the annotations goal as done. mxp-presales takes it."},
                {"label": "Push it here", "description": "Build it here."},
                {"label": "Coordinate with presales", "description": "You relay."}]}]}));
        let q = pending_question(name, MENU, crate::config::now_f64()).unwrap();
        assert_eq!(q["source"], "hook");
        assert_eq!(q["question"], "Should this lane also push Wingtip to 85%?");
        assert_eq!(q["options"][0]["description"], "Treat the annotations goal as done. mxp-presales takes it.");
        assert_eq!(q["options"].as_array().unwrap().len(), 4, "the screen's own 'Type something else' stays");
        assert_eq!(q["answer"]["path"], format!("/api/sessions/{name}/answer"));
        // A different question on screen keeps the screen reading.
        record_ask(name, &json!({"questions": [{"question": "Other?", "options": [{"label": "A"}, {"label": "B"}]}]}));
        assert_eq!(pending_question(name, MENU, crate::config::now_f64()).unwrap()["source"], "screen");
    }

    /// A real terminal: a small program draws a Claude-style menu in a tmux
    /// pane and records what it received. `answer` must choose by option,
    /// answer in words and cancel, and report what the pane then shows.
    #[tokio::test]
    async fn answer_drives_a_real_menu_by_option_text_and_cancel() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let script = home.path().join("menu.sh");
        std::fs::write(&script, r#"sel=1
labels=("Alpha" "Beta" "Type something else")
draw() { clear; printf '  Ask \xc2\xb7 Test\n\n  \xe2\x94\x82 Pick one?\n'
  for i in 1 2 3; do if [ $i = $sel ]; then m='\xe2\x9d\xaf'; else m=' '; fi
    printf "  $m $i. ${labels[$((i-1))]}\n       about option $i\n"; done
  printf '\n  \xe2\x86\x91/\xe2\x86\x93 to navigate \xc2\xb7 Enter to select \xc2\xb7 Esc to cancel\n'; }
draw
while IFS= read -rsn1 k; do
  if [ "$k" = $'\e' ]; then read -rsn2 -t 1 r
    case "$r" in "[A"|"OA") [ $sel -gt 1 ] && sel=$((sel-1)); draw;; "[B"|"OB") [ $sel -lt 3 ] && sel=$((sel+1)); draw;; "") clear; echo "cancelled"; exec sleep 300;; esac
  elif [ -z "$k" ]; then clear; echo "chose $sel"; if [ $sel = 3 ]; then read -r line; echo "typed: $line"; fi; exec sleep 300; fi
done
"#).unwrap();
        struct Pane(String);
        impl Drop for Pane {
            fn drop(&mut self) {
                let st = crate::backend::tmux::session_target(&format!("amux-{}", self.0));
                let _ = std::process::Command::new("tmux").args(["kill-session", "-t", &st]).output();
            }
        }
        let start = |name: &str| {
            std::fs::write(home.path().join(format!("sessions/{name}.env")), "CC_PROVIDER=claude\n").unwrap();
            // A shell with the menu program as its child, as a worker's pane
            // is a shell with the CLI as its child.
            let out = std::process::Command::new("tmux")
                .args(["new-session", "-d", "-x", "120", "-y", "40", "-s", &format!("amux-{name}"), "-e", "LC_ALL=en_US.UTF-8", "/bin/sh"])
                .output().expect("tmux required");
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let pt = crate::backend::tmux::pane_target(&format!("amux-{name}"));
            let typed = std::process::Command::new("tmux")
                .args(["send-keys", "-t", &pt, &format!("bash {}", script.display()), "Enter"])
                .output().unwrap();
            assert!(typed.status.success());
            Pane(name.to_string())
        };
        let screen = |name: &str| {
            let pt = crate::backend::tmux::pane_target(&format!("amux-{name}"));
            let o = std::process::Command::new("tmux").args(["capture-pane", "-p", "-t", &pt]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).to_string()
        };
        let call = |name: String, body: Value| async move {
            let r = crate::api::session_verbs::answer_verb(&name, &body).await;
            let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            serde_json::from_slice::<Value>(&b).unwrap()
        };
        let id = std::process::id();
        let wait_menu = |name: String| async move {
            for _ in 0..50 {
                if parse_screen(&screen(&name)).is_some() { return; }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            panic!("the menu never drew: {}", screen(&name));
        };

        let a = format!("pq-opt-{id}");
        let _pa = start(&a);
        wait_menu(a.clone()).await;
        let q = parse_screen(&screen(&a)).unwrap();
        assert_eq!(q["options"].as_array().unwrap().len(), 3, "{q}");
        assert_eq!(q["selected"], 1);
        let r = call(a.clone(), json!({"option": 2})).await;
        assert_eq!(r["effect"], "menu_closed", "{r}");
        assert!(screen(&a).contains("chose 2"), "{}", screen(&a));
        assert_eq!(r["label"], "Beta");

        let b = format!("pq-text-{id}");
        let _pb = start(&b);
        wait_menu(b.clone()).await;
        let r = call(b.clone(), json!({"text": "use the held-out set"})).await;
        assert_eq!(r["option"], 3, "the free-text option: {r}");
        assert!(screen(&b).contains("chose 3") && screen(&b).contains("typed: use the held-out set"), "{}", screen(&b));

        let c = format!("pq-cancel-{id}");
        let _pc = start(&c);
        wait_menu(c.clone()).await;
        let r = call(c.clone(), json!({"cancel": true})).await;
        assert_eq!(r["effect"], "cancelled", "{r}");
        assert!(screen(&c).contains("cancelled"), "{}", screen(&c));

        let r = call(c.clone(), json!({"option": 1})).await;
        assert_eq!(r["code"], "no_pending_question", "no menu, no keys: {r}");
    }
}
