//! Pure-Rust `#![no_std]` capability signature algorithms, key identity binding,
//! and verification supporting FIPS 204 ML-DSA-87 alongside Ed25519 for
//! post-quantum migration overlap.
//!
//! This module performs no I/O, reads no ambient clock or OS randomness, and
//! forbids unsafe code. Callers supply all message bytes, key material, and
//! signing seeds explicitly as values.

use alloc::boxed::Box;
use alloc::string::String;
use core::fmt;

use ed25519_dalek::Signer as Ed25519DalekSigner;
use fips204::ml_dsa_87;
use fips204::traits::KeyGen as Fips204KeyGen;
use fips204::traits::SerDes as Fips204SerDes;
use fips204::traits::Signer as Fips204Signer;
use fips204::traits::Verifier as Fips204Verifier;
use zeroize::Zeroize;

/// Wire algorithm identifier for classical Ed25519 capability signatures.
pub const ALG_ED25519: &str = "EdDSA";
/// Wire algorithm identifier for FIPS 204 ML-DSA-87 capability signatures.
pub const ALG_ML_DSA_87: &str = "ML-DSA-87";

/// Exact Ed25519 public key byte length.
pub const ED25519_PUBLIC_KEY_BYTES: usize = 32;
/// Exact Ed25519 secret key seed byte length.
pub const ED25519_SECRET_KEY_BYTES: usize = 32;
/// Exact Ed25519 signature byte length.
pub const ED25519_SIGNATURE_BYTES: usize = 64;

/// Exact FIPS 204 ML-DSA-87 raw public key byte length (`2592` bytes).
pub const ML_DSA_87_PUBLIC_KEY_BYTES: usize = ml_dsa_87::PK_LEN;
/// Exact FIPS 204 ML-DSA-87 raw private key byte length (`4896` bytes).
pub const ML_DSA_87_SECRET_KEY_BYTES: usize = ml_dsa_87::SK_LEN;
/// Exact FIPS 204 ML-DSA-87 raw signature byte length (`4627` bytes).
pub const ML_DSA_87_SIGNATURE_BYTES: usize = ml_dsa_87::SIG_LEN;
/// Required seed byte length for deterministic FIPS 204 keygen and signing.
pub const ML_DSA_87_SEED_BYTES: usize = 32;

/// Fixed BLAKE3 key-identity digest byte length.
pub const KEY_IDENTITY_DIGEST_BYTES: usize = 32;

/// Canonical empty FIPS 204 context string `&[]` used for all ML-DSA-87 signatures.
pub const FIPS_204_EMPTY_CONTEXT: &[u8; 0] = b"";

const KEY_IDENTITY_DOMAIN: &[u8] = b"ucan-core/signature-key-identity/v1";
const DID_KEY_ED25519_BLAKE3_PREFIX: &str = "did:key:ed25519:blake3:";
const DID_KEY_ML_DSA_87_BLAKE3_PREFIX: &str = "did:key:ml-dsa-87:blake3:";
const REDACTED: &str = "<redacted>";
const HEX_CHARS_PER_BYTE: usize = 2;
const HEX_RADIX: usize = 16;
const NIBBLE_BITS: u32 = 4;
const LOW_NIBBLE_MASK: u8 = 0x0f;

const _: () = assert!(ED25519_PUBLIC_KEY_BYTES == 32);
const _: () = assert!(ED25519_SECRET_KEY_BYTES == 32);
const _: () = assert!(ED25519_SIGNATURE_BYTES == 64);
const _: () = assert!(ML_DSA_87_PUBLIC_KEY_BYTES == 2592);
const _: () = assert!(ML_DSA_87_SECRET_KEY_BYTES == 4896);
const _: () = assert!(ML_DSA_87_SIGNATURE_BYTES == 4627);
const _: () = assert!(ML_DSA_87_SEED_BYTES == 32);
const _: () = assert!(KEY_IDENTITY_DIGEST_BYTES == 32);

/// Closed set of UCAN capability signature algorithms supported by `ucan-core`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignatureAlgorithm {
    /// Classical Ed25519 (retained for migration overlap alongside PQC).
    Ed25519,
    /// Post-quantum FIPS 204 ML-DSA-87 (CNSA 2.0 / NIST security category 5).
    MlDsa87,
}

impl SignatureAlgorithm {
    /// Return the canonical wire algorithm identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ed25519 => ALG_ED25519,
            Self::MlDsa87 => ALG_ML_DSA_87,
        }
    }

    /// Parse a wire algorithm identifier, failing closed on any unknown value.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::UnsupportedAlgorithm`] when `value` is not
    /// `"EdDSA"` or `"ML-DSA-87"`.
    pub fn parse_wire_name(value: &str) -> Result<Self, SignatureError> {
        match value {
            ALG_ED25519 => Ok(Self::Ed25519),
            ALG_ML_DSA_87 => Ok(Self::MlDsa87),
            _ => Err(SignatureError::UnsupportedAlgorithm),
        }
    }

    /// Return the deterministic DID key-binding prefix for this algorithm.
    #[must_use]
    pub const fn did_key_prefix(self) -> &'static str {
        match self {
            Self::Ed25519 => DID_KEY_ED25519_BLAKE3_PREFIX,
            Self::MlDsa87 => DID_KEY_ML_DSA_87_BLAKE3_PREFIX,
        }
    }

    /// Return the exact raw public key byte length.
    #[must_use]
    pub const fn public_key_len(self) -> usize {
        match self {
            Self::Ed25519 => ED25519_PUBLIC_KEY_BYTES,
            Self::MlDsa87 => ML_DSA_87_PUBLIC_KEY_BYTES,
        }
    }

    /// Return the exact raw private key byte length.
    #[must_use]
    pub const fn secret_key_len(self) -> usize {
        match self {
            Self::Ed25519 => ED25519_SECRET_KEY_BYTES,
            Self::MlDsa87 => ML_DSA_87_SECRET_KEY_BYTES,
        }
    }

    /// Return the exact raw signature byte length.
    #[must_use]
    pub const fn signature_len(self) -> usize {
        match self {
            Self::Ed25519 => ED25519_SIGNATURE_BYTES,
            Self::MlDsa87 => ML_DSA_87_SIGNATURE_BYTES,
        }
    }

    /// Return `true` when this algorithm is NIST post-quantum standardized.
    #[must_use]
    pub const fn is_post_quantum(self) -> bool {
        match self {
            Self::Ed25519 => false,
            Self::MlDsa87 => true,
        }
    }
}

