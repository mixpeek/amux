//! Reads encoded pictures out of ffmpeg's FLV output.
//!
//! FLV is used because each tag says its own length first, so a picture is
//! known to be complete the moment its last byte arrives. A raw H.264 stream
//! only shows where a picture ends when the next one starts, which would cost
//! a whole frame of delay on every frame.

#[derive(Debug, PartialEq)]
pub enum Packet {
    /// avcC: what a decoder needs before the first picture.
    Config(Vec<u8>),
    /// One picture, length-prefixed NAL units.
    Frame { key: bool, data: Vec<u8> },
}

#[derive(Default)]
pub struct Reader {
    buf: Vec<u8>,
    started: bool,
}

const FILE_HEADER: usize = 9 + 4;
const TAG_HEADER: usize = 11;
const TRAILER: usize = 4;
/// No real picture is this large; a longer length means the stream is damaged.
const MAX_TAG: usize = 32 << 20;

impl Reader {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next whole packet, `Ok(None)` when more bytes are needed.
    pub fn next_packet(&mut self) -> Result<Option<Packet>, String> {
        loop {
            if !self.started {
                if self.buf.len() < FILE_HEADER {
                    return Ok(None);
                }
                if &self.buf[..3] != b"FLV" {
                    return Err("the encoder's output is not FLV".into());
                }
                self.buf.drain(..FILE_HEADER);
                self.started = true;
            }
            if self.buf.len() < TAG_HEADER {
                return Ok(None);
            }
            let len = u32::from_be_bytes([0, self.buf[1], self.buf[2], self.buf[3]]) as usize;
            if len > MAX_TAG {
                return Err(format!("a {len} byte picture is not possible"));
            }
            if self.buf.len() < TAG_HEADER + len + TRAILER {
                return Ok(None);
            }
            let kind = self.buf[0] & 0x1f;
            let body = &self.buf[TAG_HEADER..TAG_HEADER + len];
            let packet = match (kind, body) {
                (9, [first, 0, _, _, _, rest @ ..]) if first & 15 == 7 => Some(Packet::Config(rest.to_vec())),
                (9, [first, 1, _, _, _, rest @ ..]) if first & 15 == 7 && !rest.is_empty() => {
                    Some(Packet::Frame { key: first >> 4 == 1, data: rest.to_vec() })
                }
                _ => None, // metadata, end of sequence
            };
            self.buf.drain(..TAG_HEADER + len + TRAILER);
            if packet.is_some() {
                return Ok(packet);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut t = vec![kind];
        t.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        t.extend_from_slice(&[0; 7]);
        t.extend_from_slice(body);
        t.extend_from_slice(&((body.len() + 11) as u32).to_be_bytes());
        t
    }

    #[test]
    fn a_picture_is_complete_with_its_last_byte_and_metadata_is_skipped() {
        let mut stream = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        stream.extend(tag(18, b"meta"));
        stream.extend(tag(9, &[0x17, 0, 0, 0, 0, 1, 2, 3]));
        stream.extend(tag(9, &[0x17, 1, 0, 0, 0, 9, 9]));
        stream.extend(tag(9, &[0x27, 1, 0, 0, 0, 8]));
        let mut r = Reader::default();
        let (mut out, mut at) = (vec![], vec![]);
        for (i, b) in stream.iter().enumerate() {
            r.push(&[*b]);
            while let Some(p) = r.next_packet().unwrap() {
                out.push(p);
                at.push(i + 1);
            }
        }
        assert_eq!(out, [
            Packet::Config(vec![1, 2, 3]),
            Packet::Frame { key: true, data: vec![9, 9] },
            Packet::Frame { key: false, data: vec![8] },
        ]);
        assert_eq!(*at.last().unwrap(), stream.len());
    }

    #[test]
    fn something_else_is_refused() {
        let mut r = Reader::default();
        r.push(b"<html>not a video</html>");
        assert!(r.next_packet().is_err());
    }
}
