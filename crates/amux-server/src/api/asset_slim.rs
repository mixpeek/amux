//! What a browser is sent for `app.js` and `app.css`: the same code without
//! its comments, in ASCII, on the same line numbers.
//!
//! WHY (measured 2026-12-26). app.js is 6.4 MB, 1.2 MB of it comments, and
//! every tab keeps the text it was given for as long as it is open. A script
//! holding one character outside Latin-1 (an ellipsis, an emoji) is kept in
//! two bytes a character, so each tab held 12.7 MB of source before it ran.
//! Without comments and in ASCII, a tab's JS heap fell from 74 MB to 49 MB and
//! the download by a third.
//!
//! Every newline is kept, so a line number in an error report is still the
//! line in the repository.
//!
//! The comments come from a real parser. Telling a regular expression from a
//! division by hand is the mistake that would break the whole dashboard, and
//! anything this cannot do safely returns `None`: the caller sends the file
//! as it is written.

use oxc_allocator::Allocator;
use oxc_ast::ast::TaggedTemplateExpression;
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::SourceType;

/// Spans a character may not be rewritten in: `String.raw` shows the text as
/// typed, so an escape there would change the string.
#[derive(Default)]
struct RawText(Vec<(usize, usize)>);

impl<'a> Visit<'a> for RawText {
    fn visit_tagged_template_expression(&mut self, it: &TaggedTemplateExpression<'a>) {
        for q in &it.quasi.quasis {
            self.0.push((q.span.start as usize, q.span.end as usize));
        }
        walk::walk_tagged_template_expression(self, it);
    }
}

pub(crate) struct Slim {
    pub code: String,
    /// Characters left as they are because only `String.raw` text holds them.
    /// One is enough to double what a tab keeps.
    pub kept_wide: usize,
}

pub(crate) fn js(src: &str, module: bool) -> Option<Slim> {
    let allocator = Allocator::default();
    let kind = if module { SourceType::mjs() } else { SourceType::cjs() };
    let parsed = Parser::new(&allocator, src, kind).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return None;
    }
    let mut raw = RawText::default();
    raw.visit_program(&parsed.program);
    raw.0.sort_unstable();
    let mut out = String::with_capacity(src.len());
    let (mut at, mut kept_wide) = (0usize, 0usize);
    for c in &parsed.program.comments {
        let (start, end) = (c.span.start as usize, c.span.end as usize);
        if start < at || end > src.len() {
            return None;
        }
        copy(src, at, start, &raw.0, &mut out, &mut kept_wide)?;
        blank(&src[start..end], &mut out);
        at = end;
    }
    copy(src, at, src.len(), &raw.0, &mut out, &mut kept_wide)?;
    Some(Slim { code: out, kept_wide })
}

/// A comment's stand-in: its newlines, or one space, which keeps the tokens on
/// either side of it apart.
fn blank(comment: &str, out: &mut String) {
    // Spaces before a comment that ends its line go with it.
    while out.ends_with([' ', '\t']) {
        out.pop();
    }
    let lines = comment.matches('\n').count();
    if lines == 0 {
        out.push(' ');
    }
    out.extend(std::iter::repeat_n('\n', lines));
}

/// `src[from..to]` with every character outside ASCII written as its escape.
/// Outside comments those occur only in strings, templates and regular
/// expressions, where the escape means the same character.
fn copy(src: &str, from: usize, to: usize, raw: &[(usize, usize)], out: &mut String, kept_wide: &mut usize) -> Option<()> {
    for (i, ch) in src[from..to].char_indices() {
        if ch.is_ascii() {
            out.push(ch);
            continue;
        }
        let pos = from + i;
        let k = raw.partition_point(|&(s, _)| s <= pos);
        if k > 0 && pos < raw[k - 1].1 {
            *kept_wide += 1;
            out.push(ch);
            continue;
        }
        let slashes = out.bytes().rev().take_while(|&b| b == b'\\').count();
        if slashes % 2 == 1 {
            // `\…` is the character itself. A backslash before a line
            // separator joins two lines instead, and no escape says that.
            if matches!(ch, '\u{2028}' | '\u{2029}') {
                return None;
            }
            out.pop();
        }
        let mut units = [0u16; 2];
        for u in ch.encode_utf16(&mut units) {
            out.push_str(&format!("\\u{u:04x}"));
        }
    }
    Some(())
}