impl fmt::Display for SignatureAlgorithm {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Deterministic error returned by key parsing, identity binding, signing, or
/// signature verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureError {
    /// Wire algorithm identifier is not in the closed set.
    UnsupportedAlgorithm,
    /// Public key byte length did not match the algorithm's exact requirement.
    InvalidPublicKeyLength {
        algorithm: SignatureAlgorithm,
        actual: usize,
        expected: usize,
    },
    /// Public key bytes failed cryptographic structural validation.
    MalformedPublicKey { algorithm: SignatureAlgorithm },
    /// Private key byte length did not match the algorithm's exact requirement.
    InvalidSecretKeyLength {
        algorithm: SignatureAlgorithm,
        actual: usize,
        expected: usize,
    },
    /// Private key bytes failed cryptographic structural validation.
    MalformedSecretKey { algorithm: SignatureAlgorithm },
    /// Signature byte length did not match the algorithm's exact requirement.
    InvalidSignatureLength {
        algorithm: SignatureAlgorithm,
        actual: usize,
        expected: usize,
    },
    /// Key, signature, or caller-declared algorithms disagreed.
    AlgorithmMismatch {
        expected: SignatureAlgorithm,
        actual: SignatureAlgorithm,
    },
    /// Supplied DID did not match the public key's deterministic BLAKE3 binding.
    DidBindingMismatch,
    /// Deterministic signing failed (for example, malformed private key state).
    SigningFailed { algorithm: SignatureAlgorithm },
    /// Cryptographic signature verification rejected the message/signature pair.
    VerificationFailed { algorithm: SignatureAlgorithm },
}

impl fmt::Display for SignatureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedAlgorithm => formatter.write_str("unsupported capability signature algorithm"),
            Self::InvalidPublicKeyLength {
                algorithm,
                actual,
                expected,
            } => write!(formatter, "{algorithm} public key length {actual} does not equal expected {expected} bytes"),
            Self::MalformedPublicKey { algorithm } => {
                write!(formatter, "malformed {algorithm} public key bytes")
            }
            Self::InvalidSecretKeyLength {
                algorithm,
                actual,
                expected,
            } => write!(formatter, "{algorithm} secret key length {actual} does not equal expected {expected} bytes"),
            Self::MalformedSecretKey { algorithm } => {
                write!(formatter, "malformed {algorithm} secret key bytes")
            }
            Self::InvalidSignatureLength {
                algorithm,
                actual,
                expected,
            } => write!(formatter, "{algorithm} signature length {actual} does not equal expected {expected} bytes"),
            Self::AlgorithmMismatch { expected, actual } => {
                write!(formatter, "signature algorithm mismatch: expected {expected}, got {actual}")
            }
            Self::DidBindingMismatch => {
                formatter.write_str("issuer DID does not match deterministic public-key identity binding")
            }
            Self::SigningFailed { algorithm } => {
                write!(formatter, "{algorithm} signature generation failed")
            }
            Self::VerificationFailed { algorithm } => {
                write!(formatter, "{algorithm} signature verification failed")
            }
        }
    }
}

impl core::error::Error for SignatureError {}

/// Domain-separated BLAKE3 identity digest over `(SignatureAlgorithm, public_key_bytes)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyIdentityDigest([u8; KEY_IDENTITY_DIGEST_BYTES]);

impl KeyIdentityDigest {
    /// Return raw digest bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; KEY_IDENTITY_DIGEST_BYTES] {
        &self.0
    }

    /// Encode this digest as 64 lowercase hexadecimal ASCII characters.
    #[must_use]
    pub fn to_hex(self) -> String {
        encode_lower_hex(&self.0)
    }
}

impl fmt::Display for KeyIdentityDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

/// Validated raw FIPS 204 ML-DSA-87 public key (`2592` bytes).
#[derive(Clone, PartialEq, Eq)]
pub struct MlDsa87PublicKey {
    bytes: Box<[u8; ML_DSA_87_PUBLIC_KEY_BYTES]>,
}

