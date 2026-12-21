//! ES256 JSON Web Tokens for the App Store Connect API.
//!
//! Apple requires header `{alg: ES256, kid, typ: JWT}`, claims `iss`, `iat`,
//! `exp` (at most 20 minutes ahead) and `aud: appstoreconnect-v1`. The private
//! key never leaves this module: callers only see the finished token.

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, UnparsedPublicKey};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustls_pki_types::PrivatePkcs8KeyDer;
use rustls_pki_types::pem::PemObject;
use serde::{Deserialize, Serialize};

pub const AUDIENCE: &str = "appstoreconnect-v1";
/// Apple rejects tokens valid for more than 20 minutes.
pub const MAX_LIFETIME_SECS: u64 = 20 * 60;
/// Lifetime we actually request.
pub const TOKEN_LIFETIME_SECS: u64 = 10 * 60;

#[derive(Debug, thiserror::Error)]
pub enum JwtError {
    #[error("the signing key is not a valid PKCS#8 ECDSA P-256 PEM")]
    BadKey,
    #[error("signing failed")]
    Sign,
    #[error("malformed token")]
    Malformed,
    #[error("signature check failed")]
    BadSignature,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Header {
    pub alg: String,
    pub kid: String,
    pub typ: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Claims {
    pub iss: String,
    pub iat: u64,
    pub exp: u64,
    pub aud: String,
}

pub struct JwtSigner {
    key: EcdsaKeyPair,
    key_id: String,
    issuer_id: String,
}

impl std::fmt::Debug for JwtSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JwtSigner")
            .field("key_id", &self.key_id)
            .field("issuer_id", &self.issuer_id)
            .finish_non_exhaustive()
    }
}

impl JwtSigner {
    pub fn new(key_pem: &str, key_id: &str, issuer_id: &str) -> Result<Self, JwtError> {
        let der = PrivatePkcs8KeyDer::from_pem_slice(key_pem.as_bytes()).map_err(|_| JwtError::BadKey)?;
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der.secret_pkcs8_der())
            .map_err(|_| JwtError::BadKey)?;
        Ok(Self {
            key,
            key_id: key_id.to_string(),
            issuer_id: issuer_id.to_string(),
        })
    }

    /// A token valid from `now_unix` for [`TOKEN_LIFETIME_SECS`].
    pub fn token(&self, now_unix: u64) -> Result<String, JwtError> {
        let header = Header {
            alg: "ES256".into(),
            kid: self.key_id.clone(),
            typ: "JWT".into(),
        };
        let claims = Claims {
            iss: self.issuer_id.clone(),
            iat: now_unix,
            exp: now_unix + TOKEN_LIFETIME_SECS,
            aud: AUDIENCE.into(),
        };
        let h = serde_json::to_vec(&header).map_err(|_| JwtError::Sign)?;
        let c = serde_json::to_vec(&claims).map_err(|_| JwtError::Sign)?;
        let signing_input = format!("{}.{}", URL_SAFE_NO_PAD.encode(h), URL_SAFE_NO_PAD.encode(c));
        let sig = self
            .key
            .sign(&SystemRandom::new(), signing_input.as_bytes())
            .map_err(|_| JwtError::Sign)?;
        Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref())))
    }
}

/// Verifies an ES256 token against an uncompressed P-256 public key (65 bytes)
/// and returns its header and claims. Used by the mock Apple server in tests.
pub fn verify(token: &str, public_key: &[u8]) -> Result<(Header, Claims), JwtError> {
    let mut parts = token.split('.');
    let (Some(h), Some(c), Some(s), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(JwtError::Malformed);
    };
    let sig = URL_SAFE_NO_PAD.decode(s).map_err(|_| JwtError::Malformed)?;
    let input = format!("{h}.{c}");
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, public_key)
        .verify(input.as_bytes(), &sig)
        .map_err(|_| JwtError::BadSignature)?;
    let header: Header = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(h).map_err(|_| JwtError::Malformed)?)
        .map_err(|_| JwtError::Malformed)?;
    let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(c).map_err(|_| JwtError::Malformed)?)
        .map_err(|_| JwtError::Malformed)?;
    Ok((header, claims))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> (String, Vec<u8>) {
        let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        (kp.serialize_pem(), kp.public_key_raw().to_vec())
    }

    #[test]
    fn token_round_trips_with_apple_claims() {
        let (pem, public) = key();
        let signer = JwtSigner::new(&pem, "KEY123", "issuer-uuid").unwrap();
        let token = signer.token(1_000).unwrap();
        let (h, c) = verify(&token, &public).unwrap();
        assert_eq!(
            (h.alg.as_str(), h.kid.as_str(), h.typ.as_str()),
            ("ES256", "KEY123", "JWT")
        );
        assert_eq!(c.iss, "issuer-uuid");
        assert_eq!(c.aud, AUDIENCE);
        assert_eq!(c.exp - c.iat, TOKEN_LIFETIME_SECS);
        assert!(c.exp - c.iat <= MAX_LIFETIME_SECS);
    }

    #[test]
    fn tampering_and_wrong_keys_are_detected() {
        let (pem, public) = key();
        let (_, other_public) = key();
        let token = JwtSigner::new(&pem, "K", "I").unwrap().token(5).unwrap();
        assert!(matches!(verify(&token, &other_public), Err(JwtError::BadSignature)));
        let mut parts: Vec<&str> = token.split('.').collect();
        let forged = URL_SAFE_NO_PAD.encode(br#"{"iss":"evil","iat":5,"exp":9999999999,"aud":"appstoreconnect-v1"}"#);
        parts[1] = &forged;
        assert!(matches!(verify(&parts.join("."), &public), Err(JwtError::BadSignature)));
        assert!(matches!(verify("a.b", &public), Err(JwtError::Malformed)));
    }

    #[test]
    fn bad_keys_are_rejected_and_not_echoed() {
        let err = JwtSigner::new("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----", "K", "I").unwrap_err();
        assert!(!err.to_string().contains("AAAA"));
        assert!(JwtSigner::new("garbage", "K", "I").is_err());
    }
}
