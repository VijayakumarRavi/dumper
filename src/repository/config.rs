use crate::crypto::envelope::KeyEnvelope;
use crate::error::DumperError;
use serde::{Deserialize, Serialize};

pub const REPO_FORMAT_VERSION: u32 = 1;
pub const CONFIG_FILE_PATH: &str = "config";

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RepositoryConfig {
    pub format_version: u32,
    pub repository_id: String,
    pub created_at: jiff::Timestamp,
    pub envelope: KeyEnvelope,
}

impl RepositoryConfig {
    pub fn new(password: &str) -> Result<(Self, zeroize::Zeroizing<[u8; 32]>), DumperError> {
        let (envelope, master_key) = KeyEnvelope::create(password)?;
        let repository_id = hex::encode(rand::random::<[u8; 16]>());

        let config = Self {
            format_version: REPO_FORMAT_VERSION,
            repository_id,
            created_at: jiff::Timestamp::now(),
            envelope,
        };

        Ok((config, master_key))
    }

    pub fn unlock(&self, password: &str) -> Result<zeroize::Zeroizing<[u8; 32]>, DumperError> {
        if self.format_version > REPO_FORMAT_VERSION {
            return Err(DumperError::Format(format!(
                "Repository format version {} is newer than supported version {}",
                self.format_version, REPO_FORMAT_VERSION
            )));
        }
        self.envelope.unlock(password)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_original_timestamp_format() {
        let json = r#"{
            "format_version": 1,
            "repository_id": "legacy",
            "created_at": "2026-09-08T02:00:00.123456Z",
            "envelope": {"salt_hex":"", "encrypted_master_key_hex":""}
        }"#;
        let config: RepositoryConfig = serde_json::from_str(json).unwrap();
        assert_eq!(
            serde_json::to_value(&config).unwrap()["created_at"],
            "2026-09-08T02:00:00.123456Z"
        );
    }
}
