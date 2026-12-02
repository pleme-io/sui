//! Ed25519 store path signatures.
//!
//! Nix uses Ed25519 to sign store paths. Format: `keyname:base64sig`.

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use thiserror::Error;

use crate::hash::{base64_encode, decode_hash_any, HashAlgorithm};
use crate::store_path::nix_base32_encode;

/// Canonicalize a narinfo `NarHash` to the encoding Nix fingerprints with.
///
/// ── THE THIRD INSTANCE OF THIS FILE'S RECURRING BUG ──────────────────────
/// `compute_fingerprint` already canonicalizes reference ORDER and reference
/// FORM at the one place each is decided (see its doc comment). Hash ENCODING
/// was the third axis and was not canonicalized at all — the caller's string
/// went into the fingerprint verbatim.
///
/// That is a real, measured break, not a tidiness concern. Nix builds the
/// fingerprint with the narHash rendered in **Nix-base32**
/// (`Hash::to_string(Base32, true)`), while sui's own `NixHash::to_nix_string`
/// emits `<algo>:<base16>` — and its doc comment calls base16 "Nix's default
/// display format", which is true for *display* and false for *fingerprints*.
/// A cache that stored or served a hex `NarHash` therefore signed a string Nix
/// never computes, producing a well-formed signature over the wrong bytes.
///
/// Measured 2026-08-08 against the live fleet origin (rio:5000): every path it
/// served was discarded by every consumer with *"ignoring substitute … not
/// signed by any of the keys in 'trusted-public-keys'"*, even though the path
/// carried `Sig: rio-sui-1:…`, `rio-sui-1` was in `trusted-public-keys`, and
/// the recorded public key really did derive from the signing secret. The
/// signature verified against the HEX fingerprint and failed against the
/// BASE32 one — so the cache plane was silently serving nothing.
///
/// Idempotent by construction: a value already in base32 decodes and re-encodes
/// to itself, so this is safe to apply on both the signing and verifying side.
/// Fail-open on an unparseable input (return it unchanged) keeps the function
/// total — a malformed hash must surface as a verification failure, never a
/// panic inside a substituter.
fn canonical_nar_hash(nar_hash: &str) -> String {
    let (algo_str, raw) = match nar_hash.split_once(':') {
        Some((a, r)) => (a, r),
        None => ("sha256", nar_hash),
    };
    let Ok(algo) = HashAlgorithm::from_nix_str(algo_str) else {
        return nar_hash.to_string();
    };
    let Ok(bytes) = decode_hash_any(algo, raw) else {
        return nar_hash.to_string();
    };
    format!("{algo_str}:{}", nix_base32_encode(&bytes))
}

/// Trait for verifying store path signatures.
///
/// Implementations can use different Ed25519 backends (ed25519-dalek, ring, aws-lc-rs)
/// or implement custom trust policies (multi-key quorum, key rotation, HSM).
pub trait SignatureVerifier: Send + Sync {
    /// Verify a signature against a fingerprint and public key.
    fn verify(&self, fingerprint: &[u8], signature: &[u8], public_key: &[u8]) -> Result<(), SignatureError>;
}

/// Default Ed25519 signature verifier using ed25519-dalek.
pub struct Ed25519Verifier;

impl SignatureVerifier for Ed25519Verifier {
    fn verify(&self, fingerprint: &[u8], signature: &[u8], public_key: &[u8]) -> Result<(), SignatureError> {
        let key_bytes: [u8; 32] = public_key.try_into()
            .map_err(|_| SignatureError::InvalidPublicKey)?;
        let sig_bytes: [u8; 64] = signature.try_into()
            .map_err(|_| SignatureError::InvalidFormat("signature must be 64 bytes".to_string()))?;

        let verifying_key = VerifyingKey::from_bytes(&key_bytes)
            .map_err(|_| SignatureError::InvalidPublicKey)?;
        let sig = Signature::from_bytes(&sig_bytes);

        verifying_key.verify(fingerprint, &sig)
            .map_err(|_| SignatureError::VerificationFailed)
    }
}

#[derive(Debug, Error)]
pub enum SignatureError {
    #[error("invalid signature format: {0}")]
    InvalidFormat(String),
    #[error("base64 decode error")]
    Base64Decode,
    #[error("invalid public key")]
    InvalidPublicKey,
    #[error("verification failed")]
    VerificationFailed,
}

/// A parsed store path signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePathSignature {
    /// The key name (e.g., "cache.nixos.org-1").
    pub key_name: String,
    /// The raw Ed25519 signature bytes (64 bytes).
    pub signature: Vec<u8>,
}

impl StorePathSignature {
    /// Parse a signature from the `keyname:base64sig` format.
    pub fn parse(s: &str) -> Result<Self, SignatureError> {
        let (key_name, b64) = s
            .split_once(':')
            .ok_or_else(|| SignatureError::InvalidFormat("missing colon".to_string()))?;

        let signature = b64_decode(b64)
            .map_err(|_| SignatureError::Base64Decode)?;

        Ok(Self {
            key_name: key_name.to_string(),
            signature,
        })
    }

    /// Serialize to the `keyname:base64sig` format.
    #[must_use]
    pub fn to_string_repr(&self) -> String {
        self.to_string()
    }

    /// Verify this signature against a fingerprint and public key.
    ///
    /// Uses the default Ed25519 verifier. For custom verification strategies,
    /// use `verify_with()` with a custom `SignatureVerifier` implementation.
    pub fn verify(&self, fingerprint: &str, public_key: &[u8; 32]) -> Result<(), SignatureError> {
        self.verify_with(fingerprint, public_key, &Ed25519Verifier)
    }

