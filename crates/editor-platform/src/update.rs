//! Pure updater policy (`std` only): release manifest parsing with strict HTTPS host
//! allowlisting, FIPS 180-4 SHA-256 (tested against NIST vectors), and asset selection by
//! platform key. Downloading and installing live in `editor-os` behind `Services`.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::version::{compare_semver, SemVer, APP_VERSION};

/// Public GitHub Releases static manifest URL (CDN-backed; bypasses the 60 req/hr API limit).
pub const RELEASE_MANIFEST_URL: &str =
    "https://github.com/builduseful/editor/releases/latest/download/release.json";

/// Maximum accepted size of `release.json` (64 KiB).
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// Maximum accepted size of a release archive download (64 MiB).
pub const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;

/// Minimum interval between passive on-launch update checks (24 hours).
pub const AUTO_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub url: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseManifest {
    pub version: String,
    pub build: u32,
    pub notes_url: Option<String>,
    pub assets: BTreeMap<String, ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub build: u32,
    pub asset_url: String,
    pub sha256: String,
    pub notes_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate { current: String, latest: String },
    Available(UpdateInfo),
}

/// Current Unix timestamp in seconds.
pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Returns true if an automatic launch check should run now.
pub fn should_auto_check(auto_enabled: bool, last_check_secs: u64, now_secs: u64) -> bool {
    auto_enabled && now_secs.saturating_sub(last_check_secs) >= AUTO_CHECK_INTERVAL_SECS
}

/// Strict URL allowlist for manifest downloads and release assets:
/// HTTPS only, no credentials/whitespace/control chars, host must be `github.com` or one of
/// GitHub's release-asset hosts (not user-content hosts such as `raw.githubusercontent.com`).
pub fn validate_release_url(url: &str) -> Result<(), String> {
    if url.is_empty() || url.len() > 2048 {
        return Err("invalid release URL length".to_string());
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("release URL contains invalid characters".to_string());
    }
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| "release URL must use https://".to_string())?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return Err("release URL has disallowed authority".to_string());
    }
    let host = authority.to_ascii_lowercase();
    // Strict hostname alphabet: blocks `\`, `%`, `[`, unicode lookalikes, and parser-differential tricks.
    if !host
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        || host.starts_with('.')
        || host.contains("..")
    {
        return Err("release URL has an invalid host".to_string());
    }
    let allowed = matches!(
        host.as_str(),
        "github.com" | "objects.githubusercontent.com" | "release-assets.githubusercontent.com"
    );
    if !allowed {
        return Err(format!("disallowed release host: {host}"));
    }
    Ok(())
}

/// Normalize and validate a 64-character hexadecimal SHA-256 digest.
pub fn normalize_sha256(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid SHA-256 digest in release manifest".to_string());
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Evaluate a parsed `ReleaseManifest` against `current_version` and `asset_keys`.
pub fn evaluate_manifest(
    manifest: &ReleaseManifest,
    current_version: &str,
    asset_keys: &[&str],
) -> Result<UpdateCheckOutcome, String> {
    let ord = compare_semver(current_version, &manifest.version)
        .ok_or_else(|| format!("invalid version in manifest: {}", manifest.version))?;
    if ord != Ordering::Less {
        return Ok(UpdateCheckOutcome::UpToDate {
            current: current_version.to_string(),
            latest: manifest.version.clone(),
        });
    }
    let asset = asset_keys
        .iter()
        .find_map(|k| manifest.assets.get(*k))
        .ok_or_else(|| {
            format!(
                "release {} has no download for this platform",
                manifest.version
            )
        })?;
    validate_release_url(&asset.url)?;
    let sha256 = normalize_sha256(&asset.sha256)?;
    if let Some(ref notes) = manifest.notes_url {
        validate_release_url(notes)?;
    }
    Ok(UpdateCheckOutcome::Available(UpdateInfo {
        version: manifest.version.clone(),
        build: manifest.build,
        asset_url: asset.url.clone(),
        sha256,
        notes_url: manifest.notes_url.clone(),
    }))
}

/// Evaluate `release.json` bytes for the current binary version and host platform.
pub fn check_manifest_bytes(
    bytes: &[u8],
    asset_keys: &[&str],
) -> Result<UpdateCheckOutcome, String> {
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err("release manifest exceeds size limit".to_string());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "release manifest is not valid UTF-8")?;
    let manifest = parse_release_manifest(text)?;
    evaluate_manifest(&manifest, APP_VERSION, asset_keys)
}

