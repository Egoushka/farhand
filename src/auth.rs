//! Ed25519 identities, request signatures and grants.

use crate::wire::WireError;
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
    signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_SKEW: i64 = 60;

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn random_id(prefix: &str) -> Result<String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new().fill(&mut bytes).map_err(|_| anyhow::anyhow!("no system randomness"))?;
    Ok(format!("{prefix}{}", hex(&bytes)))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

pub struct Identity(Ed25519KeyPair);

impl Identity {
    /// Creates the key file, readable by its owner only. Fails if it exists.
    pub fn create(path: &Path) -> Result<Identity> {
        let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|_| anyhow::anyhow!("cannot generate a key"))?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        file.write_all(doc.as_ref())?;
        file.sync_all()?;
        Self::load(path)
    }

    pub fn load(path: &Path) -> Result<Identity> {
        let mode = std::fs::metadata(path)
            .with_context(|| format!("no identity at {}; run `farhand init`", path.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            bail!("{} is readable by others; run chmod 600 on it", path.display());
        }
        let pair = Ed25519KeyPair::from_pkcs8(&std::fs::read(path)?)
            .map_err(|_| anyhow::anyhow!("{} is not an Ed25519 key", path.display()))?;
        Ok(Identity(pair))
    }

    pub fn public(&self) -> String {
        B64.encode(self.0.public_key().as_ref())
    }

    pub fn sign(&self, message: &str) -> String {
        B64.encode(self.0.sign(message.as_bytes()).as_ref())
    }
}

pub fn verify(public: &str, message: &str, signature: &str) -> bool {
    let (Ok(key), Ok(sig)) = (B64.decode(public), B64.decode(signature)) else {
        return false;
    };
    UnparsedPublicKey::new(&ED25519, key).verify(message.as_bytes(), &sig).is_ok()
}

/// The machine name is signed, so a request to one machine cannot be replayed to another.
pub fn request_text(machine: &str, op: &str, time: i64, nonce: &str, body: &[u8]) -> String {
    format!("farhand/1 request\n{machine}\n{op}\n{time}\n{nonce}\n{}", sha256(body))
}

/// The request's nonce is signed, so an old reply cannot answer a new request.
pub fn reply_text(machine: &str, nonce: &str, status: u16, body: &[u8]) -> String {
    format!("farhand/1 reply\n{machine}\n{nonce}\n{status}\n{}", sha256(body))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claims {
    pub id: String,
    pub issuer: String,
    pub holder: String,
    pub machine: String,
    pub actions: Vec<String>,
    pub task: String,
    pub from: i64,
    pub until: i64,
    pub max_calls: Option<i64>,
}

/// The claims travel as the exact text that was signed, so no JSON canonical form is needed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub claims: String,
    pub sig: String,
}

impl Grant {
    pub fn issue(identity: &Identity, claims: &Claims) -> Result<Grant> {
        let claims = serde_json::to_string(claims)?;
        let sig = identity.sign(&format!("farhand/1 grant\n{claims}"));
        Ok(Grant { claims, sig })
    }

    pub fn read(&self) -> Result<Claims> {
        serde_json::from_str(&self.claims).context("grant claims")
    }

    /// Checks everything the grant says about itself. Whether its issuer may grant is the config's call.
    pub fn verify(value: &Value, holder: &str, machine: &str, at: i64) -> Result<Claims, WireError> {
        let no = |why: &str| WireError::new("forbidden", format!("grant refused: {why}"));
        let grant: Grant = serde_json::from_value(value.clone()).map_err(|_| no("it is not a farhand grant"))?;
        let claims = grant.read().map_err(|_| no("its claims do not parse"))?;
        if !verify(&claims.issuer, &format!("farhand/1 grant\n{}", grant.claims), &grant.sig) {
            return Err(no("the signature does not match its issuer"));
        }
        if claims.holder != holder {
            return Err(no("it was issued to another key"));
        }
        if claims.machine != machine {
            return Err(no("it is for another machine"));
        }
        if at < claims.from {
            return Err(no("it is not valid yet"));
        }
        if at >= claims.until {
            return Err(no("it has expired"));
        }
        Ok(claims)
    }
}

/// `*` matches any run of characters; everything else is literal.
pub fn matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((head, tail)) => name
            .strip_prefix(head)
            .is_some_and(|rest| (0..=rest.len()).filter(|i| rest.is_char_boundary(*i)).any(|i| matches(tail, &rest[i..]))),
    }
}

pub fn any_match(patterns: &[String], name: &str) -> bool {
    patterns.iter().any(|p| matches(p, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert!(matches("*", "disk-free"));
        assert!(matches("disk-*", "disk-free"));
        assert!(matches("*-free", "disk-free"));
        assert!(!matches("disk", "disk-free"));
        assert!(!matches("mac-*", "disk-free"));
    }

    #[test]
    fn grant_checks() {
        let dir = tempfile::tempdir().unwrap();
        let issuer = Identity::create(&dir.path().join("a")).unwrap();
        let claims = Claims {
            id: "g".into(),
            issuer: issuer.public(),
            holder: "h".into(),
            machine: "m".into(),
            actions: vec!["*".into()],
            task: "t".into(),
            from: 10,
            until: 20,
            max_calls: None,
        };
        let grant = Grant::issue(&issuer, &claims).unwrap();
        let value = serde_json::to_value(&grant).unwrap();
        assert!(Grant::verify(&value, "h", "m", 15).is_ok());
        for (holder, machine, at) in [("x", "m", 15), ("h", "x", 15), ("h", "m", 9), ("h", "m", 20)] {
            assert!(Grant::verify(&value, holder, machine, at).is_err());
        }
        let forged = Grant { claims: grant.claims.replace("\"until\":20", "\"until\":99"), sig: grant.sig };
        assert!(Grant::verify(&serde_json::to_value(forged).unwrap(), "h", "m", 15).is_err());
    }
}