    /// Verify using a custom `SignatureVerifier` implementation.
    pub fn verify_with(
        &self,
        fingerprint: &str,
        public_key: &[u8],
        verifier: &dyn SignatureVerifier,
    ) -> Result<(), SignatureError> {
        verifier.verify(fingerprint.as_bytes(), &self.signature, public_key)
    }
}

impl std::fmt::Display for StorePathSignature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.key_name, base64_encode(&self.signature))
    }
}

/// Compute the fingerprint string that Nix signs.
///
/// Format: `1;{storePath};{narHash};{narSize};{sortedReferences}`.
///
/// The references are sorted into Nix's canonical (lexicographic) order
/// **inside** this function, so every caller — signer and verifier alike —
/// fingerprints the same bytes regardless of the order it happens to hold
/// the references in. This is the single canonical fingerprint: a signer
/// that passes references in arbitrary order and a verifier that passes
/// them in a different order compute the identical string, so a valid
/// signature always verifies. (Nix itself sorts references before signing;
/// matching that here is what makes sui-signed paths verifiable by any Nix
/// consumer and vice versa.)
///
/// Historically this function did *not* sort, while
/// `BinaryCacheStore::verify_narinfo_signatures` sorted before calling it —
/// so a sui-signed path whose references were not already in canonical
/// order failed its own verifier. Sorting here closes that mismatch at the
/// one place the order is decided.
///
/// References are also *absolutized* **inside** this function, for the same
/// single-canonical-point reason as sorting. Nix's fingerprint uses absolute
/// `/nix/store/...` references, but a narinfo's `References:` wire field
/// carries bare basenames — so every reference is prefixed with the same store
/// directory as `store_path` (an already-absolute reference passes through
/// unchanged, so this is idempotent). This closes the second site of the
/// basename-vs-absolute mismatch the substituter accept path
/// (`verify_narinfo_signatures`) hit: doing it here means the signer, the
/// verifier, and any future caller all fingerprint the identical canonical
/// bytes regardless of the reference form they hold — a sui-signed path with
/// basename references verifies against real Nix, and the illegal
/// wrong-form fingerprint has no code path left to construct.
#[must_use]
pub fn compute_fingerprint(
    store_path: &str,
    nar_hash: &str,
    nar_size: u64,
    references: &[String],
) -> String {
    let store_dir = store_path.rsplit_once('/').map_or("/nix/store", |(dir, _)| dir);
    let mut sorted_refs: Vec<String> = references
        .iter()
        .map(|r| {
            if r.starts_with('/') {
                r.clone()
            } else {
                format!("{store_dir}/{r}")
            }
        })
        .collect();
    sorted_refs.sort_unstable();
    let refs = sorted_refs.join(",");
    // Third canonicalization, same rationale as sorting and absolutizing above:
    // decided HERE so signer, verifier and every future caller fingerprint
    // identical bytes regardless of the hash encoding they happen to hold.
    let nar_hash = canonical_nar_hash(nar_hash);
    format!("1;{store_path};{nar_hash};{nar_size};{refs}")
}

#[must_use]
pub fn any_signature_trusted(fingerprint: &str, signatures: &[String], trusted_keys: &[String]) -> bool {
    let keys: std::collections::HashMap<&str, [u8; 32]> = trusted_keys
        .iter()
        .filter_map(|k| {
            let (name, b64) = k.split_once(':')?;
            let bytes: [u8; 32] = crate::hash::base64_decode(b64).ok()?.try_into().ok()?;
            Some((name, bytes))
        })
        .collect();
    signatures.iter().any(|sig| {
        StorePathSignature::parse(sig)
            .ok()
            .and_then(|parsed| keys.get(parsed.key_name.as_str()).map(|key| parsed.verify(fingerprint, key).is_ok()))
            .unwrap_or(false)
    })
}

/// Base64 decode using the `base64` crate.
fn b64_decode(input: &str) -> Result<Vec<u8>, ()> {
    crate::hash::base64_decode(input).map_err(|_| ())
}

// ── Secret keys: the `keyname:base64(seed || public)` format ─────────
//
// THE ONE PLACE THIS FORMAT IS PARSED OR EMITTED. Before this existed the
// codebase carried FIVE hand-rolled implementations of it and they did not
// agree: `sui key generate-secret`, `sui key convert-secret-to-public`,
// `sui store sign-manifest` and `sui store sign` all used a bare 32-byte
// seed, while `sui-cache`'s CacheSigner used the correct 64-byte nix layout.
//
// The consequence was not a cosmetic split. `sui key generate-secret`
// emitted a key that sui's OWN cache signer rejected
// (`expected 64 bytes, got 32`), and that nix rejected too
// (`error: secret key is not valid`) -- so the pleme-io-native binary could
// not mint a key for the pleme-io-native cache, and the operator had to keep
// cppnix installed to do it. Two self-consistent islands, each with passing
// tests, neither able to read the other.
//
// THE LAYOUT (cppnix, `nix key generate-secret`): base64 over 64 bytes,
// being the 32-byte ed25519 seed followed by its 32-byte public key. The
// trailing half is redundant -- it is derivable from the seed -- which is
// exactly why a 32-byte-seed implementation round-trips happily against
// itself and fails against everything else.
pub const SECRET_KEY_LEN: usize = 64;

/// Length of a bare ed25519 seed, the legacy sui-only encoding.
pub const SEED_LEN: usize = 32;

