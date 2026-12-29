//! Pure-Rust TUS 1.0.0 `checksum` extension algorithms (`sha256`, `sha1`, `crc32`)
//! and streaming verification helpers.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use base64::Engine as _;
use bytes::Bytes;
use futures_util::Stream;
use salvo_core::http::HeaderMap;

use crate::H_UPLOAD_CHECKSUM;
use crate::error::ProtocolError;
use crate::stores::ByteStream;

/// Comma-separated list of checksum algorithms advertised in `Tus-Checksum-Algorithm`.
pub const SUPPORTED_CHECKSUM_ALGORITHMS: &str = "sha256,sha1,crc32";

pub(crate) const UPLOAD_CHECKSUM_MISMATCH: &str = "tus upload checksum mismatch";

pub(crate) fn upload_checksum_mismatch_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, UPLOAD_CHECKSUM_MISMATCH)
}

pub(crate) fn is_upload_checksum_mismatch_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::InvalidData && error.to_string() == UPLOAD_CHECKSUM_MISMATCH
}

/// Checksum algorithms supported by the TUS `checksum` extension.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ChecksumAlgorithm {
    /// FIPS 180-4 SHA-256 (`sha256`, 32-byte digest).
    Sha256,
    /// FIPS 180-4 / RFC 3174 SHA-1 (`sha1`, 20-byte digest).
    Sha1,
    /// IEEE 802.3 CRC-32 (`crc32`, 4-byte big-endian digest).
    Crc32,
}

impl ChecksumAlgorithm {
    /// Returns the TUS wire token for this checksum algorithm.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha1 => "sha1",
            Self::Crc32 => "crc32",
        }
    }

    /// Parses a TUS checksum algorithm token (`sha256`, `sha1`, or `crc32`).
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "sha256" => Some(Self::Sha256),
            "sha1" => Some(Self::Sha1),
            "crc32" => Some(Self::Crc32),
            _ => None,
        }
    }

    /// Computes the raw binary digest of `data` using this algorithm.
    #[must_use]
    pub fn compute(self, data: &[u8]) -> Vec<u8> {
        let mut hasher = ChecksumHasher::new(self);
        hasher.update(data);
        hasher.finalize()
    }
}

/// Parsed `Upload-Checksum: <algorithm> <base64-digest>` request header.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UploadChecksum {
    algorithm: ChecksumAlgorithm,
    expected: Vec<u8>,
}

impl UploadChecksum {
    /// Parses a raw `Upload-Checksum` header string (`<algorithm> <base64-digest>`).
    pub fn parse_str(raw: &str) -> Result<Self, ProtocolError> {
        let (alg_str, b64_digest) = raw.split_once(' ').ok_or(ProtocolError::InvalidChecksum)?;
        if alg_str.is_empty() || b64_digest.is_empty() || b64_digest.contains(' ') {
            return Err(ProtocolError::InvalidChecksum);
        }
        let algorithm = ChecksumAlgorithm::parse(alg_str).ok_or(ProtocolError::InvalidChecksum)?;
        let expected = base64::engine::general_purpose::STANDARD
            .decode(b64_digest)
            .map_err(|_| ProtocolError::InvalidChecksum)?;
        Ok(Self {
            algorithm,
            expected,
        })
    }

    /// Extracts and validates an optional single `Upload-Checksum` header from `headers`.
    pub fn parse_header(headers: &HeaderMap) -> Result<Option<Self>, ProtocolError> {
        let mut values = headers.get_all(H_UPLOAD_CHECKSUM).iter();
        let Some(first) = values.next() else {
            return Ok(None);
        };
        if values.next().is_some() {
            return Err(ProtocolError::InvalidChecksum);
        }
        let raw = first.to_str().map_err(|_| ProtocolError::InvalidChecksum)?;
        Self::parse_str(raw).map(Some)
    }

    /// Returns the checksum algorithm specified by the client.
    #[inline]
    #[must_use]
    pub const fn algorithm(&self) -> ChecksumAlgorithm {
        self.algorithm
    }

    /// Returns the expected raw digest bytes decoded from Base64.
    #[inline]
    #[must_use]
    pub fn expected_digest(&self) -> &[u8] {
        &self.expected
    }

    /// Verifies `data` against this expected checksum.
    #[must_use]
    pub fn verify_bytes(&self, data: &[u8]) -> bool {
        constant_time_eq(&self.algorithm.compute(data), &self.expected)
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        diff |= lhs ^ rhs;
    }
    diff == 0
}

