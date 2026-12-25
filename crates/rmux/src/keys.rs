//! tmux key names to the bytes a terminal sends.

/// None for a name that is not a key: tmux then types it as text.
pub fn bytes(k: &str, app_cursor: bool) -> Option<Vec<u8>> {
    let arrow = |c: char| format!("\x1b{}{c}", if app_cursor { 'O' } else { '[' }).into_bytes();
    let v: Vec<u8> = match k {
        "Enter" => b"\r".to_vec(),
        "Escape" => b"\x1b".to_vec(),
        "Tab" => b"\t".to_vec(),
        "BTab" => b"\x1b[Z".to_vec(),
        "Space" => b" ".to_vec(),
        "BSpace" => b"\x7f".to_vec(),
        "Up" => arrow('A'),
        "Down" => arrow('B'),
        "Right" => arrow('C'),
        "Left" => arrow('D'),
        "Home" => b"\x1b[1~".to_vec(),
        "End" => b"\x1b[4~".to_vec(),
        "IC" | "Insert" => b"\x1b[2~".to_vec(),
        "DC" | "Delete" => b"\x1b[3~".to_vec(),
        "PageUp" | "PPage" | "PgUp" => b"\x1b[5~".to_vec(),
        "PageDown" | "NPage" | "PgDn" => b"\x1b[6~".to_vec(),
        _ => {
            if let Some(n) = k.strip_prefix('F').and_then(|n| n.parse::<usize>().ok()) {
                const F: [&str; 12] = ["\x1bOP", "\x1bOQ", "\x1bOR", "\x1bOS", "\x1b[15~", "\x1b[17~", "\x1b[18~", "\x1b[19~", "\x1b[20~", "\x1b[21~", "\x1b[23~", "\x1b[24~"];
                return F.get(n.checked_sub(1)?).map(|s| s.as_bytes().to_vec());
            }
            if let Some(r) = k.strip_prefix("M-") {
                let mut v = vec![0x1b];
                v.extend(bytes(r, app_cursor).unwrap_or_else(|| r.as_bytes().to_vec()));
                return Some(v);
            }
            let c = k.strip_prefix("C-").or_else(|| k.strip_prefix('^'))?;
            let b = match c.as_bytes() {
                [b] => b.to_ascii_uppercase(),
                _ if c == "Space" => b'@',
                _ => return None,
            };
            if !(b'@'..=b'_').contains(&b) { return None }
            vec![b & 0x1f]
        }
    };
    Some(v)
}

/// tmux turns a pasted newline into a carriage return.
pub fn paste(text: &str, bracketed: bool) -> Vec<u8> {
    let body = text.replace('\n', "\r").into_bytes();
    if !bracketed {
        return body;
    }
    let mut v = b"\x1b[200~".to_vec();
    v.extend(body);
    v.extend(b"\x1b[201~");
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_are_tmux_names() {
        assert_eq!(bytes("C-c", false).unwrap(), [3]);
        assert_eq!(bytes("C-u", false).unwrap(), [0x15]);
        assert_eq!(bytes("Up", true).unwrap(), b"\x1bOA");
        assert_eq!(bytes("M-Enter", false).unwrap(), b"\x1b\r");
        assert_eq!(bytes("F5", false).unwrap(), b"\x1b[15~");
        assert!(bytes("F13", false).is_none() && bytes("hello", false).is_none() && bytes("C-", false).is_none());
        assert_eq!(paste("a\nb", true), b"\x1b[200~a\rb\x1b[201~");
    }
}