impl MlDsa87PublicKey {
    /// Validate and construct an ML-DSA-87 public key from raw bytes.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::InvalidPublicKeyLength`] if `bytes.len() != 2592`
    /// or [`SignatureError::MalformedPublicKey`] if the key is all-zero or fails
    /// FIPS 204 public-key decoding.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SignatureError> {
        let array: [u8; ML_DSA_87_PUBLIC_KEY_BYTES] =
            bytes.try_into().map_err(|_| SignatureError::InvalidPublicKeyLength {
                algorithm: SignatureAlgorithm::MlDsa87,
                actual: bytes.len(),
                expected: ML_DSA_87_PUBLIC_KEY_BYTES,
            })?;
        if is_all_zero(&array) {
            return Err(SignatureError::MalformedPublicKey {
                algorithm: SignatureAlgorithm::MlDsa87,
            });
        }
        let _decoded = ml_dsa_87::PublicKey::try_from_bytes(array).map_err(|_| SignatureError::MalformedPublicKey {
            algorithm: SignatureAlgorithm::MlDsa87,
        })?;
        Ok(Self { bytes: Box::new(array) })
    }

    /// Return the exact raw 2592-byte ML-DSA-87 public key.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; ML_DSA_87_PUBLIC_KEY_BYTES] {
        &self.bytes
    }

    /// Compute the deterministic domain-separated BLAKE3 identity digest.
    #[must_use]
    pub fn key_identity(&self) -> KeyIdentityDigest {
        compute_key_identity(SignatureAlgorithm::MlDsa87, self.bytes.as_slice())
    }

    /// Compute the deterministic algorithm-tagged DID key identity binding.
    #[must_use]
    pub fn did_key_binding(&self) -> String {
        format_did_key_binding(SignatureAlgorithm::MlDsa87, self.key_identity())
    }

    /// Verify a raw FIPS 204 ML-DSA-87 signature over `message` using the empty
    /// FIPS 204 context `&[]`.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::MalformedPublicKey`] if decoding fails or
    /// [`SignatureError::VerificationFailed`] if the signature is invalid.
    pub fn verify(&self, message: &[u8], signature: &MlDsa87Signature) -> Result<(), SignatureError> {
        let public_key =
            ml_dsa_87::PublicKey::try_from_bytes(*self.bytes).map_err(|_| SignatureError::MalformedPublicKey {
                algorithm: SignatureAlgorithm::MlDsa87,
            })?;
        if public_key.verify(message, &signature.bytes, FIPS_204_EMPTY_CONTEXT) {
            Ok(())
        } else {
            Err(SignatureError::VerificationFailed {
                algorithm: SignatureAlgorithm::MlDsa87,
            })
        }
    }
}

impl fmt::Debug for MlDsa87PublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MlDsa87PublicKey")
            .field("key_identity", &self.key_identity().to_hex())
            .finish()
    }
}

/// Validated raw FIPS 204 ML-DSA-87 private key (`4896` bytes), zeroized on drop.
pub struct MlDsa87SigningKey {
    bytes: Box<[u8; ML_DSA_87_SECRET_KEY_BYTES]>,
}

impl MlDsa87SigningKey {
    /// Deterministically derive an ML-DSA-87 key pair from a 32-byte seed.
    #[must_use]
    pub fn from_seed(seed: &[u8; ML_DSA_87_SEED_BYTES]) -> (MlDsa87PublicKey, Self) {
        let (public_key, private_key) = ml_dsa_87::KG::keygen_from_seed(seed);
        let public_bytes = public_key.into_bytes();
        let private_bytes = private_key.into_bytes();
        (
            MlDsa87PublicKey {
                bytes: Box::new(public_bytes),
            },
            Self {
                bytes: Box::new(private_bytes),
            },
        )
    }

    /// Validate and construct an ML-DSA-87 private key from raw bytes.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::InvalidSecretKeyLength`] if `bytes.len() != 4896`
    /// or [`SignatureError::MalformedSecretKey`] if FIPS 204 §7.2 decoding rejects it.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SignatureError> {
        let array: [u8; ML_DSA_87_SECRET_KEY_BYTES] =
            bytes.try_into().map_err(|_| SignatureError::InvalidSecretKeyLength {
                algorithm: SignatureAlgorithm::MlDsa87,
                actual: bytes.len(),
                expected: ML_DSA_87_SECRET_KEY_BYTES,
            })?;
        let _decoded =
            ml_dsa_87::PrivateKey::try_from_bytes(array).map_err(|_| SignatureError::MalformedSecretKey {
                algorithm: SignatureAlgorithm::MlDsa87,
            })?;
        Ok(Self { bytes: Box::new(array) })
    }

    /// Derive the corresponding ML-DSA-87 public key.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::MalformedSecretKey`] if stored key bytes fail decoding.
    pub fn public_key(&self) -> Result<MlDsa87PublicKey, SignatureError> {
        let private_key =
            ml_dsa_87::PrivateKey::try_from_bytes(*self.bytes).map_err(|_| SignatureError::MalformedSecretKey {
                algorithm: SignatureAlgorithm::MlDsa87,
            })?;
        let public_bytes = private_key.get_public_key().into_bytes();
        Ok(MlDsa87PublicKey {
            bytes: Box::new(public_bytes),
        })
    }

    /// Sign `message` deterministically using `signing_seed` and the empty FIPS 204
    /// context `&[]`.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::MalformedSecretKey`] or [`SignatureError::SigningFailed`]
    /// if signing fails.
    pub fn sign_deterministic(
        &self,
        signing_seed: &[u8; ML_DSA_87_SEED_BYTES],
        message: &[u8],
    ) -> Result<MlDsa87Signature, SignatureError> {
        let private_key =
            ml_dsa_87::PrivateKey::try_from_bytes(*self.bytes).map_err(|_| SignatureError::MalformedSecretKey {
                algorithm: SignatureAlgorithm::MlDsa87,
            })?;
        let signature_bytes =
            private_key.try_sign_with_seed(signing_seed, message, FIPS_204_EMPTY_CONTEXT).map_err(|_| {
                SignatureError::SigningFailed {
                    algorithm: SignatureAlgorithm::MlDsa87,
                }
            })?;
        Ok(MlDsa87Signature {
            bytes: Box::new(signature_bytes),
        })
    }
}