enum ChecksumHasher {
    Sha256(Sha256State),
    Sha1(Sha1State),
    Crc32(Crc32State),
}

impl ChecksumHasher {
    fn new(algorithm: ChecksumAlgorithm) -> Self {
        match algorithm {
            ChecksumAlgorithm::Sha256 => Self::Sha256(Sha256State::new()),
            ChecksumAlgorithm::Sha1 => Self::Sha1(Sha1State::new()),
            ChecksumAlgorithm::Crc32 => Self::Crc32(Crc32State::new()),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha256(state) => state.update(bytes),
            Self::Sha1(state) => state.update(bytes),
            Self::Crc32(state) => state.update(bytes),
        }
    }

    fn finalize(&self) -> Vec<u8> {
        match self {
            Self::Sha256(state) => state.finalize().to_vec(),
            Self::Sha1(state) => state.finalize().to_vec(),
            Self::Crc32(state) => state.finalize().to_vec(),
        }
    }
}

struct ChecksumVerifyStream {
    inner: ByteStream,
    hasher: ChecksumHasher,
    expected: Vec<u8>,
    mismatch: Arc<AtomicBool>,
    done: bool,
}

impl Stream for ChecksumVerifyStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        match self.inner.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(chunk))) => {
                self.hasher.update(&chunk);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(err))) => {
                self.done = true;
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                self.done = true;
                let actual = self.hasher.finalize();
                if constant_time_eq(&actual, &self.expected) {
                    Poll::Ready(None)
                } else {
                    self.mismatch.store(true, Ordering::Relaxed);
                    Poll::Ready(Some(Err(upload_checksum_mismatch_error())))
                }
            }
        }
    }
}

pub(crate) fn wrap_checksum_stream(
    stream: ByteStream,
    checksum: UploadChecksum,
    mismatch: Arc<AtomicBool>,
) -> ByteStream {
    let hasher = ChecksumHasher::new(checksum.algorithm);
    Box::pin(ChecksumVerifyStream {
        inner: stream,
        hasher,
        expected: checksum.expected,
        mismatch,
        done: false,
    })
}

// ---------------------------------------------------------------------------
// Pure-Rust IEEE 802.3 CRC-32
// ---------------------------------------------------------------------------

const fn build_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = build_crc32_table();

struct Crc32State {
    crc: u32,
}

impl Crc32State {
    const fn new() -> Self {
        Self { crc: 0xFFFF_FFFF }
    }

    fn update(&mut self, data: &[u8]) {
        let mut crc = self.crc;
        for &byte in data {
            let idx = ((crc as u8) ^ byte) as usize;
            crc = (crc >> 8) ^ CRC32_TABLE[idx];
        }
        self.crc = crc;
    }

