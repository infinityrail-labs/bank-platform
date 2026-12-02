//! Locking small secrets before they go into the database (used for two-factor secrets).
//!
//! In plain words: the database keeps a locked copy, and only a server that has the key can unlock it. A stolen
//! database dump or backup is then useless for turning two-factor codes into a working authenticator.
//!
//! How: AES-256-GCM (a standard lock that also detects tampering). Each secret gets its own random 12-byte nonce.
//! The user's id is mixed in as "associated data", so a locked secret copied from one person's row into another's
//! stops opening. Stored text looks like `enc1:` + hex(nonce + locked bytes). The `1` lets us change the method later.
//!
//! The key is 32 random bytes written as 64 hex characters: `SECRET_ENCRYPTION_KEY` (or `..._FILE`). Keep it in your key
//! manager, NOT in the same place as the database backups. Losing it means every two-factor secret is lost
//! (people would have to set two-factor up again); a leaked key plus a leaked database means they are readable.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use rand_core::{OsRng, RngCore};

const PREFIX: &str = "enc1:";
const NONCE_LEN: usize = 12;

#[derive(Clone)]
pub struct SecretBox {
    cipher: Aes256Gcm,
}

impl SecretBox {
    /// `key_hex` must be exactly 64 hex characters.
    pub fn from_hex(key_hex: &str) -> Result<SecretBox, String> {
        let bytes = hex::decode(key_hex.trim()).map_err(|_| "must be hexadecimal".to_string())?;
        if bytes.len() != 32 {
            return Err(format!("must be 32 bytes (64 hex characters), got {}", bytes.len()));
        }
        let cipher = Aes256Gcm::new_from_slice(&bytes).map_err(|_| "bad key".to_string())?;
        Ok(SecretBox { cipher })
    }

    /// Lock `plaintext`. `context` ties it to one row (for example the user's id).
    pub fn seal(&self, context: &[u8], plaintext: &str) -> String {
        let mut nonce = [0u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce);
        let locked = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext.as_bytes(), aad: context })
            .expect("AES-GCM encryption of a small value cannot fail");
        format!("{PREFIX}{}{}", hex::encode(nonce), hex::encode(locked))
    }

    /// Unlock. `None` means wrong key, wrong row, damaged, or not locked text at all.
    pub fn open(&self, context: &[u8], stored: &str) -> Option<String> {
        let body = stored.strip_prefix(PREFIX)?;
        let raw = hex::decode(body).ok()?;
        if raw.len() <= NONCE_LEN {
            return None;
        }
        let (nonce, locked) = raw.split_at(NONCE_LEN);
        let plain = self.cipher.decrypt(Nonce::from_slice(nonce), Payload { msg: locked, aad: context }).ok()?;
        String::from_utf8(plain).ok()
    }
}

/// Is this stored text a locked secret (as opposed to an older plain one)?
pub fn is_locked(stored: &str) -> bool {
    stored.starts_with(PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    #[test]
    fn a_secret_round_trips_and_is_not_stored_in_the_clear() {
        let b = SecretBox::from_hex(KEY).unwrap();
        let locked = b.seal(b"user-1", "JBSWY3DPEHPK3PXP");
        assert!(locked.starts_with("enc1:"));
        assert!(!locked.contains("JBSWY3DPEHPK3PXP"));
        assert_eq!(b.open(b"user-1", &locked).as_deref(), Some("JBSWY3DPEHPK3PXP"));
    }

    #[test]
    fn the_same_secret_locks_differently_each_time() {
        let b = SecretBox::from_hex(KEY).unwrap();
        assert_ne!(b.seal(b"u", "same"), b.seal(b"u", "same"), "a fresh random nonce every time");
    }

    #[test]
    fn it_refuses_the_wrong_key_the_wrong_row_and_tampering() {
        let b = SecretBox::from_hex(KEY).unwrap();
        let other = SecretBox::from_hex(&KEY.replace('0', "1")).unwrap();
        let locked = b.seal(b"user-1", "secret");
        assert!(other.open(b"user-1", &locked).is_none(), "wrong key");
        assert!(b.open(b"user-2", &locked).is_none(), "copied into another person's row");
        let mut damaged = locked.clone().into_bytes();
        let last = damaged.len() - 1;
        damaged[last] = if damaged[last] == b'0' { b'1' } else { b'0' };
        assert!(b.open(b"user-1", &String::from_utf8(damaged).unwrap()).is_none(), "one changed character");
        assert!(b.open(b"user-1", "JBSWY3DPEHPK3PXP").is_none(), "plain text is not locked text");
        assert!(b.open(b"user-1", "enc1:abcd").is_none(), "too short");
    }

    #[test]
    fn keys_must_be_exactly_32_bytes_of_hex() {
        assert!(SecretBox::from_hex("zz").is_err());
        assert!(SecretBox::from_hex("00ff").is_err());
        assert!(SecretBox::from_hex(KEY).is_ok());
    }
}
