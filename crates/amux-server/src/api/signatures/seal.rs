//! The seal on a completed document: a PAdES digital signature (ETSI EN 319 142)
//! that any PDF reader can check. It shows whether a single byte changed after
//! everyone signed.
//!
//! Each amux seals with its own key, made on first use and kept in
//! `~/.amux/signatures/seal.key` (0600), so it works on any host with no outside
//! service. The certificate is self-issued: a reader reports the document as
//! unchanged and the issuer as unknown. An organization with a document-signing
//! certificate puts its own key and chain in its place (`AMUX_SIGN_SEAL_KEY`,
//! `AMUX_SIGN_SEAL_CERT`: PEM files, P-256 or RSA), and readers then show its name.
//!
//! The time comes from an RFC 3161 timestamp authority when one is set. It is sent
//! a hash and nothing else. With none, or when it does not answer, the document is
//! sealed without it and the record says so.

use super::pdf::{RANGE_HOLD, SEAL_BYTES};
use base64::Engine;
use ring::signature::{self as rs, KeyPair};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

type Res<T> = Result<T, String>;

const OID_DATA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x01];
const OID_SIGNED: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02];
const OID_CONTENT_TYPE: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x03];
const OID_DIGEST: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x04];
const OID_CERT_V2: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x10, 0x02, 0x2F];
const OID_TIMESTAMP: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x09, 0x10, 0x02, 0x0E];
const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
const OID_ECDSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
const OID_RSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B];

// ---------------------------------------------------------------------------
// DER, just enough
// ---------------------------------------------------------------------------

fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = body.len();
    if n < 128 {
        out.push(n as u8);
    } else {
        let b: Vec<u8> = n.to_be_bytes().into_iter().skip_while(|x| *x == 0).collect();
        out.push(0x80 | b.len() as u8);
        out.extend(b);
    }
    out.extend_from_slice(body);
    out
}
fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}
fn oid(o: &[u8]) -> Vec<u8> {
    tlv(6, o)
}
fn alg(o: &[u8], null: bool) -> Vec<u8> {
    seq(&[oid(o), if null { vec![5, 0] } else { vec![] }])
}

/// Tag, contents, the whole element, and what follows it.
type Element<'a> = (u8, &'a [u8], &'a [u8], &'a [u8]);

/// The first element of `b`.
fn read(b: &[u8]) -> Option<Element<'_>> {
    let (tag, first) = (*b.first()?, *b.get(1)? as usize);
    let (len, head) = if first < 128 {
        (first, 2)
    } else {
        let n = first & 0x7F;
        if n == 0 || n > 4 {
            return None;
        }
        (b.get(2..2 + n)?.iter().fold(0usize, |a, x| a << 8 | *x as usize), 2 + n)
    };
    let end = head.checked_add(len)?;
    Some((tag, b.get(head..end)?, b.get(..end)?, b.get(end..)?))
}
fn items(mut b: &[u8]) -> Vec<(u8, &[u8], &[u8])> {
    let mut v = Vec::new();
    while let Some((t, body, whole, rest)) = read(b) {
        v.push((t, body, whole));
        b = rest;
    }
    v
}

struct CertParts {
    serial: Vec<u8>,
    issuer: Vec<u8>,
    /// The key's algorithm and the public key itself.
    key_alg: Vec<u8>,
    key: Vec<u8>,
}

fn cert_parts(der: &[u8]) -> Option<CertParts> {
    let tbs = items(read(der)?.1).into_iter().next()?.1;
    let f = items(tbs);
    let i = usize::from(f.first()?.0 == 0xA0);
    let spki = items(f.get(i + 5)?.1);
    Some(CertParts {
        serial: f.get(i)?.2.to_vec(),
        issuer: f.get(i + 2)?.2.to_vec(),
        key_alg: items(spki.first()?.1).first()?.1.to_vec(),
        key: spki.get(1)?.1.get(1..)?.to_vec(),
    })
}

// ---------------------------------------------------------------------------
// The sealer
// ---------------------------------------------------------------------------

enum Key {
    P256(rs::EcdsaKeyPair),
    Rsa(rs::RsaKeyPair),
}

