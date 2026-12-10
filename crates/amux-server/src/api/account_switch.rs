//! Claude Code's "This session belongs to another account" dialog (ethos D2,
//! owner request 2026-12-09, AF-1747).
//!
//! `scripts/claude-rotate.py` switches the one machine-wide Claude login. Claude
//! Code then refuses the next prompt in every session started under the old
//! account and shows:
//!
//! ```text
//! This session belongs to another account
//! Started as a@x.com
//! Logged in as b@x.com
//!
//! ❯ Exit Claude Code
//!   Change login
//!   Copy to b@x.com and continue
//!   Continue, and don't ask again for a@x.com → b@x.com
//!
//! Enter to confirm · Esc to exit
//! ```
//!
//! The highlighted default is Exit, and the prompt that triggered it is held
//! ("so nothing was sent"). Every rotation froze every worker started under the
//! previous account until somebody answered (gainz, 2026-12-09 16:45). Choosing
//! either continue option opens a second "Continue / Go Back" confirmation.
//!
//! This module only READS the frame. It never assumes an option's position:
//! the plan moves the highlight toward the option the policy names, one key at
//! a time, and [`next_step`] returns `Enter` only when the re-read frame shows
//! that exact option highlighted. Exit, Change login and Go Back are never a
//! target, so no reordering of the menu can make amux press Enter on them.

/// The policy, read once per answer from `AMUX_ACCOUNT_SWITCH_ACTION`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// "Continue, and don't ask again for A → B" (the default).
    Continue,
    /// "Copy to B and continue" (moves the lane to a new conversation).
    Copy,
    /// Leave the dialog for a human.
    Off,
}