impl Drop for MlDsa87SigningKey {
    fn drop(&mut self) {
        self.bytes.as_mut().zeroize();
    }
}

impl fmt::Debug for MlDsa87SigningKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("MlDsa87SigningKey").field("secret", &REDACTED).finish()
    }
}

/// Validated raw FIPS 204 ML-DSA-87 signature (`4627` bytes).
#[derive(Clone, PartialEq, Eq)]
pub struct MlDsa87Signature {
    bytes: Box<[u8; ML_DSA_87_SIGNATURE_BYTES]>,
}

impl MlDsa87Signature {
    /// Construct an ML-DSA-87 signature from exact raw bytes.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::InvalidSignatureLength`] when `bytes.len() != 4627`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SignatureError> {
        let array: [u8; ML_DSA_87_SIGNATURE_BYTES] =
            bytes.try_into().map_err(|_| SignatureError::InvalidSignatureLength {
                algorithm: SignatureAlgorithm::MlDsa87,
                actual: bytes.len(),
                expected: ML_DSA_87_SIGNATURE_BYTES,
            })?;
        Ok(Self { bytes: Box::new(array) })
    }

    /// Return the exact raw 4627-byte signature.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; ML_DSA_87_SIGNATURE_BYTES] {
        &self.bytes
    }
}

impl fmt::Debug for MlDsa87Signature {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("MlDsa87Signature").field("len", &ML_DSA_87_SIGNATURE_BYTES).finish()
    }
}

/// Validated classical Ed25519 public key (`32` bytes), retained for migration overlap.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Ed25519PublicKey {
    bytes: [u8; ED25519_PUBLIC_KEY_BYTES],
}

impl Ed25519PublicKey {
    /// Validate and construct an Ed25519 public key from raw bytes.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::InvalidPublicKeyLength`] if `bytes.len() != 32`
    /// or [`SignatureError::MalformedPublicKey`] if the bytes do not encode a valid
    /// curve point.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SignatureError> {
        let array: [u8; ED25519_PUBLIC_KEY_BYTES] =
            bytes.try_into().map_err(|_| SignatureError::InvalidPublicKeyLength {
                algorithm: SignatureAlgorithm::Ed25519,
                actual: bytes.len(),
                expected: ED25519_PUBLIC_KEY_BYTES,
            })?;
        let _verifying =
            ed25519_dalek::VerifyingKey::from_bytes(&array).map_err(|_| SignatureError::MalformedPublicKey {
                algorithm: SignatureAlgorithm::Ed25519,
            })?;
        Ok(Self { bytes: array })
    }

    /// Return the exact raw 32-byte Ed25519 public key.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; ED25519_PUBLIC_KEY_BYTES] {
        &self.bytes
    }

    /// Compute the deterministic domain-separated BLAKE3 identity digest.
    #[must_use]
    pub fn key_identity(&self) -> KeyIdentityDigest {
        compute_key_identity(SignatureAlgorithm::Ed25519, self.bytes.as_slice())
    }

    /// Compute the deterministic algorithm-tagged DID key identity binding.
    #[must_use]
    pub fn did_key_binding(&self) -> String {
        format_did_key_binding(SignatureAlgorithm::Ed25519, self.key_identity())
    }

    /// Strictly verify an Ed25519 signature over `message`.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::MalformedPublicKey`] or
    /// [`SignatureError::VerificationFailed`] when verification fails.
    pub fn verify(&self, message: &[u8], signature: &Ed25519Signature) -> Result<(), SignatureError> {
        let verifying =
            ed25519_dalek::VerifyingKey::from_bytes(&self.bytes).map_err(|_| SignatureError::MalformedPublicKey {
                algorithm: SignatureAlgorithm::Ed25519,
            })?;
        let parsed = ed25519_dalek::Signature::from_bytes(&signature.bytes);
        verifying.verify_strict(message, &parsed).map_err(|_| SignatureError::VerificationFailed {
            algorithm: SignatureAlgorithm::Ed25519,
        })
    }
}

impl fmt::Debug for Ed25519PublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Ed25519PublicKey")
            .field("key_identity", &self.key_identity().to_hex())
            .finish()
    }
}

/// Classical Ed25519 signing key (`32`-byte seed), zeroized on drop.
pub struct Ed25519SigningKey {
    seed: [u8; ED25519_SECRET_KEY_BYTES],
}

impl Ed25519SigningKey {
    /// Construct an Ed25519 key pair from a 32-byte seed.
    #[must_use]
    pub fn from_seed(seed: [u8; ED25519_SECRET_KEY_BYTES]) -> (Ed25519PublicKey, Self) {
        let signing = ed25519_dalek::SigningKey::from_bytes(&seed);
        let public_bytes = signing.verifying_key().to_bytes();
        (Ed25519PublicKey { bytes: public_bytes }, Self { seed })
    }

    /// Return the corresponding Ed25519 public key.
    #[must_use]
    pub fn public_key(&self) -> Ed25519PublicKey {
        let signing = ed25519_dalek::SigningKey::from_bytes(&self.seed);
        Ed25519PublicKey {
            bytes: signing.verifying_key().to_bytes(),
        }
    }