// ============================================================================
// Minimal Zero-Dependency JSON Parser for `release.json`
// ============================================================================

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!(
                "expected '{}' in release manifest at byte {}",
                expected as char, self.pos
            ))
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    if self.pos >= self.bytes.len() {
                        return Err("unterminated escape in JSON string".to_string());
                    }
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            if self.pos + 4 > self.bytes.len() {
                                return Err("invalid \\u escape in JSON string".to_string());
                            }
                            let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                                .map_err(|_| "invalid UTF-8 in \\u escape")?;
                            let code = u32::from_str_radix(hex, 16)
                                .map_err(|_| "invalid hex in \\u escape")?;
                            self.pos += 4;
                            let scalar = if (0xD800..=0xDBFF).contains(&code) {
                                // UTF-16 high surrogate: expect trailing `\uXXXX` low surrogate.
                                if self.pos + 6 > self.bytes.len()
                                    || self.bytes[self.pos] != b'\\'
                                    || self.bytes[self.pos + 1] != b'u'
                                {
                                    return Err("unpaired UTF-16 surrogate in JSON string".to_string());
                                }
                                let lo_hex = std::str::from_utf8(&self.bytes[self.pos + 2..self.pos + 6])
                                    .map_err(|_| "invalid UTF-8 in \\u escape")?;
                                let lo = u32::from_str_radix(lo_hex, 16)
                                    .map_err(|_| "invalid hex in \\u escape")?;
                                if !(0xDC00..=0xDFFF).contains(&lo) {
                                    return Err("invalid UTF-16 low surrogate in JSON string".to_string());
                                }
                                self.pos += 6;
                                0x10000 + (((code - 0xD800) << 10) | (lo - 0xDC00))
                            } else {
                                code
                            };
                            let ch = char::from_u32(scalar)
                                .ok_or("invalid Unicode scalar in \\u escape")?;
                            out.push(ch);
                        }
                        _ => return Err("unknown escape sequence in JSON string".to_string()),
                    }
                }
                c if c < 0x20 => return Err("control character in JSON string".to_string()),
                _ => {
                    // Decode UTF-8 sequence starting at self.pos - 1.
                    let start = self.pos - 1;
                    let mut end = self.pos;
                    while end < self.bytes.len() && (self.bytes[end] & 0xC0) == 0x80 {
                        end += 1;
                    }
                    let s = std::str::from_utf8(&self.bytes[start..end])
                        .map_err(|_| "invalid UTF-8 in JSON string")?;
                    out.push_str(s);
                    self.pos = end;
                }
            }
        }
        Err("unterminated JSON string".to_string())
    }

    fn parse_u64(&mut self) -> Result<u64, String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == start {
            return Err("expected integer in release manifest".to_string());
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or("");
        s.parse::<u64>()
            .map_err(|_| "integer overflow in release manifest".to_string())
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), String> {
        if depth > 16 {
            return Err("JSON nesting too deep".to_string());
        }
        match self.peek() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b'{') => {
                self.pos += 1;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    let _ = self.parse_string()?;
                    self.expect_byte(b':')?;
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("malformed JSON object".to_string()),
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("malformed JSON array".to_string()),
                    }
                }
            }
            Some(b't') => self.expect_lit(b"true"),
            Some(b'f') => self.expect_lit(b"false"),
            Some(b'n') => self.expect_lit(b"null"),
            Some(b'-' | b'0'..=b'9') => {
                if self.bytes[self.pos] == b'-' {
                    self.pos += 1;
                }
                while self.pos < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos],
                        b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
                    )
                {
                    self.pos += 1;
                }
                Ok(())
            }
            _ => Err("unexpected token in JSON".to_string()),
        }
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), String> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err("unexpected literal in JSON".to_string())
        }
    }
}

