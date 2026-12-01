//! Age-style recipient encryption for Secret blobs, and the password wrap of
//! the private key.
//!
//! Envelope: `DOTLORE\0` (8 B magic; the NUL makes git treat it as binary)
//! ‖ version (1 B) ‖ recipient key fingerprint (8 B) ‖ ephemeral X25519
//! public key (32 B) ‖ ChaCha20-Poly1305 ciphertext + tag. The key is
//! HKDF-SHA256 over the shared secret (salt = ephemeral public ‖ recipient
//! public, info = `dotlore-v1`), the nonce is zero (one-time key), and the
//! associated data is the whole header, so a changed header byte fails to
//! open. An all-zero (non-contributory) shared secret is refused, as age does.
//!
//! Key wrap: Argon2id over the password (random 16-byte salt) →
//! ChaCha20-Poly1305 (random 12-byte nonce) over the 32-byte X25519 secret,
//! with associated data = epoch id ‖ recipient fingerprint. Parameters read
//! from a wrap are capped before the KDF runs (see [`KdfParams::MAX`]), and
//! the unwrapped key must belong to the expected recipient.
//!
//! The public API uses only this module's own types.

use std::fmt;
use std::sync::{Arc, RwLock};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

/// The first 8 bytes of every envelope.
pub const MAGIC: &[u8; 8] = b"DOTLORE\0";

/// The envelope version this build writes and reads.
pub const VERSION: u8 = 1;

/// Magic ‖ version ‖ fingerprint ‖ ephemeral public key.
pub const HEADER_LEN: usize = 8 + 1 + 8 + 32;

/// An X25519 private key. Never printed, never serialized as is.
#[derive(Clone)]
pub struct Identity {
    secret: Zeroizing<[u8; 32]>,
}

/// An X25519 public key: who an envelope is sealed to. Its text form, as
/// stored in `epoch.json`, is 64 lowercase hex characters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Recipient([u8; 32]);

/// The unlocked identity, shared between the session and the engine so
/// unlocking never waits on the engine mutex. `None` means locked.
pub type IdentityHandle = Arc<RwLock<Option<Identity>>>;

/// Argon2id cost: memory in KiB, passes, lanes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct KdfParams {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

impl KdfParams {
    /// What a new wrap uses.
    pub const DEFAULT: KdfParams = KdfParams {
        m_kib: 128 * 1024,
        t: 3,
        p: 1,
    };

    /// The most a wrap read from the cloud may ask for; anything above is
    /// refused before the KDF runs.
    pub const MAX: KdfParams = KdfParams {
        m_kib: 256 * 1024,
        t: 10,
        p: 4,
    };
}

/// A password-wrapped identity: the payload of the write-once cloud file
/// `e-<id>/_keys/<seq>-<device>.json`. Untrusted when read back.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct KeyWrap {
    /// The epoch the key belongs to; part of the associated data.
    pub epoch_id: String,
    /// Lowercase hex of the recipient's 8-byte fingerprint; part of the
    /// associated data.
    pub fingerprint: String,
    pub kdf: KdfParams,
    /// Lowercase hex of the 16-byte Argon2 salt.
    pub salt: String,
    /// Lowercase hex of the 12-byte AEAD nonce.
    pub nonce: String,
    /// Lowercase hex of the sealed 32-byte secret plus its tag.
    pub sealed: String,
}

/// Why a crypt operation failed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CryptError {
    /// Not an envelope, an unknown version, a truncated envelope, or a
    /// malformed recipient or wrap field.
    Malformed,
    /// The system random source failed.
    Random,
    /// A low-order public key: the X25519 shared secret is all zero.
    LowOrder,
    /// Authentication failed: wrong key or password, or changed bytes.
    Decrypt,
    /// A wrap asks for Argon2 parameters above [`KdfParams::MAX`].
    KdfLimits,
    /// The unwrapped key does not belong to the expected recipient.
    RecipientMismatch,
}

impl fmt::Display for CryptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CryptError::Malformed => "malformed encrypted data",
            CryptError::Random => "the system random source failed",
            CryptError::LowOrder => "refused a low-order encryption key",
            CryptError::Decrypt => "decryption failed (wrong key or password, or changed data)",
            CryptError::KdfLimits => "the key wrap asks for more Argon2 work than allowed",
            CryptError::RecipientMismatch => "the unwrapped key is not this epoch's key",
        })
    }
}

impl std::error::Error for CryptError {}

/// HKDF info of the envelope key.
const HKDF_INFO: &[u8] = b"dotlore-v1";

/// The ChaCha20-Poly1305 tag.
const TAG_LEN: usize = 16;

/// A wrap's random Argon2 salt.
const SALT_LEN: usize = 16;