    /// Sign `message` with Ed25519.
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> Ed25519Signature {
        let signing = ed25519_dalek::SigningKey::from_bytes(&self.seed);
        let sig = signing.sign(message);
        Ed25519Signature { bytes: sig.to_bytes() }
    }
}

impl Drop for Ed25519SigningKey {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

impl fmt::Debug for Ed25519SigningKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Ed25519SigningKey").field("secret", &REDACTED).finish()
    }
}

/// Validated raw Ed25519 signature (`64` bytes).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Ed25519Signature {
    bytes: [u8; ED25519_SIGNATURE_BYTES],
}

impl Ed25519Signature {
    /// Construct an Ed25519 signature from exact raw bytes.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::InvalidSignatureLength`] when `bytes.len() != 64`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SignatureError> {
        let array: [u8; ED25519_SIGNATURE_BYTES] =
            bytes.try_into().map_err(|_| SignatureError::InvalidSignatureLength {
                algorithm: SignatureAlgorithm::Ed25519,
                actual: bytes.len(),
                expected: ED25519_SIGNATURE_BYTES,
            })?;
        Ok(Self { bytes: array })
    }

    /// Return the exact raw 64-byte signature.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; ED25519_SIGNATURE_BYTES] {
        &self.bytes
    }
}

impl fmt::Debug for Ed25519Signature {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Ed25519Signature").field("len", &ED25519_SIGNATURE_BYTES).finish()
    }
}

/// Typed verifying key supporting both Ed25519 and FIPS 204 ML-DSA-87 for
/// migration overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyingKey {
    Ed25519(Ed25519PublicKey),
    MlDsa87(MlDsa87PublicKey),
}

impl VerifyingKey {
    /// Parse a raw public key under an explicitly declared algorithm.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError`] when the key length or cryptographic encoding
    /// does not match `algorithm`.
    pub fn from_algorithm_and_bytes(algorithm: SignatureAlgorithm, bytes: &[u8]) -> Result<Self, SignatureError> {
        match algorithm {
            SignatureAlgorithm::Ed25519 => Ed25519PublicKey::from_bytes(bytes).map(Self::Ed25519),
            SignatureAlgorithm::MlDsa87 => MlDsa87PublicKey::from_bytes(bytes).map(Self::MlDsa87),
        }
    }

    /// Return the closed signature algorithm of this key.
    #[must_use]
    pub const fn algorithm(&self) -> SignatureAlgorithm {
        match self {
            Self::Ed25519(_) => SignatureAlgorithm::Ed25519,
            Self::MlDsa87(_) => SignatureAlgorithm::MlDsa87,
        }
    }

    /// Return the raw public key bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Ed25519(key) => key.as_bytes().as_slice(),
            Self::MlDsa87(key) => key.as_bytes().as_slice(),
        }
    }

    /// Compute the deterministic algorithm-bound BLAKE3 key identity digest.
    #[must_use]
    pub fn key_identity(&self) -> KeyIdentityDigest {
        match self {
            Self::Ed25519(key) => key.key_identity(),
            Self::MlDsa87(key) => key.key_identity(),
        }
    }

    /// Compute the deterministic algorithm-tagged DID key identity binding.
    #[must_use]
    pub fn did_key_binding(&self) -> String {
        match self {
            Self::Ed25519(key) => key.did_key_binding(),
            Self::MlDsa87(key) => key.did_key_binding(),
        }
    }

    /// Verify that `issuer_did` equals this key's deterministic BLAKE3 DID binding.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::DidBindingMismatch`] when the DID does not match.
    pub fn verify_did_key_binding(&self, issuer_did: &str) -> Result<(), SignatureError> {
        if self.did_key_binding() == issuer_did {
            Ok(())
        } else {
            Err(SignatureError::DidBindingMismatch)
        }
    }

    /// Verify `signature` over `message`, rejecting cross-algorithm mismatches.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::AlgorithmMismatch`] if key and signature
    /// algorithms differ, or [`SignatureError::VerificationFailed`] on invalid
    /// signatures.
    pub fn verify(&self, message: &[u8], signature: &CapabilitySignature) -> Result<(), SignatureError> {
        match (self, signature) {
            (Self::Ed25519(key), CapabilitySignature::Ed25519(sig)) => key.verify(message, sig),
            (Self::MlDsa87(key), CapabilitySignature::MlDsa87(sig)) => key.verify(message, sig),
            (Self::Ed25519(_), CapabilitySignature::MlDsa87(_)) => Err(SignatureError::AlgorithmMismatch {
                expected: SignatureAlgorithm::Ed25519,
                actual: SignatureAlgorithm::MlDsa87,
            }),
            (Self::MlDsa87(_), CapabilitySignature::Ed25519(_)) => Err(SignatureError::AlgorithmMismatch {
                expected: SignatureAlgorithm::MlDsa87,
                actual: SignatureAlgorithm::Ed25519,
            }),
        }
    }
}

/// Typed capability signature supporting Ed25519 and FIPS 204 ML-DSA-87.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapabilitySignature {
    Ed25519(Ed25519Signature),
    MlDsa87(MlDsa87Signature),
}

