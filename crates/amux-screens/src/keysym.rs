//! Browser key names (KeyboardEvent.key) as X11 keysyms.

pub fn of(key: &str) -> Option<u32> {
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Some(of_char(c));
    }
    Some(match key {
        "Enter" => 0xff0d, "Tab" => 0xff09, "Backspace" => 0xff08, "Escape" => 0xff1b, "Delete" => 0xffff,
        "ArrowLeft" => 0xff51, "ArrowUp" => 0xff52, "ArrowRight" => 0xff53, "ArrowDown" => 0xff54,
        "Home" => 0xff50, "End" => 0xff57, "PageUp" => 0xff55, "PageDown" => 0xff56, "Insert" => 0xff63,
        "Shift" => 0xffe1, "Control" => 0xffe3, "Alt" => 0xffe9, "Meta" => 0xffeb, "AltGraph" => 0xfe03,
        "CapsLock" => 0xffe5, "ContextMenu" => 0xff67, "PrintScreen" => 0xff61, "Pause" => 0xff13,
        "AudioVolumeMute" => 0x1008_ff12, "AudioVolumeDown" => 0x1008_ff11, "AudioVolumeUp" => 0x1008_ff13,
        _ => {
            let n: u32 = key.strip_prefix('F')?.parse().ok()?;
            (1..=24).contains(&n).then_some(0xffbd + n)?
        }
    })
}

pub fn of_char(c: char) -> u32 {
    match c as u32 {
        0x0a | 0x0d => 0xff0d,
        0x09 => 0xff09,
        0x08 => 0xff08,
        n @ (0x20..=0x7e | 0xa0..=0xff) => n,
        n => 0x0100_0000 | n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_and_characters() {
        assert_eq!((of("a"), of("Enter"), of("F1"), of("F12")), (Some(0x61), Some(0xff0d), Some(0xffbe), Some(0xffc9)));
        assert_eq!((of("é"), of("€"), of("\n")), (Some(0xe9), Some(0x0100_20ac), Some(0xff0d)));
        assert_eq!((of("Dead"), of("F99"), of("Unidentified")), (None, None, None));
    }
}