pub struct Sealer {
    key: Key,
    /// The seal's certificate first, then any issuers.
    chain: Vec<Vec<u8>>,
    pub own_certificate: bool,
}

pub fn dir(home: &Path) -> PathBuf {
    home.join("signatures")
}

fn pem_blocks(text: &str, label: &str) -> Vec<Vec<u8>> {
    let (a, b) = (format!("-----BEGIN {label}-----"), format!("-----END {label}-----"));
    text.split(&a).skip(1).filter_map(|t| t.split(&b).next())
        .filter_map(|t| base64::engine::general_purpose::STANDARD.decode(t.split_whitespace().collect::<String>()).ok()).collect()
}

/// Write a file only this account can read, by rename.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    make_private_dir(dir)?;
    let mut f = tempfile::Builder::new().prefix(".sig").tempfile_in(dir)?; // 0600 by tempfile
    f.write_all(bytes)?;
    f.as_file().sync_all()?;
    f.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The same, only when nothing is there yet: two first uses at once must end up
/// with one key.
pub fn write_private_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    make_private_dir(dir)?;
    let mut f = tempfile::Builder::new().prefix(".sig").tempfile_in(dir)?;
    f.write_all(bytes)?;
    f.as_file().sync_all()?;
    match f.persist_noclobber(path) {
        Err(e) if e.error.kind() != std::io::ErrorKind::AlreadyExists => Err(e.error),
        _ => Ok(()),
    }
}

pub fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

impl Sealer {
    /// The organization's own certificate when it has set one, else this amux's.
    pub fn load(home: &Path, org: &str, key_file: Option<&str>, cert_file: Option<&str>) -> Res<Sealer> {
        if let (Some(k), Some(c)) = (key_file, cert_file) {
            let key = std::fs::read_to_string(k).map_err(|e| format!("The seal key {k} could not be read: {e}"))?;
            let cert = std::fs::read_to_string(c).map_err(|e| format!("The seal certificate {c} could not be read: {e}"))?;
            return Sealer::from_pem(&key, &cert, true);
        }
        // One at a time: two first documents must not each make half of a pair.
        static MAKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = MAKING.lock().unwrap_or_else(|e| e.into_inner());
        let (kp, cp) = (dir(home).join("seal.key"), dir(home).join("seal.crt"));
        if !kp.exists() || !cp.exists() {
            let (key, cert) = make_certificate(org)?;
            write_private(&kp, key.as_bytes()).and_then(|()| write_private(&cp, cert.as_bytes())).map_err(|e| format!("The seal key could not be saved: {e}"))?;
            tracing::info!(verdict = "signature_seal_made", measured = true, n_considered = 1, "made this amux's document seal");
        }
        let read = |p: &Path| std::fs::read_to_string(p).map_err(|e| format!("{} could not be read: {e}", p.display()));
        Sealer::from_pem(&read(&kp)?, &read(&cp)?, false)
    }

    pub fn from_pem(key: &str, cert: &str, own: bool) -> Res<Sealer> {
        let der = pem_blocks(key, "PRIVATE KEY").into_iter().next()
            .ok_or("The seal key must be an unencrypted PKCS#8 PEM (\"BEGIN PRIVATE KEY\"). Convert it with: openssl pkcs8 -topk8 -nocrypt -in key.pem -out seal.key")?;
        let chain = pem_blocks(cert, "CERTIFICATE");
        let leaf = chain.first().and_then(|c| cert_parts(c)).ok_or("The seal certificate is not a PEM certificate.")?;
        let rng = ring::rand::SystemRandom::new();
        let key = match rs::EcdsaKeyPair::from_pkcs8(&rs::ECDSA_P256_SHA256_ASN1_SIGNING, &der, &rng) {
            Ok(k) => Key::P256(k),
            Err(_) => Key::Rsa(rs::RsaKeyPair::from_pkcs8(&der).map_err(|_| "The seal key must be P-256 or RSA (2048 bits or more).")?),
        };
        let public = match &key {
            Key::P256(k) => k.public_key().as_ref().to_vec(),
            Key::Rsa(k) => k.public_key().as_ref().to_vec(),
        };
        if public != leaf.key {
            return Err("The seal key and the seal certificate do not belong together.".into());
        }
        Ok(Sealer { key, chain, own_certificate: own })
    }