impl CapabilitySignature {
    /// Parse a raw signature under an explicitly declared algorithm.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::InvalidSignatureLength`] when the byte length
    /// does not equal the exact length for `algorithm`.
    pub fn from_algorithm_and_bytes(algorithm: SignatureAlgorithm, bytes: &[u8]) -> Result<Self, SignatureError> {
        match algorithm {
            SignatureAlgorithm::Ed25519 => Ed25519Signature::from_bytes(bytes).map(Self::Ed25519),
            SignatureAlgorithm::MlDsa87 => MlDsa87Signature::from_bytes(bytes).map(Self::MlDsa87),
        }
    }

    /// Return the closed signature algorithm of this signature.
    #[must_use]
    pub const fn algorithm(&self) -> SignatureAlgorithm {
        match self {
            Self::Ed25519(_) => SignatureAlgorithm::Ed25519,
            Self::MlDsa87(_) => SignatureAlgorithm::MlDsa87,
        }
    }

    /// Return the raw signature bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Ed25519(sig) => sig.as_bytes().as_slice(),
            Self::MlDsa87(sig) => sig.as_bytes().as_slice(),
        }
    }
}

/// Opaque verdict constructed only after algorithm, DID key-identity binding,
/// and cryptographic signature verification all succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedSignature {
    algorithm: SignatureAlgorithm,
    key_identity: KeyIdentityDigest,
}

impl VerifiedSignature {
    /// Return the verified signature algorithm.
    #[must_use]
    pub const fn algorithm(self) -> SignatureAlgorithm {
        self.algorithm
    }

    /// Return the verified public key's BLAKE3 identity digest.
    #[must_use]
    pub const fn key_identity(self) -> KeyIdentityDigest {
        self.key_identity
    }
}

/// Verify algorithm agreement, deterministic DID key-identity binding, and the
/// cryptographic capability signature over `message`.
///
/// # Errors
///
/// Returns [`SignatureError`] on any algorithm mismatch, DID binding mismatch,
/// malformed key, or cryptographic verification failure.
pub fn verify_capability_signature(
    expected_algorithm: SignatureAlgorithm,
    public_key: &VerifyingKey,
    issuer_did: &str,
    message: &[u8],
    signature: &CapabilitySignature,
) -> Result<VerifiedSignature, SignatureError> {
    if public_key.algorithm() != expected_algorithm {
        return Err(SignatureError::AlgorithmMismatch {
            expected: expected_algorithm,
            actual: public_key.algorithm(),
        });
    }
    if signature.algorithm() != expected_algorithm {
        return Err(SignatureError::AlgorithmMismatch {
            expected: expected_algorithm,
            actual: signature.algorithm(),
        });
    }
    public_key.verify_did_key_binding(issuer_did)?;
    public_key.verify(message, signature)?;
    Ok(VerifiedSignature {
        algorithm: expected_algorithm,
        key_identity: public_key.key_identity(),
    })
}

fn compute_key_identity(algorithm: SignatureAlgorithm, public_key_bytes: &[u8]) -> KeyIdentityDigest {
    let mut hasher = blake3::Hasher::new();
    update_framed_blake3(&mut hasher, KEY_IDENTITY_DOMAIN);
    update_framed_blake3(&mut hasher, algorithm.as_str().as_bytes());
    update_framed_blake3(&mut hasher, public_key_bytes);
    KeyIdentityDigest(*hasher.finalize().as_bytes())
}

fn format_did_key_binding(algorithm: SignatureAlgorithm, digest: KeyIdentityDigest) -> String {
    let prefix = algorithm.did_key_prefix();
    let hex = digest.to_hex();
    let mut did = String::with_capacity(prefix.len().saturating_add(hex.len()));
    did.push_str(prefix);
    did.push_str(&hex);
    did
}

fn update_framed_blake3(hasher: &mut blake3::Hasher, value: &[u8]) {
    let length = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(&length.to_be_bytes());
    hasher.update(value);
}

