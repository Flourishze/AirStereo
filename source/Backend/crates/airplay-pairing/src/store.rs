use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Persisted HAP long-term pairing credentials for an AirPlay 2 receiver (e.g. Apple TV).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingRecord {
    pub client_id: String,
    pub signing_seed_hex: String,
    pub accessory_ltpk_hex: String,
}

impl PairingRecord {
    pub fn new(client_id: &[u8], signing_seed: [u8; 32], accessory_ltpk: &[u8]) -> Self {
        Self {
            client_id: String::from_utf8_lossy(client_id).into_owned(),
            signing_seed_hex: encode_hex(&signing_seed),
            accessory_ltpk_hex: encode_hex(accessory_ltpk),
        }
    }

    pub fn signing_seed(&self) -> Option<[u8; 32]> {
        let bytes = decode_hex(&self.signing_seed_hex)?;
        bytes.try_into().ok()
    }

    pub fn client_id_bytes(&self) -> Vec<u8> {
        self.client_id.as_bytes().to_vec()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PairingStoreFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    devices: HashMap<String, PairingRecord>,
}

/// JSON-backed pairing credential store (`<data_dir>/pairings.json`).
pub struct PairingStore {
    path: PathBuf,
}

impl PairingStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("pairings.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn normalize_key(key: &str) -> String {
        key.trim().to_ascii_uppercase()
    }

    fn load_file(&self) -> PairingStoreFile {
        let Ok(raw) = std::fs::read_to_string(&self.path) else {
            return PairingStoreFile {
                version: 1,
                devices: HashMap::new(),
            };
        };
        serde_json::from_str(&raw).unwrap_or_else(|_| PairingStoreFile {
            version: 1,
            devices: HashMap::new(),
        })
    }

    fn save_file(&self, file: &PairingStoreFile) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(file)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        if std::fs::rename(&tmp, &self.path).is_err() {
            std::fs::write(&self.path, std::fs::read(&tmp)?)?;
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(())
    }

    pub fn get(&self, keys: &[&str]) -> Option<PairingRecord> {
        let file = self.load_file();
        for key in keys {
            if key.trim().is_empty() {
                continue;
            }
            if let Some(rec) = file.devices.get(&Self::normalize_key(key)) {
                return Some(rec.clone());
            }
        }
        None
    }

    pub fn save(&self, key: &str, record: PairingRecord) -> std::io::Result<()> {
        if key.trim().is_empty() {
            return Ok(());
        }
        let mut file = self.load_file();
        file.version = 1;
        file.devices.insert(Self::normalize_key(key), record);
        self.save_file(&file)
    }

    pub fn remove(&self, keys: &[&str]) {
        let mut file = self.load_file();
        let mut changed = false;
        for key in keys {
            if !key.trim().is_empty() && file.devices.remove(&Self::normalize_key(key)).is_some() {
                changed = true;
            }
        }
        if changed {
            let _ = self.save_file(&file);
        }
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().chunks_exact(2) {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