    fn finalize(&self) -> [u8; 4] {
        (self.crc ^ 0xFFFF_FFFF).to_be_bytes()
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 / RFC 3174 SHA-1
// ---------------------------------------------------------------------------

struct Sha1State {
    h: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha1State {
    const fn new() -> Self {
        Self {
            h: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(h: &mut [u32; 5], block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];

        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let needed = 64 - self.buf_len;
            if data.len() < needed {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..needed]);
            Self::compress(&mut self.h, &self.buf);
            self.buf_len = 0;
            data = &data[needed..];
        }

        let (blocks, rem) = data.as_chunks::<64>();
        for block in blocks {
            Self::compress(&mut self.h, block);
        }

        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize(&self) -> [u8; 20] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        let mut h = self.h;
        let mut pad_block = self.buf;
        let mut pos = self.buf_len;

        pad_block[pos] = 0x80;
        pos += 1;
        pad_block[pos..].fill(0);

        if pos > 56 {
            Self::compress(&mut h, &pad_block);
            pad_block.fill(0);
        }
        pad_block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        Self::compress(&mut h, &pad_block);

        let mut out = [0u8; 20];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 / RFC 6234 SHA-256
// ---------------------------------------------------------------------------

const K256: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

struct Sha256State {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256State {
    const fn new() -> Self {
        Self {
            h: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(h: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut hh = h[7];

        for i in 0..64 {
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(sum1)
                .wrapping_add(ch)
                .wrapping_add(K256[i])
                .wrapping_add(w[i]);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = sum0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let needed = 64 - self.buf_len;
            if data.len() < needed {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..needed]);
            Self::compress(&mut self.h, &self.buf);
            self.buf_len = 0;
            data = &data[needed..];
        }

        let (blocks, rem) = data.as_chunks::<64>();
        for block in blocks {
            Self::compress(&mut self.h, block);
        }

        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize(&self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        let mut h = self.h;
        let mut pad_block = self.buf;
        let mut pos = self.buf_len;

        pad_block[pos] = 0x80;
        pos += 1;
        pad_block[pos..].fill(0);

        if pos > 56 {
            Self::compress(&mut h, &pad_block);
            pad_block.fill(0);
        }
        pad_block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        Self::compress(&mut h, &pad_block);

        let mut out = [0u8; 32];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use salvo_core::http::HeaderValue;

    use super::*;

    fn to_hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    #[test]
    fn test_crc32_ieee_official_vectors() {
        assert_eq!(to_hex(&ChecksumAlgorithm::Crc32.compute(b"")), "00000000");
        assert_eq!(
            to_hex(&ChecksumAlgorithm::Crc32.compute(b"123456789")),
            "cbf43926"
        );
        assert_eq!(
            to_hex(&ChecksumAlgorithm::Crc32.compute(b"hello world")),
            "0d4a1185"
        );
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .encode(ChecksumAlgorithm::Crc32.compute(b"hello world")),
            "DUoRhQ=="
        );
    }

    #[test]
    fn test_sha1_nist_rfc3174_vectors() {
        assert_eq!(
            to_hex(&ChecksumAlgorithm::Sha1.compute(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            to_hex(&ChecksumAlgorithm::Sha1.compute(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            to_hex(
                &ChecksumAlgorithm::Sha1
                    .compute(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")
            ),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        // 55-byte boundary (1-block vs 2-block padding edge)
        assert_eq!(to_hex(&ChecksumAlgorithm::Sha1.compute(&[b'x'; 55])), {
            let mut h = Sha1State::new();
            for _ in 0..55 {
                h.update(b"x");
            }
            to_hex(&h.finalize())
        });
        // 1,000,000 'a' bytes (FIPS 180-4 vector) using incremental chunks
        let mut state = Sha1State::new();
        let chunk = [b'a'; 1000];
        for _ in 0..1000 {
            state.update(&chunk);
        }
        assert_eq!(
            to_hex(&state.finalize()),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
    }

    #[test]
    fn test_sha256_nist_rfc6234_vectors() {
        assert_eq!(
            to_hex(&ChecksumAlgorithm::Sha256.compute(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&ChecksumAlgorithm::Sha256.compute(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            to_hex(
                &ChecksumAlgorithm::Sha256
                    .compute(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")
            ),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 1,000,000 'a' bytes across uneven 37-byte chunks to exercise buffer wraparound
        let mut state = Sha256State::new();
        let mut remaining = 1_000_000usize;
        let block = [b'a'; 37];
        while remaining >= 37 {
            state.update(&block);
            remaining -= 37;
        }
        state.update(&block[..remaining]);
        assert_eq!(
            to_hex(&state.finalize()),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn test_upload_checksum_header_parsing() {
        let mut headers = HeaderMap::new();
        assert_eq!(UploadChecksum::parse_header(&headers).unwrap(), None);

        let digest_b64 = base64::engine::general_purpose::STANDARD
            .encode(ChecksumAlgorithm::Sha256.compute(b"hello"));
        headers.insert(
            H_UPLOAD_CHECKSUM,
            HeaderValue::from_str(&format!("sha256 {digest_b64}")).unwrap(),
        );
        let parsed = UploadChecksum::parse_header(&headers).unwrap().unwrap();
        assert_eq!(parsed.algorithm(), ChecksumAlgorithm::Sha256);
        assert!(parsed.verify_bytes(b"hello"));
        assert!(!parsed.verify_bytes(b"world"));

        // Duplicate Upload-Checksum headers must fail with InvalidChecksum.
        headers.append(
            H_UPLOAD_CHECKSUM,
            HeaderValue::from_str(&format!("sha256 {digest_b64}")).unwrap(),
        );
        assert!(matches!(
            UploadChecksum::parse_header(&headers),
            Err(ProtocolError::InvalidChecksum)
        ));

        for bad in [
            "",
            "sha256",
            "sha256 ",
            " aGVsbG8=",
            "sha256 aGVsbG8= extra",
            "md5 1B2M2Y8AsgTpgAmY7PhCfg==",
            "SHA256 47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=",
            "sha256 !!!not-base64!!!",
        ] {
            assert!(
                matches!(
                    UploadChecksum::parse_str(bad),
                    Err(ProtocolError::InvalidChecksum)
                ),
                "expected InvalidChecksum for {bad:?}"
            );
        }
    }
}