/// A wrap's random AEAD nonce.
const NONCE_LEN: usize = 12;

impl Identity {
    /// The public half.
    pub fn recipient(&self) -> Recipient {
        let secret = StaticSecret::from(*self.secret);
        Recipient(PublicKey::from(&secret).to_bytes())
    }
}

impl Recipient {
    /// 64 lowercase hex characters.
    pub fn to_hex(&self) -> String {
        to_hex(&self.0)
    }

    /// The inverse of [`Recipient::to_hex`]; anything else is `Malformed`.
    pub fn parse(hex: &str) -> Result<Recipient, CryptError> {
        hex_array(hex).map(Recipient)
    }
}

/// A fresh random identity.
pub fn generate() -> Result<Identity, CryptError> {
    let mut secret = Zeroizing::new([0u8; 32]);
    random(&mut *secret)?;
    Ok(Identity { secret })
}

/// The first 8 bytes of SHA-256 over the recipient's public key.
///
/// It names the key an envelope or a wrap belongs to (recipient public key
/// in, 8 bytes out); it is not a secret and not an authenticator.
pub fn fingerprint(recipient: &Recipient) -> [u8; 8] {
    let digest = Sha256::digest(recipient.0);
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

/// Whether `bytes` start with [`MAGIC`].
pub fn is_envelope(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// The recipient key fingerprint in an envelope's header, unverified.
/// `None` when `bytes` are too short to hold one or lack [`MAGIC`].
pub fn envelope_fingerprint(bytes: &[u8]) -> Option<[u8; 8]> {
    let start = MAGIC.len() + 1;
    let fp = bytes.get(start..start + 8).filter(|_| is_envelope(bytes))?;
    let mut out = [0u8; 8];
    out.copy_from_slice(fp);
    Some(out)
}

/// Seal `plaintext` to `recipient` under a fresh ephemeral key.
pub fn seal(recipient: &Recipient, plaintext: &[u8]) -> Result<Vec<u8>, CryptError> {
    let mut eph_bytes = Zeroizing::new([0u8; 32]);
    random(&mut *eph_bytes)?;
    let eph = StaticSecret::from(*eph_bytes);
    let eph_pub = PublicKey::from(&eph).to_bytes();
    let key = envelope_key(&eph, &recipient.0, &eph_pub, recipient)?;

    let mut out = Vec::with_capacity(HEADER_LEN + plaintext.len() + TAG_LEN);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&fingerprint(recipient));
    out.extend_from_slice(&eph_pub);
    let body = cipher(&key)
        .encrypt(
            &Nonce::default(),
            Payload {
                msg: plaintext,
                aad: &out,
            },
        )
        .map_err(|_| CryptError::Malformed)?;
    out.extend_from_slice(&body);
    Ok(out)
}

/// Open an envelope sealed to `identity`.
pub fn open(identity: &Identity, envelope: &[u8]) -> Result<Vec<u8>, CryptError> {
    if envelope.len() < HEADER_LEN + TAG_LEN
        || !is_envelope(envelope)
        || envelope[MAGIC.len()] != VERSION
    {
        return Err(CryptError::Malformed);
    }
    let (header, body) = envelope.split_at(HEADER_LEN);
    let mut eph_pub = [0u8; 32];
    eph_pub.copy_from_slice(&header[HEADER_LEN - 32..]);

    let own = StaticSecret::from(*identity.secret);
    let key = envelope_key(&own, &eph_pub, &eph_pub, &identity.recipient())?;
    cipher(&key)
        .decrypt(
            &Nonce::default(),
            Payload {
                msg: body,
                aad: header,
            },
        )
        .map_err(|_| CryptError::Decrypt)
}

/// Wrap `identity` under `password` for epoch `epoch_id`, with
/// [`KdfParams::DEFAULT`].
pub fn wrap(identity: &Identity, password: &str, epoch_id: &str) -> Result<KeyWrap, CryptError> {
    wrap_with(identity, password, epoch_id, KdfParams::DEFAULT)
}

/// [`wrap`] with explicit Argon2 `params` (tests use small ones).
pub fn wrap_with(
    identity: &Identity,
    password: &str,
    epoch_id: &str,
    params: KdfParams,
) -> Result<KeyWrap, CryptError> {
    seal_key(
        identity,
        fingerprint(&identity.recipient()),
        password,
        epoch_id,
        params,
    )
}

/// Unwrap a wrap read from the cloud: refuse parameters above
/// [`KdfParams::MAX`] before running the KDF, open the secret, and refuse a
/// key whose public half is not `expected`.
pub fn unwrap(
    wrap: &KeyWrap,
    password: &str,
    expected: &Recipient,
) -> Result<Identity, CryptError> {
    let (kdf, max) = (wrap.kdf, KdfParams::MAX);
    if kdf.m_kib > max.m_kib || kdf.t > max.t || kdf.p > max.p {
        return Err(CryptError::KdfLimits);
    }
    let fp: [u8; 8] = hex_array(&wrap.fingerprint)?;
    let salt: [u8; SALT_LEN] = hex_array(&wrap.salt)?;
    let nonce: [u8; NONCE_LEN] = hex_array(&wrap.nonce)?;
    let sealed: [u8; 32 + TAG_LEN] = hex_array(&wrap.sealed)?;
    if fp != fingerprint(expected) {
        return Err(CryptError::RecipientMismatch);
    }

    let key = password_key(password, &salt, kdf)?;
    let opened = Zeroizing::new(
        cipher(&key)
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &sealed,
                    aad: &wrap_aad(&wrap.epoch_id, &fp),
                },
            )
            .map_err(|_| CryptError::Decrypt)?,
    );
    if opened.len() != 32 {
        return Err(CryptError::Malformed);
    }
    let mut secret = Zeroizing::new([0u8; 32]);
    secret.copy_from_slice(&opened);
    let identity = Identity { secret };
    if identity.recipient() != *expected {
        return Err(CryptError::RecipientMismatch);
    }
    Ok(identity)
}

