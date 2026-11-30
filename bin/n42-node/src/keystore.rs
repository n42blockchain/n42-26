use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use rand::Rng;
use scrypt::{Params as ScryptParams, scrypt};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Scrypt-AES-GCM encrypted keystore for BLS validator private keys.
///
/// Format inspired by Ethereum web3 keystore v3:
/// - KDF: scrypt (N=8192, r=8, p=1 — balanced for server use)
/// - Cipher: AES-256-GCM (authenticated encryption)
#[derive(Serialize, Deserialize)]
pub struct Keystore {
    /// Scrypt salt (32 bytes, hex-encoded).
    pub salt: String,
    /// AES-GCM nonce (12 bytes, hex-encoded).
    pub nonce: String,
    /// Encrypted BLS secret key (32 bytes plaintext → 48 bytes ciphertext+tag, hex-encoded).
    pub ciphertext: String,
    pub scrypt_log_n: u8,
    pub scrypt_r: u32,
    pub scrypt_p: u32,
}

impl Keystore {
    /// Encrypts a 32-byte BLS secret key with the given password.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn encrypt(secret_key_bytes: &[u8; 32], password: &str) -> Result<Self, String> {
        let mut salt = [0u8; 32];
        let mut nonce_bytes = [0u8; 12];
        rand::rng().fill_bytes(&mut salt);
        rand::rng().fill_bytes(&mut nonce_bytes);

        let scrypt_log_n: u8 = 13; // N=8192
        let scrypt_r: u32 = 8;
        let scrypt_p: u32 = 1;
        let params = ScryptParams::new(scrypt_log_n, scrypt_r, scrypt_p)
            .map_err(|e| format!("scrypt params: {e}"))?;

        let mut derived_key = [0u8; 32];
        scrypt(password.as_bytes(), &salt, &params, &mut derived_key)
            .map_err(|e| format!("scrypt KDF: {e}"))?;

        let cipher =
            Aes256Gcm::new_from_slice(&derived_key).map_err(|e| format!("AES init: {e}"))?;
        let nonce =
            Nonce::try_from(nonce_bytes.as_slice()).map_err(|e| format!("AES nonce: {e}"))?;
        let ciphertext = cipher
            .encrypt(&nonce, secret_key_bytes.as_ref())
            .map_err(|e| format!("AES encrypt: {e}"))?;

        Ok(Self {
            salt: hex::encode(salt),
            nonce: hex::encode(nonce_bytes),
            ciphertext: hex::encode(ciphertext),
            scrypt_log_n,
            scrypt_r,
            scrypt_p,
        })
    }

    /// Decrypts the keystore with the given password, returning the 32-byte BLS secret key.
    pub fn decrypt(&self, password: &str) -> Result<[u8; 32], String> {
        let salt = hex::decode(&self.salt).map_err(|e| format!("invalid salt hex: {e}"))?;
        if salt.len() != 32 {
            return Err(format!(
                "invalid salt length: expected 32 bytes, got {}",
                salt.len()
            ));
        }
        let nonce_bytes =
            hex::decode(&self.nonce).map_err(|e| format!("invalid nonce hex: {e}"))?;
        if nonce_bytes.len() != 12 {
            return Err(format!(
                "invalid nonce length: expected 12 bytes, got {}",
                nonce_bytes.len()
            ));
        }
        let ciphertext =
            hex::decode(&self.ciphertext).map_err(|e| format!("invalid ciphertext hex: {e}"))?;

        // Validate scrypt parameters to prevent resource exhaustion from malformed keystores.
        if self.scrypt_log_n > 20 {
            return Err(format!(
                "scrypt_log_n {} is unreasonably large (max 20)",
                self.scrypt_log_n
            ));
        }
        let params = ScryptParams::new(self.scrypt_log_n, self.scrypt_r, self.scrypt_p)
            .map_err(|e| format!("scrypt params: {e}"))?;
        let mut derived_key = [0u8; 32];
        scrypt(password.as_bytes(), &salt, &params, &mut derived_key)
            .map_err(|e| format!("scrypt KDF: {e}"))?;

        let cipher =
            Aes256Gcm::new_from_slice(&derived_key).map_err(|e| format!("AES init: {e}"))?;
        let nonce =
            Nonce::try_from(nonce_bytes.as_slice()).map_err(|e| format!("AES nonce: {e}"))?;
        let plaintext = cipher
            .decrypt(&nonce, ciphertext.as_ref())
            .map_err(|_| "decryption failed: wrong password or corrupted keystore".to_string())?;

        plaintext
            .try_into()
            .map_err(|v: Vec<u8>| format!("decrypted key is {} bytes, expected 32", v.len()))
    }

    /// Saves the keystore to a JSON file.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create keystore parent {}: {e}", parent.display()))?;
        }
        let json =
            serde_json::to_string_pretty(self).map_err(|e| format!("serialize keystore: {e}"))?;
        // The keystore is a secret file: create it 0600 and tighten an
        // existing file before writing, so `load` accepts it.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .open(path)
            .map_err(|e| format!("write keystore to {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("restrict keystore {}: {e}", path.display()))?;
        }
        std::io::Write::write_all(&mut file, json.as_bytes())
            .map_err(|e| format!("write keystore to {}: {e}", path.display()))
    }

    /// Loads a keystore from a JSON file. The file must be private to the
    /// node's user (see [`crate::secret_file`]).
    pub fn load(path: &Path) -> Result<Self, String> {
        let json = crate::secret_file::read_private_file("N42_KEYSTORE_PATH", path)?;
        serde_json::from_str(&json).map_err(|e| format!("parse keystore {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encrypt_decrypt_roundtrip() {
        let secret = [0xABu8; 32];
        let keystore = Keystore::encrypt(&secret, "test-password-123").unwrap();
        assert_eq!(keystore.decrypt("test-password-123").unwrap(), secret);
    }

    #[test]
    fn test_wrong_password_fails() {
        let keystore = Keystore::encrypt(&[0xCDu8; 32], "correct-password").unwrap();
        assert!(keystore.decrypt("wrong-password").is_err());
    }

    #[test]
    fn test_save_load_roundtrip() {
        let secret = [0xEFu8; 32];
        let keystore = Keystore::encrypt(&secret, "file-test").unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-keystore.json");

        keystore.save(&path).unwrap();
        let loaded = Keystore::load(&path).unwrap();
        assert_eq!(loaded.decrypt("file-test").unwrap(), secret);
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_a_private_file_and_load_refuses_an_open_one() {
        use std::os::unix::fs::PermissionsExt;
        let keystore = Keystore::encrypt(&[0x11u8; 32], "perm-test").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keystore.json");

        // An existing world-readable file is tightened by save.
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        keystore.save(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(Keystore::load(&path).is_ok());

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let error = Keystore::load(&path).err().unwrap();
        assert!(error.contains("chmod 600"), "{error}");
    }
}