#[must_use]
pub fn generate_signing_key() -> ed25519_dalek::SigningKey {
    let mut seed = [0u8; SEED_LEN];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut seed);
    ed25519_dalek::SigningKey::from_bytes(&seed)
}

/// A nix-compatible ed25519 secret key: `keyname:base64(seed || public)`.
#[derive(Clone)]
pub struct SecretKey {
    key_name: String,
    signing_key: ed25519_dalek::SigningKey,
}

impl core::fmt::Debug for SecretKey {
    /// Never renders the key material -- a `{:?}` in a log line is one of the
    /// two ways a signing key escapes (the other is argv).
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SecretKey")
            .field("key_name", &self.key_name)
            .field("signing_key", &"<redacted>")
            .finish()
    }
}

impl SecretKey {
    /// Generate a fresh key pair from the OS CSPRNG.
    #[must_use]
    pub fn generate(key_name: impl Into<String>) -> Self {
        Self {
            key_name: key_name.into(),
            signing_key: generate_signing_key(),
        }
    }

    /// Wrap an existing signing key under a name.
    #[must_use]
    pub fn from_signing_key(key_name: impl Into<String>, signing_key: ed25519_dalek::SigningKey) -> Self {
        Self { key_name: key_name.into(), signing_key }
    }

    /// Parse `keyname:base64(...)`.
    ///
    /// Accepts BOTH encodings, deliberately:
    ///   * 64 bytes -- the canonical cppnix layout, `seed || public`;
    ///   * 32 bytes -- a bare seed, which is what sui itself emitted before
    ///     this type existed. Accepting it keeps every key already minted by
    ///     an older sui working. Lengths are distinct, so this is unambiguous
    ///     rather than a guess.
    ///
    /// Emission is always canonical (`to_secret_string`), so a legacy key
    /// upgrades in place the first time it is rewritten -- liberal on read,
    /// strict on write.
    ///
    /// # Errors
    ///
    /// `InvalidFormat` when the colon is missing, the base64 is bad, the
    /// length is neither 32 nor 64, or -- on a 64-byte key -- the trailing
    /// public half does not match the one derived from the seed. cppnix does
    /// not make that last check (it recomputes from the seed and ignores the
    /// stored half), so a corrupted pair silently signs with the wrong
    /// identity there and is refused here. That is a deliberate strictness,
    /// not a compatibility gap: no correctly-generated key can trip it.
    pub fn parse(s: &str) -> Result<Self, SignatureError> {
        let (key_name, b64) = s.trim().split_once(':').ok_or_else(|| {
            SignatureError::InvalidFormat("secret key: expected `<name>:<base64>`".to_string())
        })?;

        let decoded = b64_decode(b64).map_err(|()| SignatureError::Base64Decode)?;

        let seed: [u8; SEED_LEN] = match decoded.len() {
            SECRET_KEY_LEN | SEED_LEN => decoded[..SEED_LEN]
                .try_into()
                .map_err(|_| SignatureError::InvalidFormat("secret key: seed slice".to_string()))?,
            n => {
                return Err(SignatureError::InvalidFormat(format!(
                    "secret key: expected {SECRET_KEY_LEN} bytes (nix) or {SEED_LEN} (bare seed), got {n}"
                )))
            }
        };

        let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);

        if decoded.len() == SECRET_KEY_LEN
            && decoded[SEED_LEN..] != signing_key.verifying_key().to_bytes()[..]
        {
            return Err(SignatureError::InvalidFormat(
                "secret key: trailing public half does not match the seed".to_string(),
            ));
        }

        Ok(Self { key_name: key_name.to_string(), signing_key })
    }

    /// The key name.
    #[must_use]
    pub fn key_name(&self) -> &str {
        &self.key_name
    }

    /// The underlying signing key.
    #[must_use]
    pub fn signing_key(&self) -> &ed25519_dalek::SigningKey {
        &self.signing_key
    }

    /// The public half.
    #[must_use]
    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing_key.verifying_key()
    }

    /// Render as `keyname:base64(seed || public)` -- always the canonical
    /// 64-byte nix layout, whatever this key was parsed from.
    #[must_use]
    pub fn to_secret_string(&self) -> String {
        let mut combined = Vec::with_capacity(SECRET_KEY_LEN);
        combined.extend_from_slice(self.signing_key.as_bytes());
        combined.extend_from_slice(&self.verifying_key().to_bytes());
        format!("{}:{}", self.key_name, base64_encode(&combined))
    }

    /// Render the public half as `keyname:base64pubkey`.
    #[must_use]
    pub fn to_public_string(&self) -> String {
        format!("{}:{}", self.key_name, base64_encode(&self.verifying_key().to_bytes()))
    }

    #[must_use]
    pub fn sign_fingerprint(&self, fingerprint: &str) -> String {
        use ed25519_dalek::Signer;
        StorePathSignature {
            key_name: self.key_name.clone(),
            signature: self.signing_key.sign(fingerprint.as_bytes()).to_bytes().to_vec(),
        }
        .to_string_repr()
    }
}

#[cfg(test)]
mod secret_key_tests {
    use super::*;

    #[test]
    fn generated_key_is_canonical_64_bytes() {
        let k = SecretKey::generate("t");
        let rendered = k.to_secret_string();
        let (_, b64) = rendered.split_once(':').unwrap();
        assert_eq!(b64_decode(b64).unwrap().len(), SECRET_KEY_LEN);
    }