/// The body of [`wrap`]: seal `identity`'s secret under `password` with
/// `params`, recording `fingerprint` (normally the identity's own) in the
/// wrap and its associated data. `params` are not capped here; the caps
/// apply to what [`unwrap`] reads.
fn seal_key(
    identity: &Identity,
    fingerprint: [u8; 8],
    password: &str,
    epoch_id: &str,
    params: KdfParams,
) -> Result<KeyWrap, CryptError> {
    let mut salt = [0u8; SALT_LEN];
    random(&mut salt)?;
    let mut nonce = [0u8; NONCE_LEN];
    random(&mut nonce)?;

    let key = password_key(password, &salt, params)?;
    let sealed = cipher(&key)
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &identity.secret[..],
                aad: &wrap_aad(epoch_id, &fingerprint),
            },
        )
        .map_err(|_| CryptError::Malformed)?;
    Ok(KeyWrap {
        epoch_id: epoch_id.to_string(),
        fingerprint: to_hex(&fingerprint),
        kdf: params,
        salt: to_hex(&salt),
        nonce: to_hex(&nonce),
        sealed: to_hex(&sealed),
    })
}

/// The one-time envelope key: X25519 between `own` and `peer`, refused when
/// non-contributory, then HKDF-SHA256 with salt = ephemeral public ‖
/// recipient public.
fn envelope_key(
    own: &StaticSecret,
    peer: &[u8; 32],
    eph_pub: &[u8; 32],
    recipient: &Recipient,
) -> Result<Zeroizing<[u8; 32]>, CryptError> {
    let shared = own.diffie_hellman(&PublicKey::from(*peer));
    if !shared.was_contributory() {
        return Err(CryptError::LowOrder);
    }
    let mut salt = [0u8; 64];
    salt[..32].copy_from_slice(eph_pub);
    salt[32..].copy_from_slice(&recipient.0);
    let mut key = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(&salt), shared.as_bytes())
        .expand(HKDF_INFO, &mut *key)
        .map_err(|_| CryptError::Malformed)?;
    Ok(key)
}

/// The Argon2id key of a wrap. Invalid parameters (zero passes, too little
/// memory for the lanes) are `Malformed`.
fn password_key(
    password: &str,
    salt: &[u8],
    params: KdfParams,
) -> Result<Zeroizing<[u8; 32]>, CryptError> {
    let params = Params::new(params.m_kib, params.t, params.p, Some(32))
        .map_err(|_| CryptError::Malformed)?;
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut *key)
        .map_err(|_| CryptError::Malformed)?;
    Ok(key)
}

/// A wrap's associated data: epoch id ‖ recipient fingerprint (fixed length,
/// so the split is unambiguous).
fn wrap_aad(epoch_id: &str, fingerprint: &[u8; 8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(epoch_id.len() + 8);
    aad.extend_from_slice(epoch_id.as_bytes());
    aad.extend_from_slice(fingerprint);
    aad
}

fn cipher(key: &[u8; 32]) -> ChaCha20Poly1305 {
    ChaCha20Poly1305::new(Key::from_slice(key))
}

fn random(buf: &mut [u8]) -> Result<(), CryptError> {
    getrandom::getrandom(buf).map_err(|_| CryptError::Random)
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|b| [DIGITS[(b >> 4) as usize], DIGITS[(b & 15) as usize]])
        .map(char::from)
        .collect()
}