/// CSS without its comments, on the same lines. Strings and `url(...)` are
/// copied whole, since `/*` inside one is text.
pub(crate) fn css(src: &str) -> Option<String> {
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let (mut i, mut from) = (0usize, 0usize);
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'(' if i >= 3 && b[i - 3..i].eq_ignore_ascii_case(b"url") => {
                let open = b[i + 1..].iter().position(|c| !c.is_ascii_whitespace())? + i + 1;
                if matches!(b[open], b'"' | b'\'') {
                    i = open;
                } else {
                    i = b[open..].iter().position(|&c| c == b')')? + open;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = src[i + 2..].find("*/")? + i + 4;
                out.push_str(&src[from..i]);
                blank(&src[i..end], &mut out);
                i = end;
                from = end;
            }
            _ => i += 1,
        }
    }
    out.push_str(src.get(from..)?);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slim(s: &str) -> String {
        js(s, false).expect("parses").code
    }

    #[test]
    fn comments_go_and_every_line_stays_where_it_was() {
        let src = "a = 1; // one\n/* two\n three */ b = a /* x */ + 2;\n// four\nc = `// kept\n /* kept */`;\n";
        let out = slim(src);
        assert_eq!(out, "a = 1; \n\n b = a  + 2;\n \nc = `// kept\n /* kept */`;\n");
        // Code is on the line it was written on: equal line counts alone would
        // hide one line lost before it and one gained after.
        for code in ["a = 1;", "b = a", "+ 2;", "c = `// kept", "/* kept */`;"] {
            let at = |s: &str| s.lines().position(|l| l.contains(code));
            assert!(at(src).is_some(), "{code} is in the source");
            assert_eq!(at(&out), at(src), "{code} moved");
        }
        assert_eq!(out.matches('\n').count(), src.matches('\n').count());
    }

    #[test]
    fn a_regex_a_division_and_a_url_are_not_comments() {
        for src in ["x = /[/*]//2;", "x = a / b / c;", "u = 'https://a/b';", "r = /\\/\\*/.test(s);"] {
            assert_eq!(slim(src), src);
        }
    }

    #[test]
    fn a_wide_character_becomes_its_escape_and_means_the_same() {
        assert_eq!(slim("s = '\u{2026} \u{1f680}';"), "s = '\\u2026 \\ud83d\\ude80';");
        // An escaped character is the character; the backslash must not
        // swallow the escape that replaces it.
        assert_eq!(slim("s = '\\\u{2026}';"), "s = '\\u2026';");
        assert_eq!(slim("s = '\\\\\u{2026}';"), "s = '\\\\\\u2026';");
        assert_eq!(slim("r = /[\u{2026}]/u;"), "r = /[\\u2026]/u;");
    }

    #[test]
    fn raw_text_is_left_as_typed() {
        let s = js("s = String.raw`\u{2026}`; t = `\u{2026}`;", false).unwrap();
        assert_eq!(s.code, "s = String.raw`\u{2026}`; t = `\\u2026`;");
        assert_eq!(s.kept_wide, 1);
    }

    #[test]
    fn code_that_does_not_parse_is_sent_as_written() {
        assert!(js("a = ;", false).is_none());
    }

    #[test]
    fn css_loses_comments_only() {
        assert_eq!(css("a{b:c} /* x\n y */ d{e:f}").unwrap(), "a{b:c}\n d{e:f}");
        for src in ["a{content:'/* no */'}", "a{background:url(data:a/*b*/c)}", "a{background:url( \"x/*y*/z\" )}"] {
            assert_eq!(css(src).unwrap(), src);
        }
    }
}
