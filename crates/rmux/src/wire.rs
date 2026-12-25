//! One frame each way: a status byte, a little-endian length, the bytes.
use std::io::{Error, ErrorKind, Read, Result, Write};

const MAX: usize = 64 << 20;

pub fn send(w: &mut impl Write, status: u8, body: &[u8]) -> Result<()> {
    let mut b = Vec::with_capacity(5 + body.len());
    b.push(status);
    b.extend((body.len() as u32).to_le_bytes());
    b.extend(body);
    w.write_all(&b)
}

pub fn recv(r: &mut impl Read) -> Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 5];
    r.read_exact(&mut h)?;
    let n = u32::from_le_bytes([h[1], h[2], h[3], h[4]]) as usize;
    if n > MAX {
        return Err(Error::new(ErrorKind::InvalidData, "frame over 64 MB"));
    }
    let mut b = vec![0; n];
    r.read_exact(&mut b)?;
    Ok((h[0], b))
}

/// Arguments hold any byte but NUL, newlines included (tmux control mode cannot).
pub fn join(args: &[&str]) -> Vec<u8> {
    args.join("\0").into_bytes()
}

pub fn split(b: &[u8]) -> Vec<String> {
    b.split(|c| *c == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect()
}