/// Exactly `2 * N` lowercase hex characters; anything else is `Malformed`.
/// Works on bytes, so untrusted text never panics.
fn hex_array<const N: usize>(text: &str) -> Result<[u8; N], CryptError> {
    let text = text.as_bytes();
    if text.len() != 2 * N {
        return Err(CryptError::Malformed);
    }
    let mut out = [0u8; N];
    for (byte, pair) in out.iter_mut().zip(text.chunks_exact(2)) {
        *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Ok(out)
}

fn nibble(c: u8) -> Result<u8, CryptError> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        _ => Err(CryptError::Malformed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &str = "fake test password";
    const EPOCH: &str = "abcdefgh12345678";
    const PLAIN: &[u8] = b"FAKE_TOKEN=dotlore-unit-test-not-a-secret\n";

    /// Tiny Argon2 cost: the KDF's strength is not under test, its plumbing is.
    const FAST: KdfParams = KdfParams {
        m_kib: 64,
        t: 1,
        p: 1,
    };

    fn fast_wrap(id: &Identity) -> KeyWrap {
        seal_key(id, fingerprint(&id.recipient()), PASSWORD, EPOCH, FAST).unwrap()
    }

    #[test]
    fn seal_then_open_round_trips() {
        let id = generate().unwrap();
        let env = seal(&id.recipient(), PLAIN).unwrap();

        assert!(is_envelope(&env));
        assert_eq!(&env[..8], MAGIC);
        assert_eq!(env[8], VERSION);
        assert_eq!(env[9..17], fingerprint(&id.recipient()));
        assert!(
            !env.windows(PLAIN.len()).any(|w| w == PLAIN),
            "the envelope holds the plaintext"
        );
        assert_eq!(open(&id, &env).unwrap(), PLAIN);
    }

    #[test]
    fn a_wrong_key_or_a_changed_byte_fails_to_open() {
        let id = generate().unwrap();
        let env = seal(&id.recipient(), PLAIN).unwrap();

        assert!(open(&generate().unwrap(), &env).is_err(), "wrong key");

        let mut body = env.clone();
        body[HEADER_LEN] ^= 1;
        assert!(open(&id, &body).is_err(), "flipped ciphertext byte");

        for i in 0..HEADER_LEN {
            let mut head = env.clone();
            head[i] ^= 1;
            assert!(open(&id, &head).is_err(), "flipped header byte {i}");
        }
    }

    /// With an all-zero ephemeral key every recipient computes an all-zero
    /// shared secret, so anyone could forge that envelope.
    #[test]
    fn a_low_order_key_is_refused() {
        let id = generate().unwrap();
        let mut env = seal(&id.recipient(), PLAIN).unwrap();
        env[HEADER_LEN - 32..HEADER_LEN].fill(0);
        assert_eq!(open(&id, &env), Err(CryptError::LowOrder));

        assert_eq!(
            seal(&Recipient([0; 32]), PLAIN),
            Err(CryptError::LowOrder),
            "sealed to a low-order recipient"
        );
    }

    #[test]
    fn a_wrap_opens_only_with_its_password() {
        let id = generate().unwrap();
        let w = fast_wrap(&id);

        let back = unwrap(&w, PASSWORD, &id.recipient()).unwrap();
        assert_eq!(back.recipient(), id.recipient());
        assert!(
            unwrap(&w, "wrong test password", &id.recipient()).is_err(),
            "a wrong password unwrapped the key"
        );
    }

    #[test]
    fn argon2_params_above_the_caps_are_refused() {
        let id = generate().unwrap();
        let max = KdfParams::MAX;
        for kdf in [
            KdfParams {
                m_kib: max.m_kib + 1,
                ..FAST
            },
            KdfParams {
                t: max.t + 1,
                ..FAST
            },
            KdfParams {
                p: max.p + 1,
                ..FAST
            },
        ] {
            let mut w = fast_wrap(&id);
            w.kdf = kdf;
            assert_eq!(
                unwrap(&w, PASSWORD, &id.recipient()).err(),
                Some(CryptError::KdfLimits),
                "{kdf:?}"
            );
        }
    }

    /// A wrap that opens with the password and names the joined recipient's
    /// fingerprint, but holds another key, is not that epoch's key.
    #[test]
    fn a_wrap_of_another_key_is_refused() {
        let (other, joined) = (generate().unwrap(), generate().unwrap());
        let w = seal_key(
            &other,
            fingerprint(&joined.recipient()),
            PASSWORD,
            EPOCH,
            FAST,
        )
        .unwrap();
        assert_eq!(
            unwrap(&w, PASSWORD, &joined.recipient()).err(),
            Some(CryptError::RecipientMismatch)
        );
    }
}