    /// SHA-256 of the certificate: what someone compares to know whose seal it is.
    pub fn fingerprint(&self) -> String {
        hex::encode(Sha256::digest(&self.chain[0]))
    }

    fn sign(&self, data: &[u8]) -> Res<Vec<u8>> {
        let rng = ring::rand::SystemRandom::new();
        match &self.key {
            Key::P256(k) => k.sign(&rng, data).map(|s| s.as_ref().to_vec()).map_err(|_| "The seal could not be made.".to_string()),
            Key::Rsa(k) => {
                let mut out = vec![0; k.public().modulus_len()];
                k.sign(&rs::RSA_PKCS1_SHA256, &rng, data, &mut out).map_err(|_| "The seal could not be made.".to_string())?;
                Ok(out)
            }
        }
    }

    /// The signed attributes over a document digest, and the signature on them.
    fn attributes(&self, digest: &[u8]) -> Vec<u8> {
        let cert_hash = Sha256::digest(&self.chain[0]);
        let mut set = [
            seq(&[oid(OID_CONTENT_TYPE), tlv(0x31, &oid(OID_DATA))]),
            seq(&[oid(OID_DIGEST), tlv(0x31, &tlv(4, digest))]),
            seq(&[oid(OID_CERT_V2), tlv(0x31, &seq(&[seq(&[seq(&[tlv(4, &cert_hash)])])]))]),
        ];
        set.sort(); // DER orders a SET OF by its encodings
        set.concat()
    }

    fn message(&self, attrs: &[u8], signature: &[u8], timestamp: Option<&[u8]>) -> Res<Vec<u8>> {
        let leaf = cert_parts(&self.chain[0]).ok_or("The seal certificate could not be read.")?;
        let sig_alg = match self.key { Key::P256(_) => alg(OID_ECDSA_SHA256, false), Key::Rsa(_) => alg(OID_RSA_SHA256, true) };
        let unsigned = timestamp.map(|t| tlv(0xA1, &seq(&[oid(OID_TIMESTAMP), tlv(0x31, t)]))).unwrap_or_default();
        let signer = seq(&[
            vec![2, 1, 1], seq(&[leaf.issuer, leaf.serial]), alg(OID_SHA256, false), tlv(0xA0, attrs), sig_alg, tlv(4, signature), unsigned,
        ]);
        let signed = seq(&[
            vec![2, 1, 1], tlv(0x31, &alg(OID_SHA256, false)), seq(&[oid(OID_DATA)]), tlv(0xA0, &self.chain.concat()), tlv(0x31, &signer),
        ]);
        Ok(seq(&[oid(OID_SIGNED), tlv(0xA0, &signed)]))
    }
}

/// A new P-256 key and a certificate for it: `(key PEM, certificate PEM)`.
fn make_certificate(org: &str) -> Res<(String, String)> {
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair as Rk, KeyUsagePurpose};
    let key = Rk::generate().map_err(|e| e.to_string())?;
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    let org = org.trim();
    dn.push(DnType::CommonName, if org.is_empty() { "amux document seal".to_string() } else { format!("{org} document seal") });
    if !org.is_empty() {
        dn.push(DnType::OrganizationName, org);
    }
    p.distinguished_name = dn;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::ContentCommitment];
    let cert = p.self_signed(&key).map_err(|e| e.to_string())?;
    Ok((key.serialize_pem(), cert.pem()))
}

// ---------------------------------------------------------------------------
// Sealing a file
// ---------------------------------------------------------------------------

/// A file laid out for its seal: everything but the seal itself is final.
pub struct Laid {
    bytes: Vec<u8>,
    /// Where the hex of the seal goes, between the angle brackets.
    slot: std::ops::Range<usize>,
    digest: Vec<u8>,
}

fn find(b: &[u8], what: &[u8], from: usize) -> Option<usize> {
    b.get(from..)?.windows(what.len()).position(|w| w == what).map(|i| i + from)
}

