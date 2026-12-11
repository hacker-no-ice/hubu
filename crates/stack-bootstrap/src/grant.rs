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

impl Hubu {
    pub fn sign_grant(&self, mut grant: Grant) -> io::Result<SignedGrant> {
        let mut nonce = [0; 16];
        random(&mut nonce)?;
        grant.nonce = hex(&nonce);
        grant.stack_run_id = hex(&self.run_id);
        grant.grant_version = VERSION.into();
        let signer = Ed25519KeyPair::from_seed_unchecked(&*self.signing_seed)
            .map_err(|_| super::invalid())?;
        let signature = hex(signer.sign(&canonical(json!(grant))).as_ref());
        Ok(SignedGrant { grant, signature })
    }
}

impl SignedGrant {
    /// Authentication and expiry precede request binding and durable single use.
    pub fn verify(
        &self,
        run_id: &[u8; 16],
        key: &[u8; 32],
        now: DateTime<Utc>,
    ) -> Result<(), &'static str> {
        const INVALID: &str = "authorization_signature_invalid";
        if !is_hex(&self.signature, 64) {
            return Err(INVALID);
        }
        let mut signature = [0u8; 64];
        for (i, byte) in signature.iter_mut().enumerate() {
            *byte =
                u8::from_str_radix(&self.signature[2 * i..2 * i + 2], 16).map_err(|_| INVALID)?;
        }
        UnparsedPublicKey::new(&ED25519, key)
            .verify(&canonical(json!(self.grant)), &signature)
            .map_err(|_| INVALID)?;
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
        signed.grant.target.push('!');
        assert_eq!(
            signed.verify(&gongbu.run_id, &gongbu.verify_key, expiry),
            Err("authorization_signature_invalid")
        );
    }
}