/// Parse a `release.json` document into a validated [`ReleaseManifest`].
pub fn parse_release_manifest(json: &str) -> Result<ReleaseManifest, String> {
    let mut c = JsonCursor::new(json);
    c.expect_byte(b'{')?;

    let mut version: Option<String> = None;
    let mut build: Option<u32> = None;
    let mut notes_url: Option<String> = None;
    let mut assets: BTreeMap<String, ReleaseAsset> = BTreeMap::new();

    if c.peek() != Some(b'}') {
        loop {
            let key = c.parse_string()?;
            c.expect_byte(b':')?;
            match key.as_str() {
                "version" => version = Some(c.parse_string()?),
                "build" => {
                    let n = c.parse_u64()?;
                    build = Some(n.min(u32::MAX as u64) as u32);
                }
                "notes_url" => {
                    if c.peek() == Some(b'n') {
                        c.expect_lit(b"null")?;
                    } else {
                        notes_url = Some(c.parse_string()?);
                    }
                }
                "assets" => {
                    c.expect_byte(b'{')?;
                    if c.peek() != Some(b'}') {
                        loop {
                            let plat = c.parse_string()?;
                            c.expect_byte(b':')?;
                            c.expect_byte(b'{')?;
                            let mut url: Option<String> = None;
                            let mut sha256: Option<String> = None;
                            if c.peek() != Some(b'}') {
                                loop {
                                    let ak = c.parse_string()?;
                                    c.expect_byte(b':')?;
                                    match ak.as_str() {
                                        "url" => url = Some(c.parse_string()?),
                                        "sha256" => sha256 = Some(c.parse_string()?),
                                        _ => c.skip_value(0)?,
                                    }
                                    match c.peek() {
                                        Some(b',') => c.pos += 1,
                                        Some(b'}') => break,
                                        _ => return Err("malformed asset object".to_string()),
                                    }
                                }
                            }
                            c.expect_byte(b'}')?;
                            if let (Some(u), Some(s)) = (url, sha256) {
                                assets.insert(plat, ReleaseAsset { url: u, sha256: s });
                            }
                            match c.peek() {
                                Some(b',') => c.pos += 1,
                                Some(b'}') => break,
                                _ => return Err("malformed assets map".to_string()),
                            }
                        }
                    }
                    c.expect_byte(b'}')?;
                }
                _ => c.skip_value(0)?,
            }
            match c.peek() {
                Some(b',') => c.pos += 1,
                Some(b'}') => break,
                _ => return Err("malformed release manifest JSON".to_string()),
            }
        }
    }
    c.expect_byte(b'}')?;

    let version = version.ok_or_else(|| "release manifest missing `version`".to_string())?;
    let parsed_ver = SemVer::parse(&version)
        .ok_or_else(|| format!("invalid SemVer `{version}` in release manifest"))?;
    let build = build.unwrap_or_else(|| parsed_ver.build_number());
    Ok(ReleaseManifest {
        version,
        build,
        notes_url,
        assets,
    })
}