/// Fill in the byte range of a file `pdf::render` left a seal's place in.
pub fn lay_out(mut bytes: Vec<u8>) -> Res<Laid> {
    // The whole placeholder, and the last one in the file: an uploaded document
    // may hold the same digits, or this very text, earlier.
    let hold = RANGE_HOLD.to_string();
    let mark = format!("/ByteRange[0 {hold} {hold} {hold}]/Contents<");
    let at = bytes.windows(mark.len()).rposition(|w| w == mark.as_bytes()).ok_or("The document has no place for its seal.")?;
    let slot = at + mark.len()..at + mark.len() + SEAL_BYTES * 2;
    if bytes.get(slot.end) != Some(&b'>') || !bytes[slot.clone()].iter().all(|b| *b == b'0') {
        return Err("The document has no place for its seal.".into());
    }
    let width = hold.len();
    let first = at + "/ByteRange[0 ".len();
    for (i, r) in [slot.start - 1, slot.end + 1, bytes.len() - slot.end - 1].into_iter().enumerate() {
        let p = first + i * (width + 1);
        bytes[p..p + width].copy_from_slice(format!("{r:<width$}").as_bytes());
    }
    let mut h = Sha256::new();
    h.update(&bytes[..slot.start - 1]);
    h.update(&bytes[slot.end + 1..]);
    Ok(Laid { digest: h.finalize().to_vec(), bytes, slot })
}

pub struct Sealed {
    pub bytes: Vec<u8>,
    /// The time the timestamp authority put on it, when one did.
    pub timestamp: Option<String>,
    /// Why there is no trusted time, when one was asked for.
    pub timestamp_error: Option<String>,
}

/// Seal a laid-out file. `stamp` asks the timestamp authority about a hash.
pub async fn seal<F, Fut>(sealer: &Sealer, laid: Laid, stamp: Option<F>) -> Res<Sealed>
where
    F: FnOnce(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = Res<Vec<u8>>>,
{
    let attrs = sealer.attributes(&laid.digest);
    let signature = sealer.sign(&tlv(0x31, &attrs))?;
    let (mut token, mut why) = (None, None);
    if let Some(ask) = stamp {
        let hash = Sha256::digest(&signature).to_vec();
        match ask(hash.clone()).await.and_then(|t| check_token(&t, &hash).map(|at| (t, at))) {
            Ok(t) => token = Some(t),
            Err(e) => why = Some(e),
        }
    }
    let mut cms = sealer.message(&attrs, &signature, token.as_ref().map(|t| &t.0[..]))?;
    if cms.len() > SEAL_BYTES {
        cms = sealer.message(&attrs, &signature, None)?;
        why = Some("the timestamp was too large to store".into());
        token = None;
    }
    if cms.len() > SEAL_BYTES {
        return Err("The seal certificate chain is too large.".into());
    }
    let mut bytes = laid.bytes;
    let text = hex::encode_upper(&cms);
    bytes[laid.slot.start..laid.slot.start + text.len()].copy_from_slice(text.as_bytes());
    // Read back the way anyone else would, so a seal that does not check is
    // never sent out.
    if !check(&bytes).intact {
        return Err("The seal did not check after it was made.".into());
    }
    Ok(Sealed { bytes, timestamp: token.map(|t| t.1), timestamp_error: why })
}

/// Ask an RFC 3161 authority to put a time on `hash`; its signed token.
pub async fn ask_timestamp(url: &str, hash: Vec<u8>) -> Res<Vec<u8>> {
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    nonce[0] = nonce[0] & 0x7F | 1;
    let req = seq(&[vec![2, 1, 1], seq(&[alg(OID_SHA256, true), tlv(4, &hash)]), tlv(2, &nonce), vec![1, 1, 0xFF]]);
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(12)).build().map_err(|e| e.to_string())?;
    let r = client.post(url).header("Content-Type", "application/timestamp-query").body(req).send().await
        .map_err(|e| format!("the timestamp service did not answer: {}", if e.is_timeout() { "it timed out" } else { "it could not be reached" }))?;
    if !r.status().is_success() {
        return Err(format!("the timestamp service answered {}", r.status().as_u16()));
    }
    let body = r.bytes().await.map_err(|e| e.to_string())?;
    let parts = read(&body).map(|x| items(x.1)).unwrap_or_default();
    let status = parts.first().and_then(|p| items(p.1).first().map(|s| s.1.to_vec()));
    match (status.as_deref(), parts.get(1)) {
        (Some([0]) | Some([1]), Some(token)) if find(token.2, &nonce, 0).is_some() => Ok(token.2.to_vec()),
        _ => Err("the timestamp service refused the request".into()),
    }
}