impl Action {
    pub fn parse(v: Option<&str>) -> Action {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("continue") => Action::Continue,
            Some("copy") => Action::Copy,
            // "off" and anything unrecognised: a typo must not press keys.
            _ => Action::Off,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Continue => "continue",
            Action::Copy => "copy",
            Action::Off => "off",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opt {
    Exit,
    ChangeLogin,
    CopyAndContinue,
    ContinueDontAsk,
    Continue,
    GoBack,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The first menu (Exit / Change login / Copy / Continue, don't ask).
    Choose,
    /// "Continue this session as B?" after choosing Continue, don't ask.
    ConfirmContinue,
    /// "Copy this session to B?" after choosing Copy.
    ConfirmCopy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    pub stage: Stage,
    pub from: String,
    pub to: String,
    /// The options in rendered order.
    pub options: Vec<Opt>,
    /// Index into `options` of the highlighted row, if one is marked.
    pub highlighted: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Press this arrow key once, then re-read the frame.
    Key(&'static str),
    /// The highlighted row is the target: press Enter.
    Enter,
    /// Do not touch the pane (policy off, or the frame is not one this
    /// policy has an answer for).
    Leave(&'static str),
}

const MARKERS: [char; 3] = ['\u{276f}', '>', '\u{203a}'];

fn normalize(line: &str) -> String {
    line.trim().to_lowercase().replace('\u{2019}', "'")
}

/// (option, highlighted) for one rendered row, or None for prose.
fn option_of(line: &str) -> Option<(Opt, bool)> {
    let mut s = normalize(line);
    let highlighted = s.starts_with(MARKERS);
    if highlighted {
        s = s.trim_start_matches(MARKERS).trim_start().to_string();
    }
    // Tolerate a numbered rendering ("1. Exit Claude Code").
    if let Some(rest) = s
        .split_once(". ")
        .filter(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        .map(|(_, r)| r.to_string())
    {
        s = rest;
    }
    let opt = if s == "exit claude code" {
        Opt::Exit
    } else if s == "change login" {
        Opt::ChangeLogin
    } else if s.starts_with("copy to ") && !s.ends_with('?') {
        Opt::CopyAndContinue
    } else if s.starts_with("continue, and don't ask again") {
        Opt::ContinueDontAsk
    } else if s == "continue" {
        Opt::Continue
    } else if s == "go back" {
        Opt::GoBack
    } else {
        return None;
    };
    Some((opt, highlighted))
}

fn email_after(line: &str, prefix: &str) -> Option<String> {
    let rest = line.strip_prefix(prefix)?;
    let word = rest.split_whitespace().next()?;
    let word = word.trim_end_matches(['?', '.', ',']);
    word.contains('@').then(|| word.to_string())
}

/// Read the account dialog from a live frame. None when it is not on screen.
///
/// Anchored three ways, because this decides whether amux presses keys: the
/// stage header, the option rows that follow it, and the "enter to confirm"
/// footer within the last few non-empty lines (the dialog is the live bottom
/// of the frame; the transcript notice "This session belongs to another
/// account, so nothing was sent" in scrollback has no options under it).
pub fn parse(raw: &str) -> Option<Prompt> {
    let clean = crate::backend::adapter::strip_ansi(raw);
    let lines: Vec<String> = clean
        .lines()
        .map(normalize)
        .filter(|l| !l.is_empty())
        .collect();
    let footer = lines
        .iter()
        .rposition(|l| l.starts_with("enter to confirm"))?;
    if footer + 8 < lines.len() {
        return None;
    }
    let (header, stage) = lines[..footer]
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, l)| {
            if l == "this session belongs to another account" {
                Some((i, Stage::Choose))
            } else if l.starts_with("continue this session as ") {
                Some((i, Stage::ConfirmContinue))
            } else if l.starts_with("copy this session to ") {
                Some((i, Stage::ConfirmCopy))
            } else {
                None
            }
        })?;
    let mut from = String::new();
    let mut to = String::new();
    let mut options = Vec::new();
    let mut highlighted = None;
    for l in &lines[header..footer] {
        if let Some(e) = email_after(l, "started as ") {
            from = e;
        }
        if let Some(e) = email_after(l, "logged in as ") {
            to = e;
        }
        if let Some(e) = email_after(l, "continue this session as ")
            .or_else(|| email_after(l, "copy this session to "))
        {
            to = e;
        }
        if let Some(e) = l
            .find("sessions started as ")
            .and_then(|i| email_after(&l[i..], "sessions started as "))
        {
            from = e;
        }
        if let Some((opt, hl)) = option_of(l) {
            if hl {
                highlighted = Some(options.len());
            }
            options.push(opt);
        }
    }
    let complete = match stage {
        Stage::Choose => {
            options.contains(&Opt::Exit)
                && (options.contains(&Opt::ContinueDontAsk)
                    || options.contains(&Opt::CopyAndContinue))
        }
        Stage::ConfirmContinue | Stage::ConfirmCopy => {
            options.contains(&Opt::Continue) && options.contains(&Opt::GoBack)
        }
    };
    complete.then_some(Prompt {
        stage,
        from,
        to,
        options,
        highlighted,
    })
}

/// The option this policy selects at this stage. None means the frame is not
/// one this policy answers (a confirmation for the OTHER choice is a human's).
pub fn target(stage: Stage, action: Action) -> Option<Opt> {
    match (stage, action) {
        (_, Action::Off) => None,
        (Stage::Choose, Action::Continue) => Some(Opt::ContinueDontAsk),
        (Stage::Choose, Action::Copy) => Some(Opt::CopyAndContinue),
        (Stage::ConfirmContinue, Action::Continue) => Some(Opt::Continue),
        (Stage::ConfirmCopy, Action::Copy) => Some(Opt::Continue),
        _ => None,
    }
}

/// The one key to press next, decided from what is rendered now.
pub fn next_step(p: &Prompt, action: Action) -> Step {
    if action == Action::Off {
        return Step::Leave("policy_off");
    }
    let Some(want) = target(p.stage, action) else {
        return Step::Leave("confirmation_for_another_choice");
    };
    // Belt and braces: these are never a target, whatever `target` says.
    if matches!(want, Opt::Exit | Opt::ChangeLogin | Opt::GoBack) {
        return Step::Leave("target_is_unsafe");
    }
    let Some(at) = p.options.iter().position(|o| *o == want) else {
        return Step::Leave("target_not_rendered");
    };
    let Some(hl) = p.highlighted else {
        return Step::Leave("no_highlight");
    };
    match hl.cmp(&at) {
        std::cmp::Ordering::Equal => Step::Enter,
        std::cmp::Ordering::Less => Step::Key("Down"),
        std::cmp::Ordering::Greater => Step::Key("Up"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "ethan@usemixpeek.com";
    const B: &str = "ethan@mixpeekvectors.com";

    /// The menu as gainz rendered it on 2026-12-09, highlight on Exit.
    fn choose(order: &[(&str, bool)]) -> String {
        let mut s = String::from(
            "  ⎿  Updated workout/progress.md +1 -1\n\n\
             This session belongs to another account\n\
             Started as ethan@usemixpeek.com\n\
             Logged in as ethan@mixpeekvectors.com\n\n",
        );
        for (row, hl) in order {
            s.push_str(if *hl { "❯ " } else { "  " });
            s.push_str(row);
            s.push('\n');
        }
        s.push_str("\nEnter to confirm · Esc to exit\n");
        s
    }

    const EXIT: &str = "Exit Claude Code";
    const LOGIN: &str = "Change login";
    const COPY: &str = "Copy to ethan@mixpeekvectors.com and continue";
    const CONT: &str =
        "Continue, and don't ask again for ethan@usemixpeek.com → ethan@mixpeekvectors.com";

    fn confirm(header: &str, continue_hl: bool) -> String {
        format!(
            "{header}\n\
             Continuing this conversation in a new account shares its history, including the files that Claude read, with that account. \
             You won't be asked again about sessions started as {A} while you're logged\nin as {B}.\n\n\
             {}Continue\n{}Go Back\n\nEnter to confirm · Esc to cancel\n",
            if continue_hl { "❯ " } else { "  " },
            if continue_hl { "  " } else { "❯ " },
        )
    }

    /// Drive the plan like the server does: apply each key to the fixture's
    /// highlight and re-read, until Enter. Returns the option Enter lands on.
    fn drive(mut rows: Vec<(&str, bool)>, action: Action) -> Option<Opt> {
        for _ in 0..10 {
            let p = parse(&choose(&rows)).expect("menu parses");
            match next_step(&p, action) {
                Step::Enter => return Some(p.options[p.highlighted.unwrap()]),
                Step::Leave(_) => return None,
                Step::Key(k) => {
                    let at = rows.iter().position(|r| r.1).unwrap();
                    let to = if k == "Down" {
                        (at + 1).min(rows.len() - 1)
                    } else {
                        at.saturating_sub(1)
                    };
                    rows[at].1 = false;
                    rows[to].1 = true;
                }
            }
        }
        panic!("plan did not converge");
    }

    #[test]
    fn account_switch_parses_the_gainz_menu() {
        let p = parse(&choose(&[
            (EXIT, true),
            (LOGIN, false),
            (COPY, false),
            (CONT, false),
        ]))
        .unwrap();
        assert_eq!(p.stage, Stage::Choose);
        assert_eq!((p.from.as_str(), p.to.as_str()), (A, B));
        assert_eq!(
            p.options,
            vec![
                Opt::Exit,
                Opt::ChangeLogin,
                Opt::CopyAndContinue,
                Opt::ContinueDontAsk
            ]
        );
        assert_eq!(p.highlighted, Some(0));
    }

    #[test]
    fn account_switch_continue_selects_dont_ask_again_never_exit() {
        let got = drive(
            vec![(EXIT, true), (LOGIN, false), (COPY, false), (CONT, false)],
            Action::Continue,
        );
        assert_eq!(got, Some(Opt::ContinueDontAsk));
    }

    #[test]
    fn account_switch_copy_selects_copy_never_exit() {
        let got = drive(
            vec![(EXIT, true), (LOGIN, false), (COPY, false), (CONT, false)],
            Action::Copy,
        );
        assert_eq!(got, Some(Opt::CopyAndContinue));
    }

    #[test]
    fn account_switch_reordered_menu_still_selects_by_text() {
        // Exit moved below the target and the highlight starts past it: a
        // fixed "press Down three times" would land on Exit here.
        let rows = vec![(CONT, false), (COPY, false), (LOGIN, false), (EXIT, true)];
        assert_eq!(
            drive(rows.clone(), Action::Continue),
            Some(Opt::ContinueDontAsk)
        );
        assert_eq!(drive(rows, Action::Copy), Some(Opt::CopyAndContinue));
        // Numbered rows parse the same way.
        let numbered = vec![
            ("1. Exit Claude Code", true),
            ("2. Change login", false),
            ("3. Continue, and don't ask again for a → b", false),
        ];
        assert_eq!(
            drive(numbered, Action::Continue),
            Some(Opt::ContinueDontAsk)
        );
    }

    #[test]
    fn account_switch_never_enters_on_exit_in_any_start_position() {
        let base = [EXIT, LOGIN, COPY, CONT];
        for action in [Action::Continue, Action::Copy] {
            for start in 0..base.len() {
                let rows: Vec<_> = base
                    .iter()
                    .enumerate()
                    .map(|(i, r)| (*r, i == start))
                    .collect();
                let got = drive(rows, action);
                assert!(
                    !matches!(got, Some(Opt::Exit | Opt::ChangeLogin | Opt::GoBack)),
                    "{action:?} from {start}: {got:?}"
                );
                assert!(got.is_some(), "{action:?} from {start} answered nothing");
            }
        }
    }

    #[test]
    fn account_switch_off_leaves_it() {
        let p = parse(&choose(&[
            (EXIT, true),
            (LOGIN, false),
            (COPY, false),
            (CONT, false),
        ]))
        .unwrap();
        assert_eq!(next_step(&p, Action::Off), Step::Leave("policy_off"));
        assert_eq!(Action::parse(Some("off")), Action::Off);
        assert_eq!(
            Action::parse(Some("bogus")),
            Action::Off,
            "a typo must not press keys"
        );
        assert_eq!(Action::parse(None), Action::Continue, "default is continue");
        assert_eq!(Action::parse(Some(" Copy ")), Action::Copy);
    }

    #[test]
    fn account_switch_no_highlight_or_missing_target_leaves_it() {
        let p = parse(&choose(&[
            (EXIT, false),
            (LOGIN, false),
            (COPY, false),
            (CONT, false),
        ]))
        .unwrap();
        assert_eq!(next_step(&p, Action::Continue), Step::Leave("no_highlight"));
        let p = parse(&choose(&[(EXIT, true), (LOGIN, false), (COPY, false)])).unwrap();
        assert_eq!(
            next_step(&p, Action::Continue),
            Step::Leave("target_not_rendered")
        );
    }

    #[test]
    fn account_switch_confirmation_selects_continue_never_go_back() {
        let hdr = format!("Continue this session as {B}?");
        let p = parse(&confirm(&hdr, false)).unwrap();
        assert_eq!(p.stage, Stage::ConfirmContinue);
        assert_eq!((p.from.as_str(), p.to.as_str()), (A, B));
        assert_eq!(next_step(&p, Action::Continue), Step::Key("Up"));
        let p = parse(&confirm(&hdr, true)).unwrap();
        assert_eq!(next_step(&p, Action::Continue), Step::Enter);
        // A confirmation for the choice the policy did not make is a human's.
        assert_eq!(
            next_step(&p, Action::Copy),
            Step::Leave("confirmation_for_another_choice")
        );
        let copy = parse(&confirm(&format!("Copy this session to {B}?"), true)).unwrap();
        assert_eq!(copy.stage, Stage::ConfirmCopy);
        assert_eq!(next_step(&copy, Action::Copy), Step::Enter);
        assert_eq!(
            next_step(&copy, Action::Continue),
            Step::Leave("confirmation_for_another_choice")
        );
    }

    #[test]
    fn account_switch_ignores_the_transcript_notice_and_prose() {
        let notice = "∷ This session belongs to another account, so nothing was sent. Send a message to choose which account to use.\n\
                      ❯ \n────\n mixpeekvectors · wk 92%\n";
        assert!(parse(notice).is_none());
        // The menu scrolled far above a live composer is not the live frame.
        let mut stale = choose(&[(EXIT, true), (LOGIN, false), (COPY, false), (CONT, false)]);
        for i in 0..12 {
            stale.push_str(&format!("⏺ later output line {i}\n"));
        }
        assert!(parse(&stale).is_none());
        assert!(parse("").is_none());
    }

    /// The dialog reads as a picker, so the send path's `waiting` branch (where
    /// the rate-limit and resume-mode answers live) reaches it, and it reads as
    /// a typed draft, which is why the held-draft watcher must check it first.
    #[test]
    fn account_switch_reaches_the_send_paths_that_answer_it() {
        let menu = choose(&[(EXIT, true), (LOGIN, false), (COPY, false), (CONT, false)]);
        assert_eq!(
            crate::api::session_verbs::detect_claude_status(&menu),
            "waiting"
        );
        let src = include_str!("session_verbs.rs");
        for site in [
            r#"answer_account_switch_prompt(Some(state), name, &pane, "send")"#,
            r#"answer_account_switch_prompt(Some(state), name, &pane, "sweep")"#,
            r#"answer_account_switch_prompt(None, &name, &raw, "held_draft")"#,
        ] {
            assert_eq!(src.matches(site).count(), 1, "call site missing: {site}");
        }
        // The watcher answers BEFORE its human-draft verdict, or it gives up
        // on the held message as gainz's did.
        let w = &src[src.find("fn spawn_direct_draft_idle_submit(").unwrap()..];
        let answer = w.find(r#""held_draft").await"#).unwrap();
        let human = w.find(r#"break "direct_draft_changed_by_human""#).unwrap();
        assert!(answer < human);
        for verdict in [
            "claude_account_switch_answered",
            "claude_account_switch_left",
        ] {
            assert!(src.contains(verdict), "verdict {verdict} is not logged");
        }
    }
}