    #[test]
    fn fixed_seed_key_and_signature_bytes_are_pinned() {
        let k = SecretKey::from_signing_key("pin", ed25519_dalek::SigningKey::from_bytes(&[7u8; SEED_LEN]));
        let fingerprint = compute_fingerprint(
            "/nix/store/abc-hello-2.12.1",
            "sha256:deadbeef",
            226552,
            &["glibc-2.37".to_string()],
        );
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let public = k.to_public_string();
        let (public_name, public_b64) = public.split_once(':').unwrap();
        assert_eq!(public_name, "pin");
        assert_eq!(
            hex(&b64_decode(public_b64).unwrap()),
            "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c"
        );
        let signed = k.sign_fingerprint(&fingerprint);
        let (signed_name, signed_b64) = signed.split_once(':').unwrap();
        assert_eq!(signed_name, "pin");
        assert_eq!(
            hex(&b64_decode(signed_b64).unwrap()),
            concat!(
                "6d392564be997baa08ae2c0bc9aeeb43787827e7fc5e52c3fc4e068c2ff49bfb",
                "6cca102c7c506ff14a52f53d8902e1b85390aaed69b013a7282c9bb05323190d"
            )
        );
    }

    #[test]
    fn round_trips_through_parse() {
        let k = SecretKey::generate("round");
        let s = k.to_secret_string();
        let back = SecretKey::parse(&s).unwrap();
        assert_eq!(back.to_secret_string(), s);
        assert_eq!(back.to_public_string(), k.to_public_string());
        assert_eq!(back.key_name(), "round");
    }

    #[test]
    fn legacy_bare_seed_is_accepted_and_upgraded() {
        // What sui emitted before this type existed: name + base64(seed).
        let k = SecretKey::generate("legacy");
        let legacy = format!("legacy:{}", base64_encode(k.signing_key().as_bytes()));
        let parsed = SecretKey::parse(&legacy).unwrap();
        // Same identity...
        assert_eq!(parsed.to_public_string(), k.to_public_string());
        // ...re-emitted in the canonical layout.
        assert_eq!(parsed.to_secret_string(), k.to_secret_string());
        assert_ne!(parsed.to_secret_string(), legacy);
    }

    #[test]
    fn rejects_mismatched_public_half() {
        let a = SecretKey::generate("a");
        let b = SecretKey::generate("b");
        let mut bytes = a.signing_key().as_bytes().to_vec();
        bytes.extend_from_slice(&b.verifying_key().to_bytes()); // wrong half
        let forged = format!("a:{}", base64_encode(&bytes));
        assert!(SecretKey::parse(&forged).is_err());
    }

    #[test]
    fn rejects_wrong_length_and_missing_colon() {
        assert!(SecretKey::parse("nocolon").is_err());
        assert!(SecretKey::parse(&format!("x:{}", base64_encode(&[0u8; 16]))).is_err());
        assert!(SecretKey::parse("x:!!!not-base64!!!").is_err());
    }

    #[test]
    fn debug_does_not_leak_key_material() {
        let k = SecretKey::generate("secretive");
        let rendered = format!("{k:?}");
        assert!(rendered.contains("secretive"));
        assert!(rendered.contains("<redacted>"));
        let minted = k.to_secret_string();
        let (_, b64) = minted.split_once(':').unwrap();
        assert!(!rendered.contains(b64));
    }

