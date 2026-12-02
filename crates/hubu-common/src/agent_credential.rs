//! Format of per-agent and registration credentials (v0.3.1 spec, section 4).
//!
//! These pure helpers live here so the owner CLI, the Hubu API and the Hubu
//! MCP server mint and parse credentials the same way. The credential store
//! and its lifecycle stay in `hubu-core`.
//!
//! Format: `hubu_agent_<credential_id>_<secret>` for an agent credential and
//! `hubu_reg_<credential_id>_<secret>` for a registration credential. The id is
//! 16 random bytes and the secret 32 random bytes, both lowercase base32
//! without padding.
use sha2::{Digest, Sha256};

pub const AGENT_CREDENTIAL_PREFIX: &str = "hubu_agent_";
pub const REGISTRATION_CREDENTIAL_PREFIX: &str = "hubu_reg_";
pub const VERIFICATION_HASH_PREFIX: &str = "sha256:";
const CREDENTIAL_ID_BYTES: usize = 16;
const SECRET_BYTES: usize = 32;
const BASE32_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// Which class a presented credential claims by its prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialKind {
    Agent,
    Registration,
}

impl CredentialKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Agent => AGENT_CREDENTIAL_PREFIX,
            Self::Registration => REGISTRATION_CREDENTIAL_PREFIX,
        }
    }
}

/// A presented credential split into its id and secret. The secret is kept
/// only long enough to hash it and is never formatted by `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedCredential {
    pub kind: CredentialKind,
    pub credential_id: String,
    secret: String,
}

impl std::fmt::Debug for ParsedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedCredential")
            .field("kind", &self.kind)
            .field("credential_id", &self.credential_id)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl ParsedCredential {
    pub fn verification_hash(&self) -> String {
        verification_hash(&self.secret)
    }
}

/// Splits a bearer into kind, id and secret. Returns `None` for anything that
/// is not exactly the per-agent or registration format, including the shared
/// v0.3.0 agent credential.
pub fn parse_credential(token: &str) -> Option<ParsedCredential> {
    let (kind, rest) = [CredentialKind::Agent, CredentialKind::Registration]
        .into_iter()
        .find_map(|kind| token.strip_prefix(kind.prefix()).map(|rest| (kind, rest)))?;
    let (credential_id, secret) = rest.split_once('_')?;
    if !is_base32(credential_id, CREDENTIAL_ID_BYTES) || !is_base32(secret, SECRET_BYTES) {
        return None;
    }
    Some(ParsedCredential {
        kind,
        credential_id: credential_id.to_string(),
        secret: secret.to_string(),
    })
}

/// Formats a credential from caller-supplied random bytes: the first 16 bytes
/// become the id and the last 32 the secret. The caller owns the entropy
/// source, so this module needs no random number generator.
pub fn format_credential(kind: CredentialKind, entropy: &[u8; 48]) -> String {
    format!(
        "{}{}_{}",
        kind.prefix(),
        base32(&entropy[..CREDENTIAL_ID_BYTES]),
        base32(&entropy[CREDENTIAL_ID_BYTES..])
    )
}

/// `sha256:<hex>` of the secret part of a credential.
pub fn verification_hash(secret: &str) -> String {
    let digest = Sha256::digest(secret.as_bytes());
    let mut out = String::with_capacity(VERIFICATION_HASH_PREFIX.len() + 64);
    out.push_str(VERIFICATION_HASH_PREFIX);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub fn is_valid_credential_id(credential_id: &str) -> bool {
    is_base32(credential_id, CREDENTIAL_ID_BYTES)
}

pub fn is_valid_verification_hash(hash: &str) -> bool {
    hash.strip_prefix(VERIFICATION_HASH_PREFIX)
        .is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

fn base32_len(bytes: usize) -> usize {
    (bytes * 8).div_ceil(5)
}

fn is_base32(value: &str, bytes: usize) -> bool {
    value.len() == base32_len(bytes) && value.bytes().all(|b| BASE32_ALPHABET.contains(&b))
}

fn base32(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(base32_len(bytes.len()));
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(BASE32_ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(BASE32_ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}
