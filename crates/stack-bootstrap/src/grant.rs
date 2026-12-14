//! The v5 wire contract shared by the signing and verifying services.
//! A signature covers the grant object alone, with recursively sorted keys,
//! compact UTF-8 JSON and no floating-point fields.
use super::{random, Hubu};
use chrono::{DateTime, Utc};
use ring::signature::{Ed25519KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fmt::Write, io};

pub const VERSION: &str = "hubu-claim-grant/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Amount {
    pub units: String,
    pub scale: u32,
    pub currency: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub grant_version: String,
    pub stack_run_id: String,
    pub spend_auth_token_id: String,
    pub claim_id: String,
    pub account_id: String,
    pub agent_id: String,
    pub operation_key: String,
    pub target: String,
    pub max_amount: Amount,
    pub scope_hash: String,
    pub expires_at: String,
    pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedGrant {
    pub grant: Grant,
    pub signature: String,
}

pub fn hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(result, "{byte:02x}").expect("write to String");
    }
    result
}

pub fn is_hex(value: &str, bytes: usize) -> bool {
    value.len() == bytes * 2
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn canonical(mut value: Value) -> Vec<u8> {
    value.sort_all_objects();
    serde_json::to_vec(&value).expect("JSON value")
}

pub fn digest(value: Value) -> String {
    hex(&Sha256::digest(canonical(value)))
}

pub fn scope_hash(scope: impl Serialize, cost_hash: &str) -> String {
    digest(json!({"execution_scope":scope, "cost_hash":cost_hash}))
}

/// A different signature domain and wire shape from a submission grant.
/// Only the existing, checkpointed provider operation may be read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PollInspection {
    pub inspection_version: String,
    pub stack_run_id: String,
    pub claim_id: String,
    pub grant_hash: String,
    pub operation_hash: String,
    pub poll_nonce: String,
    pub claim_expires_at: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SignedPollInspection {
    pub inspection: PollInspection,
    pub signature: String,
}

pub const POLL_VERSION: &str = "hubu-poll-inspection/v1";
const INVALID: &str = "authorization_signature_invalid";

pub fn poll_nonce() -> io::Result<String> {
    let mut nonce = [0; 16];
    random(&mut nonce)?;
    Ok(hex(&nonce))
}

impl Hubu {
    fn sign(&self, value: Value) -> io::Result<String> {
        let signer = Ed25519KeyPair::from_seed_unchecked(&*self.signing_seed)
            .map_err(|_| super::invalid())?;
        Ok(hex(signer.sign(&canonical(value)).as_ref()))
    }

    pub fn sign_poll_inspection(
        &self,
        claim_id: String,
        grant_hash: String,
        operation_hash: String,
        poll_nonce: String,
        claim_expiry: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> io::Result<SignedPollInspection> {
        if claim_expiry <= now
            || !is_hex(&grant_hash, 32)
            || !is_hex(&operation_hash, 32)
            || !is_hex(&poll_nonce, 16)
        {
            return Err(super::invalid());
        }
        let inspection = PollInspection {
            inspection_version: POLL_VERSION.into(),
            stack_run_id: hex(&self.run_id),
            claim_id,
            grant_hash,
            operation_hash,
            poll_nonce,
            claim_expires_at: claim_expiry.to_rfc3339(),
            expires_at: claim_expiry
                .min(now + chrono::Duration::seconds(10))
                .to_rfc3339(),
        };
        let signature = self.sign(json!(inspection))?;
        Ok(SignedPollInspection {
            inspection,
            signature,
        })
    }

    pub fn sign_grant(&self, mut grant: Grant) -> io::Result<SignedGrant> {
        let mut nonce = [0; 16];
        random(&mut nonce)?;
        grant.nonce = hex(&nonce);
        grant.stack_run_id = hex(&self.run_id);
        grant.grant_version = VERSION.into();
        let signature = self.sign(json!(grant))?;
        Ok(SignedGrant { grant, signature })
    }
}

fn verify_signature(key: &[u8; 32], encoded: &str, value: Value) -> Result<(), &'static str> {
    if !is_hex(encoded, 64) {
        return Err(INVALID);
    }
    let mut signature = [0u8; 64];
    for (i, byte) in signature.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&encoded[2 * i..2 * i + 2], 16).map_err(|_| INVALID)?;
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&canonical(value), &signature)
        .map_err(|_| INVALID)
}

