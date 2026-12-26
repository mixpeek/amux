//! No output may take a terminal down: random bytes, random sequences, sizes down
//! to one cell, and a size that changes under them. A failure prints its seed.
use rmux::host::{rewrap, Asks};

struct Rng(u64);
impl Rng {
    fn n(&mut self, max: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % max
    }
}

fn piece(r: &mut Rng) -> Vec<u8> {
    match r.n(10) {
        0..=2 => (0..r.n(40)).map(|_| r.n(256) as u8).collect(),
        3 | 4 => ["a", "hello world", "\u{6f22}\u{5b57}", "\u{1f389}", "e\u{301}", "\u{200d}", "\t", "\r\n", "\n", "\r", "\x08"][r.n(11) as usize].repeat(r.n(30) as usize + 1).into_bytes(),
        5..=7 => {
            let last = b"@ABCDEFGHJKLMPSTXZ`bdfhlmrsu"[r.n(28) as usize] as char;
            let mark = ["", "", "", "?", ">"][r.n(5) as usize];
            let nums = [0, 1, 2, 3, 7, 25, 47, 80, 999, 1049, 1047, 65535, 70000];
            let p: Vec<String> = (0..r.n(4)).map(|_| nums[r.n(13) as usize].to_string()).collect();
            format!("\x1b[{mark}{}{last}", p.join(";")).into_bytes()
        }
        8 => ["\x1b7", "\x1b8", "\x1bM", "\x1bD", "\x1bE", "\x1bc", "\x1b[r", "\x1b[?1049h", "\x1b[?1049l", "\x1b[?7l", "\x1b[?7h", "\x1b[2J", "\x1b[3J"][r.n(13) as usize].into(),
        _ => format!("\x1b[{};{}r\x1b[{};{}H", r.n(60), r.n(60), r.n(60), r.n(300)).into_bytes(),
    }
}

#[test]
fn nothing_a_program_prints_can_end_its_terminal() {
    let runs: u64 = std::env::var("RMUX_TORTURE").ok().and_then(|v| v.parse().ok()).unwrap_or(1500);
    let sizes: [(u16, u16); 7] = [(1, 1), (1, 2), (2, 1), (2, 3), (5, 9), (24, 80), (50, 220)];
    for seed in 1..=runs {
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let (rows, cols) = sizes[r.n(7) as usize];
        let mut p = vt100::Parser::new_with_callbacks(rows, cols, 200, Asks::default());
        for _ in 0..120 {
            let b = piece(&mut r);
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                p.process(&b);
                if r.n(12) == 0 {
                    let (rows, cols) = sizes[r.n(7) as usize];
                    if p.screen().alternate_screen() || p.screen().size().1 == cols { p.screen_mut().set_size(rows, cols); } else { rewrap(&mut p, rows, cols, 200); }
                }
                let s = p.screen();
                let (h, w) = s.size();
                for i in 0..h {
                    let (bytes, used) = s.line(i);
                    assert!(std::str::from_utf8(&bytes).is_ok() && used <= w, "row {i}");
                }
                let (y, x) = s.cursor_position();
                assert!(y < h && x <= w, "cursor {y},{x} in {h}x{w}");
                assert!(s.history().len() <= 200);
                let _ = s.state_formatted();
            }));
            assert!(ok.is_ok(), "seed {seed}, input {:?}", String::from_utf8_lossy(&b));
        }
    }
}

/// On a full disk stderr cannot be written, and `eprintln!` panics: that ended the thread
/// that reads the worker, and its terminal stood still for good. `rmux::say!` does not.
#[test]
fn nothing_here_can_panic_by_reporting_a_problem() {
    let mut n = 0;
    for f in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap().flatten() {
        let text = std::fs::read_to_string(f.path()).unwrap();
        let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
        for (i, l) in code.lines().enumerate().filter(|(_, l)| !l.trim_start().starts_with("//")) {
            assert!(!l.contains("eprintln!("), "{}:{}: use say!", f.path().display(), i + 1);
        }
        n += 1;
    }
    assert!(n > 5, "read {n} files");
}
