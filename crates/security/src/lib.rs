//! Credential helpers: API tokens, token hashing and log redaction.
//!
//! Secrets never enter the database or logs: tokens are stored only as SHA-256
//! digests (tokens are 256-bit random values, so a fast hash is sufficient) and
//! every log line passes through [`Redactor`] before being persisted.

use sha2::{Digest, Sha256};
use std::borrow::Cow;

/// Prefix of every API token, which also lets the redactor spot leaked tokens.
pub const TOKEN_PREFIX: &str = "jbb_";
const TOKEN_BYTES: usize = 32;
/// Upper bound accepted when parsing an `Authorization` header token.
pub const MAX_TOKEN_LEN: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum SecurityError {
    #[error("secure random generator unavailable: {0}")]
    Random(String),
}

/// Generates a new random API token (`jbb_` + 64 hex characters).
pub fn generate_token() -> Result<String, SecurityError> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|e| SecurityError::Random(e.to_string()))?;
    Ok(format!("{TOKEN_PREFIX}{}", hex::encode(bytes)))
}

/// Hex SHA-256 digest used as the stored token verifier.
pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Alphabet for pairing codes: no 0/O/1/I lookalikes (32 symbols = 5 bits each).
const PAIRING_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const PAIRING_CODE_LEN: usize = 8;

/// Generates a short-lived pairing code like `K7QM-X2HB` (40 bits of entropy).
pub fn generate_pairing_code() -> Result<String, SecurityError> {
    let mut bytes = [0u8; PAIRING_CODE_LEN];
    getrandom::fill(&mut bytes).map_err(|e| SecurityError::Random(e.to_string()))?;
    let mut out = String::with_capacity(PAIRING_CODE_LEN + 1);
    for (i, b) in bytes.iter().enumerate() {
        if i == PAIRING_CODE_LEN / 2 {
            out.push('-');
        }
        // 32 symbols and a 5-bit mask: no modulo bias.
        out.push(PAIRING_ALPHABET[(b & 31) as usize] as char);
    }
    Ok(out)
}

