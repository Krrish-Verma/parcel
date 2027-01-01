use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const CHUNK_SIZE: u64 = 4 * 1024 * 1024;
pub const MAX_CHUNKS: u64 = 16_384;
pub const EXPIRATIONS: [u64; 3] = [1, 24, 72];

#[derive(Clone, Deserialize, Serialize)]
pub struct Manifest {
    pub filename: String,
    pub size: u64,
    pub hashes: Vec<String>,
    pub hours: u64,
}

impl Manifest {
    pub fn valid(&self, max_bytes: u64) -> bool {
        !self.filename.trim().is_empty()
            && self.filename.len() <= 255
            && !self
                .filename
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\'))
            && !matches!(self.filename.as_str(), "." | "..")
            && self.size <= max_bytes
            && self.size.div_ceil(CHUNK_SIZE) <= MAX_CHUNKS
            && self.size.div_ceil(CHUNK_SIZE) as usize == self.hashes.len()
            && self.hashes.iter().all(|hash| is_hex(hash, 64))
            && EXPIRATIONS.contains(&self.hours)
    }

    pub fn content_id(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(format!("parcel-v1\n{}\n{}\n", self.size, CHUNK_SIZE));
        hash.update(self.hashes.join("\n"));
        hash.update(b"\n");
        hex::encode(hash.finalize())
    }

    pub fn chunk_len(&self, index: usize) -> Option<u64> {
        self.hashes.get(index)?;
        Some((self.size - index as u64 * CHUNK_SIZE).min(CHUNK_SIZE))
    }
}

pub fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Deserialize, Serialize)]
pub struct Status {
    pub id: String,
    pub content_id: String,
    pub confirmed: Vec<usize>,
    pub confirmed_bytes: u64,
    pub expires: i64,
    pub complete: bool,
    pub sharing: bool,
}

#[derive(Deserialize, Serialize)]
pub struct Created {
    pub owner_token: String,
    #[serde(flatten)]
    pub status: Status,
}

#[derive(Deserialize, Serialize)]
pub struct Share {
    pub token: String,
}

#[derive(Deserialize, Serialize)]
pub struct Details {
    pub filename: String,
    pub size: u64,
    pub expires: i64,
}