impl SignedPollInspection {
    pub fn verify(
        &self,
        run_id: &[u8; 16],
        key: &[u8; 32],
        nonce: &str,
        original: &SignedGrant,
        operation_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<(), &'static str> {
        let answer = &self.inspection;
        verify_signature(key, &self.signature, json!(answer))?;
        if answer.inspection_version != POLL_VERSION
            || answer.stack_run_id != hex(run_id)
            || answer.poll_nonce != nonce
        {
            return Err(INVALID);
        }
        let expiry = answer
            .expires_at
            .parse::<DateTime<Utc>>()
            .map_err(|_| INVALID)?;
        let lease = answer
            .claim_expires_at
            .parse::<DateTime<Utc>>()
            .map_err(|_| INVALID)?;
        if expiry <= now || expiry > lease || expiry > now + chrono::Duration::seconds(10) {
            return Err("authorization_expired");
        }
        if answer.grant_hash != original.digest()
            || answer.claim_id != original.grant.claim_id
            || answer.operation_hash != operation_hash
        {
            return Err("authorization_mismatch");
        }
        Ok(())
    }
}

impl SignedGrant {
    pub fn digest(&self) -> String {
        digest(json!(self))
    }

    /// Authentication and expiry precede request binding and durable single use.
    pub fn verify(
        &self,
        run_id: &[u8; 16],
        key: &[u8; 32],
        now: DateTime<Utc>,
    ) -> Result<(), &'static str> {
        verify_signature(key, &self.signature, json!(self.grant))?;
        if self.grant.stack_run_id != hex(run_id)
            || self.grant.grant_version != VERSION
            || !is_hex(&self.grant.nonce, 16)
        {
            return Err(INVALID);
        }
        if self
            .grant
            .expires_at
            .parse::<DateTime<Utc>>()
            .map_err(|_| INVALID)?
            <= now
        {
            return Err("authorization_expired");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_signature_round_trip_and_rotation() {
        assert_eq!(
            canonical(json!({"z":2,"a":{"b":"é","a":"x"}})),
            r#"{"a":{"a":"x","b":"é"},"z":2}"#.as_bytes()
        );
        let (hubu, gongbu) = crate::generate().unwrap();
        let now = Utc::now();
        let expiry = now + chrono::Duration::minutes(10);
        let mut signed = hubu
            .sign_grant(Grant {
                grant_version: String::new(),
                stack_run_id: String::new(),
                nonce: String::new(),
                spend_auth_token_id: "token".into(),
                claim_id: "claim".into(),
                account_id: "account".into(),
                agent_id: "agent".into(),
                operation_key: "hubu-decision:decision".into(),
                target: "target".into(),
                max_amount: Amount {
                    units: "5000".into(),
                    scale: 6,
                    currency: "usd".into(),
                },
                scope_hash: scope_hash(json!({"provider":"mock"}), &"a".repeat(64)),
                expires_at: expiry.to_rfc3339(),
            })
            .unwrap();
        let other = crate::generate().unwrap().1;
        assert_eq!(
            signed.verify(&gongbu.run_id, &gongbu.verify_key, now),
            Ok(())
        );
        assert_eq!(
            signed.verify(&other.run_id, &gongbu.verify_key, now),
            Err("authorization_signature_invalid")
        );
        assert_eq!(
            signed.verify(&gongbu.run_id, &other.verify_key, now),
            Err("authorization_signature_invalid")
        );
        assert_eq!(
            signed.verify(&gongbu.run_id, &gongbu.verify_key, expiry),
            Err("authorization_expired")
        );
        verify_read_only_recovery(&signed, expiry);
        signed.grant.target.push('!');
        assert_eq!(
            signed.verify(&gongbu.run_id, &gongbu.verify_key, expiry),
            Err("authorization_signature_invalid")
        );
    }

    fn verify_read_only_recovery(original: &SignedGrant, now: DateTime<Utc>) {
        let (hubu, current) = crate::generate().unwrap();
        let nonce = poll_nonce().unwrap();
        let operation = "a".repeat(64);
        let inspect = |lease| {
            hubu.sign_poll_inspection(
                original.grant.claim_id.clone(),
                original.digest(),
                operation.clone(),
                nonce.clone(),
                lease,
                now,
            )
        };
        assert!(inspect(now).is_err());
        let proof = inspect(now + chrono::Duration::minutes(5)).unwrap();
        let verify = |key: &[u8; 32], challenge: &str, op: &str, at| {
            proof.verify(&current.run_id, key, challenge, original, op, at)
        };
        assert_eq!(verify(&current.verify_key, &nonce, &operation, now), Ok(()));
        assert_eq!(
            verify(
                &crate::generate().unwrap().1.verify_key,
                &nonce,
                &operation,
                now
            ),
            Err(INVALID)
        );
        assert_eq!(
            verify(&current.verify_key, &poll_nonce().unwrap(), &operation, now),
            Err(INVALID)
        );
        assert_eq!(
            verify(&current.verify_key, &nonce, &"b".repeat(64), now),
            Err("authorization_mismatch")
        );
        assert_eq!(
            verify(
                &current.verify_key,
                &nonce,
                &operation,
                now + chrono::Duration::seconds(10)
            ),
            Err("authorization_expired")
        );
    }
}