/// The token must be about our hash. Returns its time, `2026-12-24T22:10:03Z`.
fn check_token(token: &[u8], hash: &[u8]) -> Res<String> {
    let at = find(token, hash, 0).ok_or("the timestamp was for something else")?;
    // TSTInfo: ... messageImprint, serialNumber, genTime (GeneralizedTime) ...
    let mut i = at + hash.len();
    while let Some((tag, body, whole, _)) = token.get(i..).and_then(read) {
        if tag == 0x18 {
            let t = String::from_utf8_lossy(body);
            let d = t.get(..14).filter(|d| d.bytes().all(|b| b.is_ascii_digit())).ok_or("the timestamp had no time")?;
            return Ok(format!("{}-{}-{}T{}:{}:{}Z", &d[..4], &d[4..6], &d[6..8], &d[8..10], &d[10..12], &d[12..14]));
        }
        i += whole.len();
        if i > at + 200 {
            break;
        }
    }
    Err("the timestamp had no time".into())
}

// ---------------------------------------------------------------------------
// Checking a file
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, serde::Serialize)]
pub struct Check {
    /// It carries a seal this code can read.
    pub sealed: bool,
    /// Nothing changed since it was sealed.
    pub intact: bool,
    pub certificate_sha256: Option<String>,
}

/// Check the last seal in a file: it covers the whole file, the bytes match its
/// digest, and its signature is its certificate's.
pub fn check(bytes: &[u8]) -> Check {
    let none = Check { sealed: false, intact: false, certificate_sha256: None };
    let Some(at) = (0..bytes.len().saturating_sub(10)).rev().find(|i| &bytes[*i..*i + 10] == b"/ByteRange") else { return none };
    let nums: Vec<usize> = String::from_utf8_lossy(&bytes[at + 10..(at + 90).min(bytes.len())])
        .trim_start().trim_start_matches('[').split(']').next().unwrap_or("").split_whitespace().filter_map(|n| n.parse().ok()).collect();
    let [0, a, b, c] = nums[..] else { return none };
    let (Some(head), Some(tail)) = (bytes.get(..a), b.checked_add(c).and_then(|end| bytes.get(b..end))) else { return none };
    let Some(hexed) = bytes.get(a + 1..b.saturating_sub(1)) else { return none };
    let Ok(cms) = hex::decode(hexed) else { return none };
    // ContentInfo > [0] > SignedData
    let signed = read(&cms).and_then(|x| items(x.1).get(1).map(|c| c.1)).and_then(read).map(|x| items(x.1)).unwrap_or_default();
    let cert = signed.iter().find(|p| p.0 == 0xA0).and_then(|c| read(c.1)).map(|c| c.2);
    let signer = signed.iter().rev().find(|p| p.0 == 0x31).and_then(|s| read(s.1)).map(|s| items(s.1)).unwrap_or_default();
    let (Some(cert), Some(attrs), Some(sig)) = (cert, signer.iter().find(|p| p.0 == 0xA0), signer.iter().find(|p| p.0 == 4)) else { return none };
    let print = Some(hex::encode(Sha256::digest(cert)));
    let digest = items(attrs.1).into_iter().find_map(|at| {
        let f = items(at.1);
        (f.first()?.1 == OID_DIGEST).then(|| read(f.get(1)?.1).map(|d| d.1.to_vec())).flatten()
    });
    let mut h = Sha256::new();
    h.update(head);
    h.update(tail);
    let covers = b + c == bytes.len() && bytes.get(a) == Some(&b'<') && bytes.get(b - 1) == Some(&b'>');
    let same = digest.as_deref() == Some(h.finalize().as_slice());
    let ours = cert_parts(cert).is_some_and(|k| {
        let over = tlv(0x31, attrs.1);
        // id-ecPublicKey ends 3D 02 01; everything else here is RSA.
        if k.key_alg.ends_with(&[0x3D, 0x02, 0x01]) {
            rs::UnparsedPublicKey::new(&rs::ECDSA_P256_SHA256_ASN1, &k.key).verify(&over, sig.1).is_ok()
        } else {
            rs::UnparsedPublicKey::new(&rs::RSA_PKCS1_2048_8192_SHA256, &k.key).verify(&over, sig.1).is_ok()
        }
    });
    Check { sealed: true, intact: covers && same && ours, certificate_sha256: print }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::pdf;
    use super::*;

    pub(crate) fn sealer() -> Sealer {
        let (k, c) = make_certificate("Contoso").unwrap();
        Sealer::from_pem(&k, &c, false).unwrap()
    }

    fn unsealed() -> Vec<u8> {
        let mut src = pdf::tests::sample(&[(612.0, 792.0, 0, None)]);
        // The same digits, and the placeholder itself, in the uploaded file.
        let body = b"9999999999 /ByteRange[0 9999999999 9999999999 9999999999]/Contents<00>";
        let at = find(&src, b"Agreement page 1", 0).unwrap();
        src.splice(at..at, body.iter().filter(|b| !b"()".contains(b)).copied());
        let spot = pdf::SealSpot { name: "Contoso", reason: "Everyone signed", at: chrono::Utc::now() };
        pdf::render(&src, &[], Some("sig_01TEST"), Some(&pdf::tests::cert()), Some(&spot)).unwrap()
    }

    type NoStamp = fn(Vec<u8>) -> std::future::Ready<Res<Vec<u8>>>;

    #[tokio::test]
    async fn a_sealed_file_checks_and_one_changed_byte_does_not() {
        let s = sealer();
        let out = seal(&s, lay_out(unsealed()).unwrap(), None::<NoStamp>).await.unwrap();
        let ok = check(&out.bytes);
        assert_eq!(ok, Check { sealed: true, intact: true, certificate_sha256: Some(s.fingerprint()) });
        let mut bad = out.bytes.clone();
        let i = find(&bad, b"/MediaBox", 0).unwrap() + 12;
        bad[i] ^= 1;
        assert!(!check(&bad).intact, "a changed byte");
        let mut longer = out.bytes.clone();
        longer.extend(b"\n% more");
        assert!(!check(&longer).intact, "bytes added after the seal");
        assert!(!check(&unsealed()).sealed);
        assert!(pdf::open(&out.bytes).unwrap().1.signed);
    }

    #[tokio::test]
    async fn a_timestamp_that_fails_leaves_the_seal_and_says_why() {
        let s = sealer();
        let ask = |_: Vec<u8>| async { Err::<Vec<u8>, _>("the timestamp service did not answer: it timed out".to_string()) };
        let out = seal(&s, lay_out(unsealed()).unwrap(), Some(ask)).await.unwrap();
        assert!(check(&out.bytes).intact && out.timestamp.is_none());
        assert_eq!(out.timestamp_error.as_deref(), Some("the timestamp service did not answer: it timed out"));
        // A token about another document is not stored.
        let ask = |_: Vec<u8>| async { Ok::<_, String>(vec![0x30, 3, 2, 1, 1]) };
        let out = seal(&s, lay_out(unsealed()).unwrap(), Some(ask)).await.unwrap();
        assert_eq!(out.timestamp_error.as_deref(), Some("the timestamp was for something else"));
    }

    #[test]
    fn the_key_is_made_once_kept_private_and_must_match_its_certificate() {
        let d = tempfile::tempdir().unwrap();
        let a = Sealer::load(d.path(), "Contoso", None, None).unwrap().fingerprint();
        assert_eq!(Sealer::load(d.path(), "Renamed", None, None).unwrap().fingerprint(), a);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| std::fs::metadata(dir(d.path()).join(p)).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode("seal.key"), mode("")), (0o600, 0o700));
        }
        let ((k, _), (_, c)) = (make_certificate("a").unwrap(), make_certificate("b").unwrap());
        assert_eq!(Sealer::from_pem(&k, &c, true).err().as_deref(), Some("The seal key and the seal certificate do not belong together."));
        assert!(Sealer::from_pem(&k.replace(" PRIVATE", " RSA PRIVATE"), &c, true).err().unwrap().contains("openssl pkcs8"));
    }
}