    /// The canonical cppnix layout -- `base64(seed || public)` -- built from a
    /// FIXED seed rather than a pinned real key.
    ///
    /// An earlier draft embedded the literal output of `nix key
    /// generate-secret` here. The commit hook refused it, correctly: a real
    /// ed25519 secret in the tree is a real secret regardless of intent, and a
    /// checked-in key shape trains every future reader and scanner to wave the
    /// warning through. Constructing it proves the same parse contract, and
    /// the proof against ACTUAL nix output lives where it belongs -- in
    /// sui-spec/tests/sui_vs_nix_parity.rs, which runs the nix binary itself.
    #[test]
    fn parses_canonical_nix_layout() {
        let seed = [7u8; SEED_LEN];
        let sk = ed25519_dalek::SigningKey::from_bytes(&seed);
        let mut raw = seed.to_vec();
        raw.extend_from_slice(&sk.verifying_key().to_bytes());
        let encoded = format!("fixture:{}", base64_encode(&raw));

        let k = SecretKey::parse(&encoded).expect("canonical 64-byte layout must parse");
        assert_eq!(k.key_name(), "fixture");
        assert_eq!(
            k.to_secret_string(),
            encoded,
            "re-emission of a canonical key must be byte-identical"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    #[test]
    fn parse_signature() {
        // 64 bytes = 86 base64 chars + "==" padding
        let sig_str = "cache.nixos.org-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
        let sig = StorePathSignature::parse(sig_str).unwrap();
        assert_eq!(sig.key_name, "cache.nixos.org-1");
        assert_eq!(sig.signature.len(), 64);
    }

    #[test]
    fn roundtrip_signature_format() {
        let sig = StorePathSignature {
            key_name: "test-key-1".to_string(),
            signature: vec![0u8; 64],
        };
        let s = sig.to_string_repr();
        let parsed = StorePathSignature::parse(&s).unwrap();
        assert_eq!(parsed.key_name, sig.key_name);
        assert_eq!(parsed.signature, sig.signature);
    }

    #[test]
    fn sign_and_verify() {
        use ed25519_dalek::Signer;

        let signing_key = SigningKey::from_bytes(&[1u8; 32]);
        let verifying_key = signing_key.verifying_key();

        let fingerprint = compute_fingerprint(
            "/nix/store/abc-hello-2.12.1",
            "sha256:deadbeef",
            226552,
            &["glibc-2.37".to_string()],
        );

        let sig = signing_key.sign(fingerprint.as_bytes());

        let store_sig = StorePathSignature {
            key_name: "test-key".to_string(),
            signature: sig.to_bytes().to_vec(),
        };

        assert!(store_sig.verify(&fingerprint, verifying_key.as_bytes()).is_ok());
    }

    #[test]
    fn verify_wrong_fingerprint() {
        use ed25519_dalek::Signer;

        let signing_key = SigningKey::from_bytes(&[2u8; 32]);
        let verifying_key = signing_key.verifying_key();

        let fingerprint = "1;/nix/store/abc;sha256:aaa;100;";
        let sig = signing_key.sign(fingerprint.as_bytes());

        let store_sig = StorePathSignature {
            key_name: "test-key".to_string(),
            signature: sig.to_bytes().to_vec(),
        };

        assert!(store_sig.verify("wrong fingerprint", verifying_key.as_bytes()).is_err());
    }

    #[test]
    fn compute_fingerprint_format() {
        // Basename references are absolutized to the store dir of store_path
        // (Nix's canonical fingerprint form) — the second-site fix matching the
        // substituter accept path, so sui-signed paths verify against real Nix.
        let fp = compute_fingerprint(
            "/nix/store/abc-hello",
            "sha256:deadbeef",
            1024,
            &["dep1".to_string(), "dep2".to_string()],
        );
        assert_eq!(
            fp,
            "1;/nix/store/abc-hello;sha256:deadbeef;1024;/nix/store/dep1,/nix/store/dep2"
        );
        // Already-absolute references pass through unchanged (idempotent), so a
        // caller that pre-absolutized (the accept path) computes the identical
        // fingerprint.
        let fp_abs = compute_fingerprint(
            "/nix/store/abc-hello",
            "sha256:deadbeef",
            1024,
            &["/nix/store/dep1".to_string(), "/nix/store/dep2".to_string()],
        );
        assert_eq!(fp_abs, fp);
    }

    #[test]
    fn invalid_signature_format() {
        assert!(StorePathSignature::parse("no-colon-here").is_err());
    }

    #[test]
    fn multiple_signatures_on_same_path() {
        use ed25519_dalek::Signer;

        let fingerprint = compute_fingerprint(
            "/nix/store/abc-hello-2.12.1",
            "sha256:deadbeef",
            226552,
            &["glibc-2.37".to_string()],
        );

        // Two different signing keys
        let key1 = SigningKey::from_bytes(&[1u8; 32]);
        let key2 = SigningKey::from_bytes(&[2u8; 32]);
        let vk1 = key1.verifying_key();
        let vk2 = key2.verifying_key();

        let sig1 = StorePathSignature {
            key_name: "cache.nixos.org-1".to_string(),
            signature: key1.sign(fingerprint.as_bytes()).to_bytes().to_vec(),
        };
        let sig2 = StorePathSignature {
            key_name: "my-cache-1".to_string(),
            signature: key2.sign(fingerprint.as_bytes()).to_bytes().to_vec(),
        };

        // Both should verify against their own key
        assert!(sig1.verify(&fingerprint, vk1.as_bytes()).is_ok());
        assert!(sig2.verify(&fingerprint, vk2.as_bytes()).is_ok());

        // Cross-verification should fail
        assert!(sig1.verify(&fingerprint, vk2.as_bytes()).is_err());
        assert!(sig2.verify(&fingerprint, vk1.as_bytes()).is_err());
    }

    #[test]
    fn signature_with_very_long_key_name() {
        let long_name = "a".repeat(500);
        let sig = StorePathSignature {
            key_name: long_name.clone(),
            signature: vec![0u8; 64],
        };
        let s = sig.to_string_repr();
        assert!(s.starts_with(&long_name));
        let parsed = StorePathSignature::parse(&s).unwrap();
        assert_eq!(parsed.key_name, long_name);
    }

    #[test]
    fn fingerprint_with_empty_references() {
        let fp = compute_fingerprint(
            "/nix/store/abc-hello",
            "sha256:deadbeef",
            1024,
            &[],
        );
        assert_eq!(fp, "1;/nix/store/abc-hello;sha256:deadbeef;1024;");
    }

    #[test]
    fn fingerprint_with_many_references() {
        let refs: Vec<String> = (0..20)
            .map(|i| format!("dep-{i:02}"))
            .collect();
        let fp = compute_fingerprint(
            "/nix/store/abc-hello",
            "sha256:deadbeef",
            1024,
            &refs,
        );
        // Should contain all 20 references comma-separated
        let parts: Vec<&str> = fp.split(';').collect();
        assert_eq!(parts.len(), 5);
        let ref_part = parts[4];
        let ref_entries: Vec<&str> = ref_part.split(',').collect();
        assert_eq!(ref_entries.len(), 20);
        assert_eq!(ref_entries[0], "/nix/store/dep-00");
        assert_eq!(ref_entries[19], "/nix/store/dep-19");
    }

    #[test]
    fn signature_roundtrip_with_nonzero_bytes() {
        let sig = StorePathSignature {
            key_name: "test-key-1".to_string(),
            signature: (0..64).collect::<Vec<u8>>(),
        };
        let s = sig.to_string_repr();
        let parsed = StorePathSignature::parse(&s).unwrap();
        assert_eq!(parsed.key_name, sig.key_name);
        assert_eq!(parsed.signature, sig.signature);
    }

    // ── Mock verifiers ────────────────────────────────────

    struct AlwaysValidVerifier;
    impl SignatureVerifier for AlwaysValidVerifier {
        fn verify(&self, _: &[u8], _: &[u8], _: &[u8]) -> Result<(), SignatureError> { Ok(()) }
    }

    struct AlwaysInvalidVerifier;
    impl SignatureVerifier for AlwaysInvalidVerifier {
        fn verify(&self, _: &[u8], _: &[u8], _: &[u8]) -> Result<(), SignatureError> {
            Err(SignatureError::VerificationFailed)
        }
    }

    #[test]
    fn verify_with_always_valid() {
        let sig = StorePathSignature { key_name: "k".into(), signature: vec![0; 64] };
        assert!(sig.verify_with("fp", &[0; 32], &AlwaysValidVerifier).is_ok());
    }

    #[test]
    fn verify_with_always_invalid() {
        let sig = StorePathSignature { key_name: "k".into(), signature: vec![0; 64] };
        assert!(sig.verify_with("fp", &[0; 32], &AlwaysInvalidVerifier).is_err());
    }

    #[test]
    fn verifier_object_safe() {
        fn _assert(_: &dyn SignatureVerifier) {}
        _assert(&AlwaysValidVerifier);
    }

    // ── StorePathSignature error cases ───────────────────

    #[test]
    fn parse_empty_string() {
        assert!(StorePathSignature::parse("").is_err());
    }

    #[test]
    fn parse_only_colon() {
        let sig = StorePathSignature::parse(":");
        // ":" has empty key_name and empty base64 → decode yields empty vec
        assert!(sig.is_ok());
        let s = sig.unwrap();
        assert_eq!(s.key_name, "");
        assert!(s.signature.is_empty());
    }

    #[test]
    fn parse_invalid_base64_after_colon() {
        let result = StorePathSignature::parse("key:!!!not-base64!!!");
        assert!(result.is_err());
    }

    // ── compute_fingerprint edge cases ──────────────────

    #[test]
    fn fingerprint_with_single_reference() {
        let fp = compute_fingerprint("/nix/store/abc", "sha256:xxx", 500, &["dep".to_string()]);
        assert_eq!(fp, "1;/nix/store/abc;sha256:xxx;500;/nix/store/dep");
    }

    #[test]
    fn fingerprint_with_zero_nar_size() {
        let fp = compute_fingerprint("/nix/store/empty", "sha256:000", 0, &[]);
        assert_eq!(fp, "1;/nix/store/empty;sha256:000;0;");
    }

    #[test]
    fn fingerprint_with_large_nar_size() {
        let fp = compute_fingerprint("/nix/store/big", "sha256:aaa", u64::MAX, &[]);
        assert!(fp.contains(&u64::MAX.to_string()));
    }

    // ── Ed25519Verifier direct tests ────────────────────

    #[test]
    fn ed25519_verifier_invalid_key_length() {
        let verifier = Ed25519Verifier;
        let result = verifier.verify(b"data", &[0; 64], &[0; 16]);
        assert!(result.is_err());
    }

    #[test]
    fn ed25519_verifier_invalid_signature_length() {
        let verifier = Ed25519Verifier;
        let result = verifier.verify(b"data", &[0; 32], &[0; 32]);
        assert!(result.is_err());
    }

    // ── to_string_repr / parse roundtrip ────────────────

    #[test]
    fn to_string_repr_format() {
        let sig = StorePathSignature {
            key_name: "cache.nixos.org-1".to_string(),
            signature: vec![1; 64],
        };
        let s = sig.to_string_repr();
        assert!(s.starts_with("cache.nixos.org-1:"));
        assert!(s.len() > "cache.nixos.org-1:".len());
    }

    // ── Display trait ────────────────────────────────────

    #[test]
    fn display_trait_matches_to_string_repr() {
        let sig = StorePathSignature {
            key_name: "k".to_string(),
            signature: vec![0xab; 64],
        };
        let displayed = format!("{sig}");
        let manual = sig.to_string_repr();
        assert_eq!(displayed, manual);
    }

    // ── Tampered signatures ──────────────────────────────

    #[test]
    fn verify_with_tampered_signature() {
        use ed25519_dalek::Signer;
        let signing_key = SigningKey::from_bytes(&[3u8; 32]);
        let verifying_key = signing_key.verifying_key();

        let fingerprint = "1;/nix/store/abc;sha256:def;100;";
        let mut sig_bytes = signing_key.sign(fingerprint.as_bytes()).to_bytes().to_vec();

        // Flip a bit in the signature
        sig_bytes[0] ^= 0x01;

        let store_sig = StorePathSignature {
            key_name: "k".to_string(),
            signature: sig_bytes,
        };

        let result = store_sig.verify(fingerprint, verifying_key.as_bytes());
        assert!(result.is_err());
        match result {
            Err(SignatureError::VerificationFailed) => {}
            other => panic!("expected VerificationFailed, got {other:?}"),
        }
    }

    #[test]
    fn verify_with_truncated_signature_fails() {
        let store_sig = StorePathSignature {
            key_name: "k".to_string(),
            signature: vec![0u8; 32], // half size
        };
        let result = store_sig.verify("fp", &[0u8; 32]);
        assert!(result.is_err());
    }

    #[test]
    fn verify_with_oversized_signature_fails() {
        let store_sig = StorePathSignature {
            key_name: "k".to_string(),
            signature: vec![0u8; 128], // too big
        };
        let result = store_sig.verify("fp", &[0u8; 32]);
        assert!(result.is_err());
    }

    // ── Tampered public keys ─────────────────────────────

    #[test]
    fn verify_with_zero_public_key_fails() {
        use ed25519_dalek::Signer;
        let signing_key = SigningKey::from_bytes(&[5u8; 32]);
        let fingerprint = "fingerprint";
        let sig = signing_key.sign(fingerprint.as_bytes());

        let store_sig = StorePathSignature {
            key_name: "k".to_string(),
            signature: sig.to_bytes().to_vec(),
        };

        // All-zero key — even if technically a valid Ed25519 point form,
        // the signature should not verify against it.
        let result = store_sig.verify(fingerprint, &[0u8; 32]);
        assert!(result.is_err());
    }

    #[test]
    fn verify_with_random_public_key_fails() {
        use ed25519_dalek::Signer;
        let signing_key = SigningKey::from_bytes(&[6u8; 32]);
        let other_key = SigningKey::from_bytes(&[7u8; 32]);

        let fingerprint = "fp";
        let sig = signing_key.sign(fingerprint.as_bytes());
        let store_sig = StorePathSignature {
            key_name: "k".to_string(),
            signature: sig.to_bytes().to_vec(),
        };

        let result = store_sig.verify(fingerprint, other_key.verifying_key().as_bytes());
        assert!(result.is_err());
    }

    // ── parse() error variants ───────────────────────────

    #[test]
    fn parse_signature_no_colon_error_variant() {
        match StorePathSignature::parse("just-a-key-name") {
            Err(SignatureError::InvalidFormat(s)) => assert!(s.contains("colon")),
            other => panic!("expected InvalidFormat, got {other:?}"),
        }
    }

    #[test]
    fn parse_signature_invalid_base64_error_variant() {
        match StorePathSignature::parse("k:!!!not-base64!!!") {
            Err(SignatureError::Base64Decode) => {}
            other => panic!("expected Base64Decode, got {other:?}"),
        }
    }

    // ── compute_fingerprint various inputs ───────────────

    #[test]
    fn fingerprint_format_with_spaces_in_path() {
        let fp = compute_fingerprint("/nix/store/abc with spaces", "sha256:abc", 1, &[]);
        assert_eq!(fp, "1;/nix/store/abc with spaces;sha256:abc;1;");
    }

    #[test]
    fn fingerprint_with_three_references_comma_separated() {
        let refs = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let fp = compute_fingerprint("/nix/store/p", "h", 1, &refs);
        assert!(fp.ends_with(";/nix/store/a,/nix/store/b,/nix/store/c"));
    }

    // ── Ref-ordering canonicalization (the latent-bug fix) ──────

    #[test]
    fn fingerprint_sorts_unsorted_references() {
        // Unsorted input must produce the SAME canonical fingerprint as the
        // sorted input — this is the property the signer and verifier rely on.
        let unsorted = vec!["c".to_string(), "a".to_string(), "b".to_string()];
        let fp = compute_fingerprint("/nix/store/p", "h", 1, &unsorted);
        assert!(fp.ends_with(";/nix/store/a,/nix/store/b,/nix/store/c"), "references must be sorted, got {fp}");
    }

    #[test]
    fn fingerprint_order_independent() {
        // Any permutation of the same references yields the identical
        // fingerprint — so a signature made over one order verifies against
        // any other order.
        let a = compute_fingerprint("/p", "h", 1, &["z".into(), "a".into(), "m".into()]);
        let b = compute_fingerprint("/p", "h", 1, &["a".into(), "m".into(), "z".into()]);
        let c = compute_fingerprint("/p", "h", 1, &["m".into(), "z".into(), "a".into()]);
        assert_eq!(a, b);
        assert_eq!(b, c);
    }

    #[test]
    fn fingerprint_sorts_full_store_paths() {
        // Real references are full /nix/store paths; canonical order is
        // lexicographic over the full string.
        let refs = vec![
            "/nix/store/zzz-b".to_string(),
            "/nix/store/aaa-a".to_string(),
        ];
        let fp = compute_fingerprint("/nix/store/x-pkg", "sha256:h", 1, &refs);
        assert!(fp.ends_with(";/nix/store/aaa-a,/nix/store/zzz-b"), "got {fp}");
    }

    // ── Ed25519Verifier trait method tests ───────────────

    #[test]
    fn ed25519_verifier_correct_size_inputs_with_invalid_data() {
        let verifier = Ed25519Verifier;
        // Correct sizes (64-byte sig, 32-byte key) but garbage data
        let result = verifier.verify(b"data", &[0u8; 64], &[0u8; 32]);
        // Should fail at verification step since data doesn't match
        assert!(result.is_err());
    }

    #[test]
    fn ed25519_verifier_short_key_returns_invalid_public_key() {
        let verifier = Ed25519Verifier;
        let result = verifier.verify(b"data", &[0u8; 64], &[0u8; 16]);
        match result {
            Err(SignatureError::InvalidPublicKey) => {}
            other => panic!("expected InvalidPublicKey, got {other:?}"),
        }
    }

    #[test]
    fn ed25519_verifier_short_signature_returns_invalid_format() {
        let verifier = Ed25519Verifier;
        let result = verifier.verify(b"data", &[0u8; 32], &[0u8; 32]);
        match result {
            Err(SignatureError::InvalidFormat(s)) => assert!(s.contains("64 bytes")),
            other => panic!("expected InvalidFormat, got {other:?}"),
        }
    }

    // ── verify_with custom verifier ──────────────────────

    struct CountingVerifier {
        count: std::cell::Cell<usize>,
    }

    impl CountingVerifier {
        fn new() -> Self {
            Self { count: std::cell::Cell::new(0) }
        }
    }

    // SAFETY: Cell is not Sync, so we can't use it through Send + Sync.
    // For the test we use atomics instead.
    struct AtomicCountingVerifier {
        count: std::sync::atomic::AtomicUsize,
    }

    impl AtomicCountingVerifier {
        fn new() -> Self {
            Self { count: std::sync::atomic::AtomicUsize::new(0) }
        }
        fn count(&self) -> usize {
            self.count.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl SignatureVerifier for AtomicCountingVerifier {
        fn verify(&self, _: &[u8], _: &[u8], _: &[u8]) -> Result<(), SignatureError> {
            self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn verify_with_custom_verifier_invokes_verify_method() {
        let counter = AtomicCountingVerifier::new();
        let sig = StorePathSignature {
            key_name: "k".to_string(),
            signature: vec![0u8; 64],
        };
        sig.verify_with("fp", &[0u8; 32], &counter).unwrap();
        sig.verify_with("fp", &[0u8; 32], &counter).unwrap();
        assert_eq!(counter.count(), 2);
    }

    // Counts unused but non-blocking — silence dead-code warning.
    #[test]
    fn _counting_verifier_unused_field_workaround() {
        let v = CountingVerifier::new();
        v.count.set(1);
        assert_eq!(v.count.get(), 1);
    }

    // ── Roundtrip via Display ────────────────────────────

    #[test]
    fn signature_clone_eq() {
        let sig = StorePathSignature {
            key_name: "k".to_string(),
            signature: vec![1, 2, 3, 4, 5],
        };
        let cloned = sig.clone();
        assert_eq!(sig, cloned);
    }

    // ── compute_fingerprint with very long inputs ────────

    #[test]
    fn fingerprint_with_long_store_path_and_hash() {
        let path = format!("/nix/store/{}", "a".repeat(200));
        // 64 zeros IS a well-formed sha256 hex digest, so this is no longer
        // passed through verbatim: `canonical_nar_hash` decodes it and renders
        // Nix-base32, which is what Nix fingerprints with. This assertion used
        // to require the HEX form to survive into the fingerprint — i.e. it
        // pinned the very bug that made rio's cache serve unverifiable
        // signatures. It now pins the canonical form instead.
        let hash = format!("sha256:{}", "0".repeat(64));
        let fp = compute_fingerprint(&path, &hash, 999_999_999, &[]);
        assert!(fp.contains(&path));
        let canonical = format!("sha256:{}", nix_base32_encode(&[0u8; 32]));
        assert!(
            fp.contains(&canonical),
            "fingerprint must carry the base32 hash; got {fp}"
        );
        assert!(
            !fp.contains(&hash),
            "the raw hex form must NOT survive canonicalization"
        );
    }

    #[test]
    fn canonical_nar_hash_is_idempotent_and_fails_open() {
        // Already-base32 input round-trips unchanged — this is what makes the
        // normalization safe to apply on both the signing and verifying side.
        let b32 = format!("sha256:{}", nix_base32_encode(&[0u8; 32]));
        assert_eq!(canonical_nar_hash(&b32), b32);

        // hex and base32 of the same digest converge on one string.
        let hex = format!("sha256:{}", "0".repeat(64));
        assert_eq!(canonical_nar_hash(&hex), b32);

        // Garbage is returned unchanged rather than panicking: a malformed
        // hash must surface as a verification FAILURE, never a crash inside a
        // substituter. ("sha256:2222" is exactly this shape, and several
        // fixtures in this file rely on it.)
        assert_eq!(canonical_nar_hash("sha256:2222"), "sha256:2222");
        assert_eq!(canonical_nar_hash("not-a-hash"), "not-a-hash");
    }

    // ── Real signing-then-verify with multiple key bytes ──

    #[test]
    fn sign_verify_multiple_distinct_keys() {
        use ed25519_dalek::Signer;
        for seed_byte in [10u8, 20, 30, 40, 50] {
            let signing_key = SigningKey::from_bytes(&[seed_byte; 32]);
            let verifying_key = signing_key.verifying_key();
            let fingerprint = format!("1;/nix/store/p-{seed_byte};sha256:h;100;");
            let sig = signing_key.sign(fingerprint.as_bytes());
            let store_sig = StorePathSignature {
                key_name: format!("k{seed_byte}"),
                signature: sig.to_bytes().to_vec(),
            };
            assert!(
                store_sig.verify(&fingerprint, verifying_key.as_bytes()).is_ok(),
                "key seed {seed_byte} should verify",
            );
        }
    }

    // ── parse + verify integration ───────────────────────

    #[test]
    fn parse_then_verify_roundtrip() {
        use ed25519_dalek::Signer;
        let signing_key = SigningKey::from_bytes(&[42u8; 32]);
        let verifying_key = signing_key.verifying_key();

        let fingerprint = "1;/nix/store/abc;sha256:def;1024;";
        let raw_sig = signing_key.sign(fingerprint.as_bytes());
        let original = StorePathSignature {
            key_name: "test-k".to_string(),
            signature: raw_sig.to_bytes().to_vec(),
        };

        // Serialize, then parse, then verify
        let s = original.to_string_repr();
        let parsed = StorePathSignature::parse(&s).unwrap();
        assert_eq!(parsed, original);

        assert!(parsed.verify(fingerprint, verifying_key.as_bytes()).is_ok());
    }

    // ── b64_decode wrapper test ──────────────────────────

    #[test]
    fn b64_decode_helper_returns_error_on_garbage() {
        // Test the b64_decode helper indirectly via parse()
        let result = StorePathSignature::parse("k:zzz!!!");
        assert!(result.is_err());
    }
}