/// Canonical form of a user-typed pairing code (case, dashes and spaces ignored).
/// Returns `None` if it cannot be a valid code.
pub fn normalize_pairing_code(input: &str) -> Option<String> {
    let code: String = input
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (code.len() == PAIRING_CODE_LEN && code.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(code)
}

/// Verifier/key for a (normalized) pairing code: scrypt (32 MiB, ~0.1 s) of the code, hex encoded.
///
/// The code is short (40 bits) and lives only a couple of minutes, so a memory-hard KDF keeps an
/// attacker who captured a proof from guessing the code offline within that window. Used as the HMAC
/// key of the pairing proofs and as the stored verifier (the plaintext code is never stored).
pub fn hash_pairing_code(normalized: &str) -> String {
    // log_n = 15, r = 8, p = 1.
    let params = scrypt::Params::new(15, 8, 1).expect("static scrypt parameters are valid");
    let mut out = [0u8; 32];
    scrypt::scrypt(normalized.as_bytes(), b"jbb-pairing-v2", &params, &mut out)
        .expect("static scrypt output length is valid");
    hex::encode(out)
}

/// Proof that the holder of the pairing code saw this CA fingerprint (`role` is `client` or `server`).
/// Binding the fingerprint means a man in the middle presenting its own CA cannot reuse a proof, and
/// the real worker rejects a proof made for another certificate.
pub fn pairing_proof(key_hex: &str, role: &str, ca_fingerprint: &str, nonce: &str) -> String {
    use hmac::{KeyInit, Mac};
    let mut mac = hmac::Hmac::<Sha256>::new_from_slice(key_hex.as_bytes()).expect("HMAC accepts any key length");
    mac.update(format!("jbb-pair-v2|{role}|{ca_fingerprint}|{nonce}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Constant-time check of [`pairing_proof`].
pub fn verify_pairing_proof(key_hex: &str, role: &str, ca_fingerprint: &str, nonce: &str, proof_hex: &str) -> bool {
    use hmac::{KeyInit, Mac};
    let Ok(proof) = hex::decode(proof_hex) else {
        return false;
    };
    let mut mac = hmac::Hmac::<Sha256>::new_from_slice(key_hex.as_bytes()).expect("HMAC accepts any key length");
    mac.update(format!("jbb-pair-v2|{role}|{ca_fingerprint}|{nonce}").as_bytes());
    mac.verify_slice(&proof).is_ok()
}

/// A fresh random nonce (hex) for a pairing exchange.
pub fn pairing_nonce() -> Result<String, SecurityError> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| SecurityError::Random(e.to_string()))?;
    Ok(hex::encode(b))
}

/// SHA-256 fingerprint (lowercase hex) of the first certificate in a PEM document.
pub fn pem_fingerprint(pem: &str) -> Result<String, SecurityError> {
    use rustls_pki_types::CertificateDer;
    use rustls_pki_types::pem::PemObject;
    let der = CertificateDer::from_pem_slice(pem.as_bytes())
        .map_err(|e| SecurityError::Random(format!("invalid certificate PEM: {e}")))?;
    Ok(hex::encode(Sha256::digest(der.as_ref())))
}

/// Canonical form of a user-typed fingerprint (case, colons, spaces ignored).
pub fn normalize_fingerprint(input: &str) -> Option<String> {
    let f: String = input
        .chars()
        .filter(|c| !matches!(c, ':' | ' ' | '-'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (f.len() == 64 && f.bytes().all(|b| b.is_ascii_hexdigit())).then_some(f)
}

/// Cheap syntactic check done before touching the database.
pub fn looks_like_token(token: &str) -> bool {
    token.len() <= MAX_TOKEN_LEN
        && token.starts_with(TOKEN_PREFIX)
        && token[TOKEN_PREFIX.len()..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Removes control characters (except tab) and bounds the length of a log line.
pub fn sanitize_line(input: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_bytes) + 3);
    for c in input.chars() {
        let c = if c == '\t' {
            c
        } else if c.is_control() {
            continue;
        } else {
            c
        };
        if out.len() + c.len_utf8() > max_bytes {
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

/// Replaces known secret values and token-shaped strings with `***`.
#[derive(Clone, Debug, Default)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    const MIN_SECRET_LEN: usize = 6;
    /// Encoded forms shifted inside a longer base64 blob are only registered when this long (shorter ones would
    /// mask ordinary text).
    const MIN_SHIFTED_B64_LEN: usize = 6;
    pub const MASK: &'static str = "***";

    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut secrets: Vec<String> = secrets
            .into_iter()
            .map(Into::into)
            .filter(|s| s.len() >= Self::MIN_SECRET_LEN)
            .collect();
        Self::finish(&mut secrets);
        Self { secrets }
    }

    /// Longest first so that overlapping secrets are fully masked.
    fn finish(secrets: &mut Vec<String>) {
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets.dedup();
        // `dedup` only removes neighbours; equal values of different lengths cannot exist, but equal-length
        // duplicates may be separated by another equal-length value.
        let mut seen = std::collections::HashSet::new();
        secrets.retain(|s| seen.insert(s.clone()));
    }

    /// A copy that also masks `extra` (per-job secrets such as a keystore alias) and every derived form of them
    /// (base64, percent-encoding, JSON/Java escapes, hex). Values shorter than the minimum length are ignored
    /// like in [`Redactor::new`]; use [`Redactor::with_passwords`] for passwords.
    pub fn with_secrets<I, S>(&self, extra: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extended(extra, Self::MIN_SECRET_LEN)
    }

    /// Like [`Redactor::with_secrets`] but for passwords: any non-empty value is masked, however short.
    pub fn with_passwords<I, S>(&self, extra: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extended(extra, 1)
    }

    fn extended<I, S>(&self, extra: I, min_len: usize) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut secrets = self.secrets.clone();
        for s in extra {
            let s: String = s.into();
            if s.len() >= min_len.max(1) {
                secrets.extend(derived_forms(&s));
            }
        }
        Self::finish(&mut secrets);
        Self { secrets }
    }

    /// Byte length of the longest value this redactor masks. A caller that has to cut a line before masking it
    /// keeps this many extra bytes so that a value straddling the cut is still seen whole.
    pub fn max_secret_len(&self) -> usize {
        self.secrets.first().map_or(0, String::len)
    }

    pub fn redact<'a>(&self, line: &'a str) -> Cow<'a, str> {
        let mut out = Cow::Borrowed(line);
        for s in &self.secrets {
            if out.contains(s.as_str()) {
                out = Cow::Owned(out.replace(s.as_str(), Self::MASK));
            }
        }
        redact_patterns(out)
    }
}

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Base64 without padding.
fn b64(bytes: &[u8], alphabet: &[u8; 64]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |a, (i, b)| a | (u32::from(*b) << (16 - 8 * i)));
        let chars = chunk.len() + 1;
        for i in 0..chars {
            out.push(alphabet[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

fn percent_encode(s: &str, upper: bool, plus_for_space: bool) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' && plus_for_space {
            out.push('+');
        } else if upper {
            out.push_str(&format!("%{b:02X}"));
        } else {
            out.push_str(&format!("%{b:02x}"));
        }
    }
    out
}

/// JSON string escaping without the quotes; `ascii_only` writes non-ASCII as `\uXXXX` (also Java's form).
fn json_escape(s: &str, ascii_only: bool) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (ascii_only && !c.is_ascii()) => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// `.properties` / Java escaping: a backslash before the characters the format treats as syntax.
fn properties_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        if matches!(c, ' ' | ':' | '=' | '#' | '!' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Every spelling [`Redactor`] masks for `secret`: the value itself and the forms a tool echoes it in (base64 at each
/// alignment, hex, percent-encoding, JSON/Java/properties escapes, backslash-doubled, quote-escaped). For code that
/// searches files for a secret and must find the same spellings the log redaction would.
pub fn secret_forms(secret: &str) -> Vec<String> {
    let mut forms = derived_forms(secret);
    forms.sort();
    forms.dedup();
    forms
}

/// The value itself and the forms it takes when a tool echoes it encoded or escaped.
fn derived_forms(s: &str) -> Vec<String> {
    let mut forms = vec![s.to_string()];
    let bytes = s.as_bytes();
    for alphabet in [B64_STD, B64_URL] {
        let plain = b64(bytes, alphabet);
        let pad = (4 - plain.len() % 4) % 4;
        forms.push(format!("{plain}{}", "=".repeat(pad)));
        // The value may sit at any alignment inside a longer base64 string (`user:password` for HTTP Basic):
        // encode it behind 0, 1 and 2 filler bytes and keep the part that does not depend on its neighbours.
        for shift in 0..3usize {
            let mut padded = vec![0u8; shift];
            padded.extend_from_slice(bytes);
            let full = b64(&padded, alphabet);
            let lead = (shift * 8).div_ceil(6);
            let tail = usize::from((padded.len() * 8) % 6 != 0);
            if full.len() > lead + tail {
                let inner = &full[lead..full.len() - tail];
                if inner.len() >= Redactor::MIN_SHIFTED_B64_LEN {
                    forms.push(inner.to_string());
                }
            }
            if shift == 0 {
                forms.push(plain.clone());
            }
        }
    }
    forms.push(hex::encode(bytes));
    forms.push(hex::encode_upper(bytes));
    for (upper, plus) in [(true, false), (false, false), (true, true)] {
        forms.push(percent_encode(s, upper, plus));
    }
    forms.push(json_escape(s, false));
    forms.push(json_escape(s, true));
    forms.push(properties_escape(s));
    forms.push(s.replace('\\', "\\\\"));
    forms.push(s.replace('\'', "\\'").replace('"', "\\\""));
    forms.retain(|f| !f.is_empty());
    forms
}

/// Masks `jbb_...` tokens, `Bearer <x>` credentials and PEM private-key headers.
fn redact_patterns(line: Cow<'_, str>) -> Cow<'_, str> {
    let needs_work =
        line.contains(TOKEN_PREFIX) || line.contains("Bearer ") || line.contains("PRIVATE KEY") || line.contains("eyJ");
    if !needs_work {
        return line;
    }
    let mut out = String::with_capacity(line.len());
    let mut rest: &str = &line;
    while let Some(pos) = rest.find(TOKEN_PREFIX) {
        let (head, tail) = rest.split_at(pos);
        out.push_str(head);
        let body = &tail[TOKEN_PREFIX.len()..];
        let body_len = body
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
            .count();
        if body_len >= 16 {
            out.push_str(Redactor::MASK);
            rest = &body[body_len..];
        } else {
            out.push_str(TOKEN_PREFIX);
            rest = body;
        }
    }
    out.push_str(rest);
    if let Some(pos) = out.find("Bearer ") {
        let after = pos + "Bearer ".len();
        let end = out[after..].find(char::is_whitespace).map_or(out.len(), |i| after + i);
        out.replace_range(after..end, Redactor::MASK);
    }
    if out.contains("PRIVATE KEY") {
        out = out.replace("PRIVATE KEY", "PRIVATE KEY [redacted]");
    }
    if out.contains("eyJ") {
        out = mask_jwts(&out);
    }
    Cow::Owned(out)
}

/// Masks JSON Web Tokens (`eyJ<header>.<payload>.<signature>`), e.g. the App
/// Store Connect API token, wherever a tool echoes them.
fn mask_jwts(input: &str) -> String {
    let is_b64url = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("eyJ") {
        let (head, tail) = rest.split_at(pos);
        out.push_str(head);
        let bytes = tail.as_bytes();
        let mut end = 0;
        let mut dots = 0;
        while end < bytes.len() && (is_b64url(bytes[end]) || (bytes[end] == b'.' && dots < 2)) {
            if bytes[end] == b'.' {
                dots += 1;
            }
            end += 1;
        }
        if dots == 2 && end >= 20 {
            out.push_str(Redactor::MASK);
            rest = &tail[end..];
        } else {
            out.push_str("eyJ");
            rest = &tail[3..];
        }
    }
    out.push_str(rest);
    out
}
#[cfg(test)]
mod tests {
    #[test]
    fn jwts_are_masked() {
        let r = super::Redactor::default();
        let jwt = "eyJhbGciOiJFUzI1NiIsImtpZCI6IktFWSJ9.eyJpc3MiOiJhYmMiLCJleHAiOjF9.c2lnbmF0dXJlLWJ5dGVz";
        let line = format!("Authorization failed for {jwt} (retrying)");
        let out = r.redact(&line);
        assert_eq!(out, "Authorization failed for *** (retrying)");
        assert_eq!(r.redact("eyJ short.text"), "eyJ short.text");
    }

    #[test]
    fn pairing_codes_roundtrip_and_normalize() {
        let code = super::generate_pairing_code().unwrap();
        assert_eq!(code.len(), 9);
        let n = super::normalize_pairing_code(&code.to_lowercase()).unwrap();
        assert_eq!(n, code.replace('-', ""));
        assert_eq!(super::normalize_pairing_code(&format!(" {} ", code)), Some(n.clone()));
        assert!(super::normalize_pairing_code("short").is_none());
        assert!(super::normalize_pairing_code("ABCD-EF!H").is_none());
        assert_ne!(super::generate_pairing_code().unwrap(), code);
        assert_ne!(super::hash_pairing_code(&n), super::hash_token(&n));
    }

    use super::*;

    #[test]
    fn token_generation_is_unique_and_well_formed() {
        let a = generate_token().unwrap();
        let b = generate_token().unwrap();
        assert_ne!(a, b);
        assert!(looks_like_token(&a));
        assert_eq!(a.len(), TOKEN_PREFIX.len() + 64);
        assert_ne!(hash_token(&a), hash_token(&b));
        assert_eq!(hash_token(&a).len(), 64);
        assert!(!hash_token(&a).contains(&a));
    }

    #[test]
    fn token_shape_check() {
        assert!(!looks_like_token(""));
        assert!(!looks_like_token("abc"));
        assert!(!looks_like_token("jbb_bad token"));
        assert!(!looks_like_token(&format!("jbb_{}", "a".repeat(200))));
    }

    #[test]
    fn redacts_known_secrets_and_tokens() {
        let token = generate_token().unwrap();
        let r = Redactor::new(["hunter2-secret", "short"]);
        let line = format!("login with hunter2-secret and {token} ok; short stays");
        let out = r.redact(&line);
        assert!(!out.contains("hunter2-secret"));
        assert!(!out.contains(&token));
        assert!(out.contains("short stays"), "secrets below min length are ignored");
        assert!(out.contains("***"));
    }

    #[test]
    fn redacts_bearer_and_pem() {
        let r = Redactor::default();
        let out = r.redact("Authorization: Bearer abc.def.ghi trailing");
        assert!(!out.contains("abc.def.ghi"), "{out}");
        assert!(out.contains("trailing"));
        let out = r.redact("-----BEGIN PRIVATE KEY-----");
        assert!(out.contains("[redacted]"));
    }

    #[test]
    fn per_job_secrets_extend_a_copy_without_touching_the_base() {
        let base = Redactor::new(["base-secret"]);
        let job = base.with_secrets(["store-pass-1".to_string(), "key0".to_string()]);
        assert_eq!(job.redact("a store-pass-1 b base-secret"), "a *** b ***");
        assert_eq!(base.redact("a store-pass-1"), "a store-pass-1");
        assert_eq!(job.redact("alias key0"), "alias key0", "below the minimum length");
    }

    #[test]
    fn untouched_lines_are_borrowed() {
        let r = Redactor::new(["abcdefgh"]);
        assert!(matches!(r.redact("nothing to see"), Cow::Borrowed(_)));
    }

    #[test]
    fn overlapping_secrets_fully_masked() {
        let r = Redactor::new(["secret-abc", "secret-abcdef"]);
        let out = r.redact("x secret-abcdef y");
        assert_eq!(out, "x *** y");
    }

    #[test]
    fn sanitize_strips_controls_and_truncates() {
        assert_eq!(sanitize_line("a\u{1b}[31mb\r\n", 100), "a[31mb");
        let long = "é".repeat(100);
        let s = sanitize_line(&long, 11);
        assert!(s.len() <= 11 + 3);
        assert!(s.ends_with('…'));
        assert!(std::str::from_utf8(s.as_bytes()).is_ok());
    }
}

#[cfg(test)]
mod pairing_proof_tests {
    use super::*;

    #[test]
    fn proofs_bind_code_role_fingerprint_and_nonce() {
        let key = hash_pairing_code("K7QMX2HB");
        let other = hash_pairing_code("K7QMX2HC");
        assert_ne!(key, other);
        let p = pairing_proof(&key, "client", "aa", "n1");
        assert!(verify_pairing_proof(&key, "client", "aa", "n1", &p));
        assert!(!verify_pairing_proof(&other, "client", "aa", "n1", &p), "wrong code");
        assert!(!verify_pairing_proof(&key, "server", "aa", "n1", &p), "role is bound");
        assert!(
            !verify_pairing_proof(&key, "client", "bb", "n1", &p),
            "fingerprint is bound"
        );
        assert!(!verify_pairing_proof(&key, "client", "aa", "n2", &p), "nonce is bound");
        assert!(!verify_pairing_proof(&key, "client", "aa", "n1", "zz"), "garbage");
    }
}

#[cfg(test)]
mod derived_form_tests {
    use super::*;

    const PW: &str = "p@ss w\"rd\\9/+é";

    fn masked(r: &Redactor, shown: &str) {
        let line = format!("x {shown} y");
        let out = r.redact(&line);
        assert_eq!(out, "x *** y", "{shown} must be masked");
    }

    #[test]
    fn every_derived_form_of_a_secret_is_masked() {
        let r = Redactor::default().with_passwords([PW]);
        masked(&r, PW);
        masked(&r, &b64(PW.as_bytes(), B64_STD));
        masked(&r, &b64(PW.as_bytes(), B64_URL));
        masked(&r, &percent_encode(PW, true, false));
        masked(&r, &percent_encode(PW, false, false));
        masked(&r, &percent_encode(PW, true, true));
        masked(&r, &json_escape(PW, false));
        masked(&r, &json_escape(PW, true));
        masked(&r, &properties_escape(PW));
        masked(&r, &PW.replace('\\', "\\\\"));
        masked(&r, &hex::encode(PW));
    }

    #[test]
    fn base64_is_masked_at_every_alignment_inside_a_longer_blob() {
        let r = Redactor::default().with_passwords(["Sup3rSecretPw"]);
        for prefix in ["", "u:", "us:", "user:"] {
            let blob = b64(format!("{prefix}Sup3rSecretPw:tail").as_bytes(), B64_STD);
            let line = format!("Authorization: Basic {blob}");
            let out = r.redact(&line);
            assert!(!out.contains(&blob), "{prefix}: {out}");
            assert!(out.contains(Redactor::MASK), "{prefix}: {out}");
        }
    }

    #[test]
    fn passwords_are_masked_however_short_but_other_secrets_keep_the_minimum() {
        let base = Redactor::default();
        assert_eq!(base.with_passwords(["ab"]).redact("my ab pw"), "my *** pw");
        assert_eq!(base.with_secrets(["ab"]).redact("my ab pw"), "my ab pw");
        assert_eq!(base.with_secrets(["alias-1"]).redact("key alias-1"), "key ***");
        assert_eq!(base.with_passwords([""]).redact("unchanged"), "unchanged");
    }

    #[test]
    fn plain_text_is_not_over_masked_by_derived_forms() {
        let r = Redactor::default().with_secrets(["upload-key"]);
        assert_eq!(r.redact("Build finished OK"), "Build finished OK");
    }

    #[test]
    fn max_secret_len_covers_the_longest_derived_form() {
        let r = Redactor::default().with_passwords(["abc/def"]);
        assert!(r.max_secret_len() >= percent_encode("abc/def", true, false).len());
        assert_eq!(Redactor::default().max_secret_len(), 0);
    }
}