fn is_all_zero(bytes: &[u8]) -> bool {
    let mut acc = 0_u8;
    for &byte in bytes {
        acc |= byte;
    }
    acc == 0
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; HEX_RADIX] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len().saturating_mul(HEX_CHARS_PER_BYTE));
    for &byte in bytes {
        let high = usize::from(byte >> NIBBLE_BITS);
        let low = usize::from(byte & LOW_NIBBLE_MASK);
        output.push(char::from(HEX[high]));
        output.push(char::from(HEX[low]));
    }
    output
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::vec;

    use super::*;
    use crate::token::DidField;
    use crate::token::DidView;

    const SEED_A: [u8; ML_DSA_87_SEED_BYTES] = [0x11; ML_DSA_87_SEED_BYTES];
    const SEED_B: [u8; ML_DSA_87_SEED_BYTES] = [0x22; ML_DSA_87_SEED_BYTES];
    const SIGN_SEED: [u8; ML_DSA_87_SEED_BYTES] = [0x33; ML_DSA_87_SEED_BYTES];
    const CAPABILITY_PAYLOAD: &[u8] = b"ucan/capability/v1|iss=did:key:ml-dsa-87|can=store/add";
    const TAMPERED_PAYLOAD: &[u8] = b"ucan/capability/v1|iss=did:key:ml-dsa-87|can=store/delete";

    #[test]
    fn ml_dsa_87_sign_and_verify_round_trip() {
        let (pk, sk) = MlDsa87SigningKey::from_seed(&SEED_A);
        assert_eq!(pk.as_bytes().len(), 2592);

        let sig = sk
            .sign_deterministic(&SIGN_SEED, CAPABILITY_PAYLOAD)
            .expect("deterministic ML-DSA-87 signing must succeed");
        assert_eq!(sig.as_bytes().len(), 4627);

        // Raw round-trip parsing must preserve key & signature validity.
        let parsed_pk = VerifyingKey::from_algorithm_and_bytes(SignatureAlgorithm::MlDsa87, pk.as_bytes())
            .expect("valid 2592-byte ML-DSA-87 public key must parse");
        let parsed_sig = CapabilitySignature::from_algorithm_and_bytes(SignatureAlgorithm::MlDsa87, sig.as_bytes())
            .expect("valid 4627-byte ML-DSA-87 signature must parse");

        let issuer_did = parsed_pk.did_key_binding();
        assert!(issuer_did.starts_with("did:key:ml-dsa-87:blake3:"));
        assert_eq!(issuer_did.len(), "did:key:ml-dsa-87:blake3:".len() + 64);
        assert!(DidView::new(DidField::Issuer, &issuer_did).is_ok());

        let verified = verify_capability_signature(
            SignatureAlgorithm::MlDsa87,
            &parsed_pk,
            &issuer_did,
            CAPABILITY_PAYLOAD,
            &parsed_sig,
        )
        .expect("valid ML-DSA-87 signature must verify");
        assert_eq!(verified.algorithm(), SignatureAlgorithm::MlDsa87);
        assert_eq!(verified.key_identity(), pk.key_identity());
        assert_eq!(sk.public_key().expect("public key derivation"), pk);
    }

    #[test]
    fn ml_dsa_87_rejects_tampered_payload() {
        let (pk, sk) = MlDsa87SigningKey::from_seed(&SEED_A);
        let sig = sk.sign_deterministic(&SIGN_SEED, CAPABILITY_PAYLOAD).expect("signing must succeed");
        let vk = VerifyingKey::MlDsa87(pk);
        let did = vk.did_key_binding();
        let cap_sig = CapabilitySignature::MlDsa87(sig);

        let err = verify_capability_signature(SignatureAlgorithm::MlDsa87, &vk, &did, TAMPERED_PAYLOAD, &cap_sig)
            .expect_err("tampered payload must fail verification");
        assert_eq!(err, SignatureError::VerificationFailed {
            algorithm: SignatureAlgorithm::MlDsa87,
        });
    }

    #[test]
    fn ml_dsa_87_rejects_tampered_signature() {
        let (pk, sk) = MlDsa87SigningKey::from_seed(&SEED_A);
        let sig = sk.sign_deterministic(&SIGN_SEED, CAPABILITY_PAYLOAD).expect("signing must succeed");
        let mut tampered = *sig.as_bytes();
        tampered[0] ^= 0x01;
        let bad_sig = MlDsa87Signature::from_bytes(&tampered).expect("exact length parses");

        let err = pk.verify(CAPABILITY_PAYLOAD, &bad_sig).expect_err("tampered signature must be rejected");
        assert_eq!(err, SignatureError::VerificationFailed {
            algorithm: SignatureAlgorithm::MlDsa87,
        });
    }

    #[test]
    fn ml_dsa_87_rejects_wrong_public_key_and_did_binding() {
        let (pk_a, sk_a) = MlDsa87SigningKey::from_seed(&SEED_A);
        let (pk_b, _sk_b) = MlDsa87SigningKey::from_seed(&SEED_B);
        let sig = sk_a.sign_deterministic(&SIGN_SEED, CAPABILITY_PAYLOAD).expect("signing must succeed");

        assert_ne!(pk_a.key_identity(), pk_b.key_identity());
        assert_ne!(pk_a.did_key_binding(), pk_b.did_key_binding());

        let err = pk_b
            .verify(CAPABILITY_PAYLOAD, &sig)
            .expect_err("wrong ML-DSA-87 public key must fail verification");
        assert_eq!(err, SignatureError::VerificationFailed {
            algorithm: SignatureAlgorithm::MlDsa87,
        });

        let vk_a = VerifyingKey::MlDsa87(pk_a);
        let wrong_did = pk_b.did_key_binding();
        let cap_sig = CapabilitySignature::MlDsa87(sig);
        let did_err =
            verify_capability_signature(SignatureAlgorithm::MlDsa87, &vk_a, &wrong_did, CAPABILITY_PAYLOAD, &cap_sig)
                .expect_err("mismatched DID key binding must fail");
        assert_eq!(did_err, SignatureError::DidBindingMismatch);
    }

    #[test]
    fn rejects_invalid_lengths_and_malformed_keys() {
        let short_pk = vec![0x42_u8; ML_DSA_87_PUBLIC_KEY_BYTES - 1];
        assert_eq!(
            MlDsa87PublicKey::from_bytes(&short_pk),
            Err(SignatureError::InvalidPublicKeyLength {
                algorithm: SignatureAlgorithm::MlDsa87,
                actual: ML_DSA_87_PUBLIC_KEY_BYTES - 1,
                expected: ML_DSA_87_PUBLIC_KEY_BYTES,
            })
        );

        let long_pk = vec![0x42_u8; ML_DSA_87_PUBLIC_KEY_BYTES + 1];
        assert_eq!(
            MlDsa87PublicKey::from_bytes(&long_pk),
            Err(SignatureError::InvalidPublicKeyLength {
                algorithm: SignatureAlgorithm::MlDsa87,
                actual: ML_DSA_87_PUBLIC_KEY_BYTES + 1,
                expected: ML_DSA_87_PUBLIC_KEY_BYTES,
            })
        );

        let zero_pk = [0_u8; ML_DSA_87_PUBLIC_KEY_BYTES];
        assert_eq!(
            MlDsa87PublicKey::from_bytes(&zero_pk),
            Err(SignatureError::MalformedPublicKey {
                algorithm: SignatureAlgorithm::MlDsa87,
            })
        );

        let short_sig = vec![0x55_u8; ML_DSA_87_SIGNATURE_BYTES - 1];
        assert_eq!(
            MlDsa87Signature::from_bytes(&short_sig),
            Err(SignatureError::InvalidSignatureLength {
                algorithm: SignatureAlgorithm::MlDsa87,
                actual: ML_DSA_87_SIGNATURE_BYTES - 1,
                expected: ML_DSA_87_SIGNATURE_BYTES,
            })
        );

        let bad_sk = vec![0xff_u8; ML_DSA_87_SECRET_KEY_BYTES];
        assert_eq!(
            MlDsa87SigningKey::from_bytes(&bad_sk).expect_err("all-0xff ML-DSA-87 secret key violates eta bounds"),
            SignatureError::MalformedSecretKey {
                algorithm: SignatureAlgorithm::MlDsa87,
            }
        );

        let short_ed_pk = [0x01_u8; ED25519_PUBLIC_KEY_BYTES - 1];
        assert_eq!(
            Ed25519PublicKey::from_bytes(&short_ed_pk),
            Err(SignatureError::InvalidPublicKeyLength {
                algorithm: SignatureAlgorithm::Ed25519,
                actual: ED25519_PUBLIC_KEY_BYTES - 1,
                expected: ED25519_PUBLIC_KEY_BYTES,
            })
        );
    }

    #[test]
    fn ed25519_migration_overlap_and_cross_algorithm_mismatch_rejection() {
        let (ed_public, ed_signing) = Ed25519SigningKey::from_seed(SEED_A);
        let ed_signature = ed_signing.sign(CAPABILITY_PAYLOAD);
        let ed_verifying = VerifyingKey::Ed25519(ed_public);
        let ed_cap_sig = CapabilitySignature::Ed25519(ed_signature);
        let ed_did = ed_verifying.did_key_binding();

        let verified_ed = verify_capability_signature(
            SignatureAlgorithm::Ed25519,
            &ed_verifying,
            &ed_did,
            CAPABILITY_PAYLOAD,
            &ed_cap_sig,
        )
        .expect("Ed25519 migration-overlap signature must verify");
        assert_eq!(verified_ed.algorithm(), SignatureAlgorithm::Ed25519);
        assert!(!verified_ed.algorithm().is_post_quantum());

        let (pqc_public, pqc_signing) = MlDsa87SigningKey::from_seed(&SEED_A);
        let pqc_signature = pqc_signing
            .sign_deterministic(&SIGN_SEED, CAPABILITY_PAYLOAD)
            .expect("ML-DSA-87 signing must succeed");
        let pqc_verifying = VerifyingKey::MlDsa87(pqc_public);
        let pqc_cap_sig = CapabilitySignature::MlDsa87(pqc_signature);
        let pqc_did = pqc_verifying.did_key_binding();

        assert!(SignatureAlgorithm::MlDsa87.is_post_quantum());
        assert_ne!(ed_verifying.key_identity(), pqc_verifying.key_identity());
        assert_ne!(ed_did, pqc_did);

        // Cross-algorithm mismatch: ML-DSA-87 key with Ed25519 signature.
        assert_eq!(
            pqc_verifying.verify(CAPABILITY_PAYLOAD, &ed_cap_sig),
            Err(SignatureError::AlgorithmMismatch {
                expected: SignatureAlgorithm::MlDsa87,
                actual: SignatureAlgorithm::Ed25519,
            })
        );

        // Cross-algorithm mismatch: Ed25519 key with ML-DSA-87 signature.
        assert_eq!(
            ed_verifying.verify(CAPABILITY_PAYLOAD, &pqc_cap_sig),
            Err(SignatureError::AlgorithmMismatch {
                expected: SignatureAlgorithm::Ed25519,
                actual: SignatureAlgorithm::MlDsa87,
            })
        );

        // Declared algorithm mismatch at capability verification boundary.
        assert_eq!(
            verify_capability_signature(
                SignatureAlgorithm::MlDsa87,
                &ed_verifying,
                &ed_did,
                CAPABILITY_PAYLOAD,
                &ed_cap_sig,
            ),
            Err(SignatureError::AlgorithmMismatch {
                expected: SignatureAlgorithm::MlDsa87,
                actual: SignatureAlgorithm::Ed25519,
            })
        );

        // Wire name parsing fails closed.
        assert_eq!(SignatureAlgorithm::parse_wire_name("EdDSA"), Ok(SignatureAlgorithm::Ed25519));
        assert_eq!(SignatureAlgorithm::parse_wire_name("ML-DSA-87"), Ok(SignatureAlgorithm::MlDsa87));
        assert_eq!(SignatureAlgorithm::parse_wire_name("RS256"), Err(SignatureError::UnsupportedAlgorithm));
    }

    #[test]
    fn signing_keys_redact_debug_output() {
        let (_pk, pqc_sk) = MlDsa87SigningKey::from_seed(&SEED_A);
        let (_ed_pk, ed_sk) = Ed25519SigningKey::from_seed(SEED_A);
        assert!(format!("{pqc_sk:?}").contains(REDACTED));
        assert!(format!("{ed_sk:?}").contains(REDACTED));
    }
}