// ============================================================================
// Pure-Rust FIPS 180-4 SHA-256 (zero external crates, portable to every OS)
// ============================================================================

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Compute the SHA-256 digest of `data` as 32 raw bytes.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let compress = |h: &mut [u32; 8], block: &[u8]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    };

    let mut chunks = data.chunks_exact(64);
    for block in &mut chunks {
        compress(&mut h, block);
    }

    let rem = chunks.remainder();
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let padded_len = if rem.len() < 56 { 64 } else { 128 };
    tail[padded_len - 8..padded_len].copy_from_slice(&bit_len.to_be_bytes());
    compress(&mut h, &tail[..64]);
    if padded_len == 128 {
        compress(&mut h, &tail[64..128]);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Compute lowercase hexadecimal SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256_bytes(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&million_a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn manifest_parsing_validation_and_host_allowlist() {
        let sample = r#"{
            "version": "0.3.0",
            "build": 300,
            "notes_url": "https://github.com/builduseful/editor/releases/tag/v0.3.0",
            "extra_future_field": [1, true, {"nested": "ok"}],
            "assets": {
                "macos-universal": {
                    "url": "https://github.com/builduseful/editor/releases/download/v0.3.0/Editor-v0.3.0-macos-universal.tar.gz",
                    "sha256": "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
                },
                "windows-x86_64": {
                    "url": "https://objects.githubusercontent.com/builduseful/editor/v0.3.0/editor.zip",
                    "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                }
            }
        }"#;
        let m = parse_release_manifest(sample).expect("valid manifest");
        assert_eq!(m.version, "0.3.0");
        assert_eq!(m.build, 300);
        assert_eq!(m.assets.len(), 2);

        let avail = evaluate_manifest(&m, "0.2.0", &["macos-universal"]).unwrap();
        match avail {
            UpdateCheckOutcome::Available(info) => {
                assert_eq!(info.version, "0.3.0");
                assert_eq!(
                    info.sha256,
                    "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                );
            }
            other => panic!("expected Available, got {other:?}"),
        }

        let up_to_date = evaluate_manifest(&m, "0.3.0", &["macos-universal"]).unwrap();
        assert!(matches!(up_to_date, UpdateCheckOutcome::UpToDate { .. }));

        // Reject non-HTTPS, evil hosts, and userinfo tricks.
        assert!(validate_release_url("http://github.com/builduseful/editor").is_err());
        assert!(validate_release_url("https://evil.example/Editor.tar.gz").is_err());
        assert!(validate_release_url("https://github.com@evil.example/x").is_err());
        assert!(validate_release_url("https://notgithub.com/x").is_err());
        assert!(validate_release_url("https://github.com/builduseful/editor").is_ok());
        assert!(validate_release_url("https://objects.githubusercontent.com/abc").is_ok());
    }

    #[test]
    fn security_release_url_host_allowlist_blocks_parser_tricks() {
        assert!(validate_release_url("https://github.com/builduseful/editor/releases").is_ok());
        assert!(validate_release_url("https://objects.githubusercontent.com/x").is_ok());
        for bad in [
            "https://github.com@evil.com/x",
            "https://github.com:443@evil.com/x",
            "https://evil.com\\.githubusercontent.com/x",
            "https://github.com.evil.com/x",
            "https://evilgithubusercontent.com/x",
            "https://..githubusercontent.com/x",
            // User-content hosts never serve release assets.
            "https://raw.githubusercontent.com/x",
            "https://gist.githubusercontent.com/x",
            "https://github.com%2f@evil.com/x",
            "https://[::1]/x",
            "http://github.com/x",
            "https://github.com/a b",
        ] {
            assert!(validate_release_url(bad).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn audit_regressions_json_utf16_surrogate_pairs() {
        let sample = r#"{
            "version": "0.4.1",
            "build": 401,
            "notes_url": "https://github.com/builduseful/editor/releases/tag/v0.4.1",
            "emoji_note": "rocket \uD83D\uDE80 launch",
            "assets": {
                "macos-universal": {
                    "url": "https://github.com/builduseful/editor/releases/download/v0.4.1/Editor.tar.gz",
                    "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                }
            }
        }"#;
        let m = parse_release_manifest(sample).expect("UTF-16 surrogate pair in JSON must parse");
        assert_eq!(m.version, "0.4.1");
        assert_eq!(m.build, 401);
    }
}
