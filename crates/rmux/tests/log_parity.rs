//! The log a terminal writes is, byte for byte, what tmux's `pipe-pane` writer
//! wrote: `data/pipe_pane_writer.py` is that program, kept only for this test.
use rmux::log::Log;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

fn both(input: &[u8], chunk: impl Fn(usize) -> usize, max: u64) -> [(Vec<u8>, Option<Vec<u8>>); 2] {
    let d = std::env::temp_dir().join(format!("amux-log-parity-{}-{}", std::process::id(), input.len() as u64 * 31 + max));
    std::fs::create_dir_all(&d).unwrap();
    let (a, b) = (d.join("py"), d.join("rs"));
    let writer = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/pipe_pane_writer.py");
    let mut p = Command::new("python3").arg(writer).arg(&a).args([&max.to_string(), "0", "600000"]).stdin(Stdio::piped()).spawn().unwrap();
    p.stdin.take().unwrap().write_all(input).unwrap();
    assert!(p.wait().unwrap().success());
    let mut l = Log::open(b.clone(), max, false, Duration::from_secs(600)).unwrap();
    let (mut i, mut k) = (0, 0);
    while i < input.len() {
        let n = chunk(k).clamp(1, input.len() - i);
        l.feed(&input[i..i + n]).unwrap();
        (i, k) = (i + n, k + 1);
    }
    l.finish().unwrap();
    let out = [&a, &b].map(|f| (std::fs::read(f).unwrap(), std::fs::read(format!("{}.1", f.display())).ok()));
    std::fs::remove_dir_all(&d).unwrap();
    out
}

fn sequences() -> Vec<u8> {
    let mut v = Vec::new();
    v.extend(b"\x1b[31mred\x1b[0m   x\r\nred x\r\n\x1b]0;title\x07next\x1b[5Cend\n\x1b]8;;http://a\x1b\\link\x1b]8;;\x1b\\\n");
    v.extend("same\rsame\rsame\r\n  \t \n\u{6f22}\u{5b57}  \u{1f389}\n\x1b(0lqk\x1b(B\n\x1b[2Aup\x1b[Kx\x07\x08\nlone\r".as_bytes());
    for i in 0..400 { v.extend(format!("\x1b[{};1H\x1b[2Kspinner {}   working\r", i % 50, i % 7).bytes()); }
    v.extend(b"unfinished \x1b[");
    v
}

#[test]
fn a_recorded_claude_session_and_awkward_sequences_give_the_same_log() {
    for input in [include_bytes!("data/claude.raw").to_vec(), sequences()] {
        for size in [1usize, 7, 4096, 1 << 20] {
            let [py, rs] = both(&input, |k| 1 + (k * 7919) % size, 0);
            assert!(!py.0.is_empty());
            assert_eq!(String::from_utf8_lossy(&py.0), String::from_utf8_lossy(&rs.0), "chunks up to {size}");
        }
    }
}

#[test]
fn it_rolls_at_the_same_size() {
    let line: Vec<u8> = (0..300).flat_map(|i| format!("row {i} of plain text\n").into_bytes()).collect();
    let [py, rs] = both(&line, |_| 100, 4000);
    let cut = |b: &[u8]| String::from_utf8_lossy(b).lines().filter(|l| !l.starts_with("=== amux log rotated")).map(String::from).collect::<Vec<_>>();
    assert_eq!(cut(&py.0), cut(&rs.0));
    assert_eq!(cut(&py.1.unwrap()), cut(&rs.1.unwrap()));
}
