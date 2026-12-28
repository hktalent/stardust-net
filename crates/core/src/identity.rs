//! 节点身份（Ed25519 密钥）与公约同意记录。

use crate::config::{load_json, save_json, Paths};
use crate::covenant;
use iroh::{EndpointId, PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 持久化身份：密钥 + 首次同意公约的记录。
#[derive(Clone)]
pub struct Identity {
    pub secret: SecretKey,
    pub id: EndpointId,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InitRecord {
    pub node_id: String,
    pub covenant_version: String,
    pub covenant_hash: String,
    pub agreed_at_ms: u64,
}

impl Identity {
    /// 由 32 字节 Ed25519 种子导出节点 ID（hex）。
    pub fn node_id_from_seed(seed: &[u8; 32]) -> std::io::Result<[u8; 32]> {
        let sk = SecretKey::from_bytes(seed);
        let pk = sk.public();
        let pub_bytes = pk.as_bytes();
        if pub_bytes.len() != 32 { return Err(std::io::Error::other("bad public key")); }
        let mut out = [0u8; 32];
        out.copy_from_slice(pub_bytes);
        Ok(out)
    }

    pub fn load_or_create(paths: &Paths) -> anyhow::Result<Identity> {
        paths.ensure()?;
        let key_path = paths.identity_key();
        let secret = if key_path.exists() {
            let s = std::fs::read_to_string(&key_path)?;
            let s = s.trim();
            let bytes = hex_decode(s).ok_or_else(|| anyhow::anyhow!("identity.key 格式损坏"))?;
            if bytes.len() != 32 {
                anyhow::bail!("identity.key 长度错误");
            }
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&bytes);
            SecretKey::from_bytes(&arr)
        } else {
            let sk = SecretKey::generate();
            let hex = hex_encode(&sk.to_bytes());
            std::fs::write(&key_path, hex)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
            }
            sk
        };
        let id = secret.public();
        Ok(Identity { secret, id })
    }

    pub fn node_id(&self) -> String {
        self.id.to_string()
    }

    /// 对消息签名（hex）。
    pub fn sign_hex(&self, msg: &[u8]) -> String {
        hex_encode(&self.secret.sign(msg).to_bytes())
    }
}

/// 验证公钥对消息的签名。
pub fn verify_hex(public: &PublicKey, msg: &[u8], sig_hex: &str) -> bool {
    let Some(bytes) = hex_decode(sig_hex) else { return false };
    if bytes.len() != 64 {
        return false;
    }
    let mut arr = [0u8; 64];
    arr.copy_from_slice(&bytes);
    let sig = Signature::from_bytes(&arr);
    public.verify(msg, &sig).is_ok()
}

pub fn init_record_path(paths: &Paths) -> PathBuf {
    paths.root.join("init.json")
}

pub fn load_init_record(paths: &Paths) -> InitRecord {
    load_json(&init_record_path(paths))
}

/// 记录已同意当前公约。
pub fn record_covenant_agreement(paths: &Paths, node_id: &str) -> anyhow::Result<InitRecord> {
    let rec = InitRecord {
        node_id: node_id.to_string(),
        covenant_version: covenant::COVENANT_VERSION.to_string(),
        covenant_hash: covenant::covenant_hash(),
        agreed_at_ms: crate::util::now_ms(),
    };
    save_json(&init_record_path(paths), &rec)?;
    Ok(rec)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 15) as usize] as char);
    }
    s
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_persists_and_signs() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let a = Identity::load_or_create(&paths).unwrap();
        let b = Identity::load_or_create(&paths).unwrap();
        assert_eq!(a.node_id(), b.node_id());
        let sig = a.sign_hex(b"hello");
        assert!(verify_hex(&PublicKey::from_bytes(a.id.as_bytes()).unwrap(), b"hello", &sig));
        assert!(!verify_hex(&a.id, b"hell0", &sig));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(paths.identity_key()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn hex_roundtrip() {
        assert_eq!(hex_decode(&hex_encode(&[0u8, 15, 16, 255])).unwrap(), vec![0, 15, 16, 255]);
        assert!(hex_decode("zz").is_none());
        assert!(hex_decode("abc").is_none());
    }
}