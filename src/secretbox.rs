//! Locking small secrets before they go into the database (used for two-factor secrets), with key rotation.
//!
//! In plain words: the database keeps a locked copy, and only a server that has the key can unlock it. A stolen
//! database dump or backup is then useless for turning two-factor codes into a working authenticator.
//!
//! How: AES-256-GCM (a standard lock that also detects tampering). Each secret gets its own random 12-byte nonce.
//! The user's id is mixed in as "associated data", so a locked secret copied from one person's row into another's
//! stops opening.
//!
//! Stored text looks like `enc2:<key id>:<hex of nonce + locked bytes>`. The key id (8 hex characters, taken from a
//! hash of the key, never the key itself) says which key locked it. That is what makes ROTATION possible:
//!
//! 1. make a new key and set it as `SECRET_ENCRYPTION_KEY`; move the old one to `SECRET_ENCRYPTION_KEY_PREVIOUS`;
//! 2. old secrets still open (the id picks the old key) and are re-locked with the new key the next time they are used;
//! 3. run `bank_backend rotate-secrets` to re-lock all the rest now, then drop the old key.
//!
//! Older `enc1:` text (no key id) still opens: every key is tried.
//!
//! Keys are 32 random bytes written as 64 hex characters. Keep them in your key manager, NOT beside the database
//! backups. Losing every key that locked a secret means those people must set two-factor up again; a leaked key plus a
//! leaked database makes the secrets readable.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

const V1: &str = "enc1:";
const V2: &str = "enc2:";
const NONCE_LEN: usize = 12;

#[derive(Clone)]
struct Key {
    id: String,
    cipher: Aes256Gcm,
}

impl Key {
    fn from_hex(key_hex: &str) -> Result<Key, String> {
        let bytes = hex::decode(key_hex.trim()).map_err(|_| "must be hexadecimal".to_string())?;
        if bytes.len() != 32 {
            return Err(format!("must be 32 bytes (64 hex characters), got {}", bytes.len()));
        }
        let cipher = Aes256Gcm::new_from_slice(&bytes).map_err(|_| "bad key".to_string())?;
        // The id is a fingerprint of the key. It reveals nothing useful about the key itself.
        let id = hex::encode(&Sha256::digest([b"key-id:".as_slice(), &bytes].concat())[..4]);
        Ok(Key { id, cipher })
    }

    fn open_body(&self, context: &[u8], body: &str) -> Option<String> {
        let raw = hex::decode(body).ok()?;
        if raw.len() <= NONCE_LEN {
            return None;
        }
        let (nonce, locked) = raw.split_at(NONCE_LEN);
        let plain = self.cipher.decrypt(Nonce::from_slice(nonce), Payload { msg: locked, aad: context }).ok()?;
        String::from_utf8(plain).ok()
    }
}

#[derive(Clone)]
pub struct SecretBox {
    current: Key,
    previous: Vec<Key>,
}

impl SecretBox {
    /// A box with one key (each must be exactly 64 hex characters).
    #[cfg(test)]
    pub fn from_hex(key_hex: &str) -> Result<SecretBox, String> {
        SecretBox::with_previous(key_hex, &[])
    }

    /// `current` locks new secrets. `previous` keys only unlock (during a rotation).
    pub fn with_previous(current: &str, previous: &[&str]) -> Result<SecretBox, String> {
        let current = Key::from_hex(current)?;
        let previous = previous.iter().map(|k| Key::from_hex(k)).collect::<Result<Vec<_>, _>>()?;
        Ok(SecretBox { current, previous })
    }

    /// Lock `plaintext` with the current key. `context` ties it to one row (for example the user's id).
    pub fn seal(&self, context: &[u8], plaintext: &str) -> String {
        let mut nonce = [0u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce);
        let locked = self
            .current
            .cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext.as_bytes(), aad: context })
            .expect("AES-GCM encryption of a small value cannot fail");
        format!("{V2}{}:{}{}", self.current.id, hex::encode(nonce), hex::encode(locked))
    }

    /// Unlock. `None` means no key fits, wrong row, damaged, or not locked text at all.
    pub fn open(&self, context: &[u8], stored: &str) -> Option<String> {
        if let Some(rest) = stored.strip_prefix(V2) {
            let (id, body) = rest.split_once(':')?;
            let key = std::iter::once(&self.current).chain(self.previous.iter()).find(|k| k.id == id)?;
            return key.open_body(context, body);
        }
        let body = stored.strip_prefix(V1)?;
        std::iter::once(&self.current).chain(self.previous.iter()).find_map(|k| k.open_body(context, body))
    }

    /// Is this stored text locked with the CURRENT key in the newest format? If not, it should be re-locked.
    pub fn is_current(&self, stored: &str) -> bool {
        stored.strip_prefix(V2).and_then(|r| r.split_once(':')).is_some_and(|(id, _)| id == self.current.id)
    }

    /// The current key's id, for logs and for checking which key is in use. It is not secret.
    pub fn current_id(&self) -> &str {
        &self.current.id
    }
}

/// Is this stored text a locked secret (as opposed to an older plain one)?
pub fn is_locked(stored: &str) -> bool {
    stored.starts_with(V1) || stored.starts_with(V2)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
    const KEY2: &str = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";

    #[test]
    fn a_secret_round_trips_and_is_not_stored_in_the_clear() {
        let b = SecretBox::from_hex(KEY).unwrap();
        let locked = b.seal(b"user-1", "JBSWY3DPEHPK3PXP");
        assert!(locked.starts_with("enc2:"));
        assert!(locked.contains(b.current_id()), "the key id is in the text");
        assert!(!locked.contains("JBSWY3DPEHPK3PXP"));
        assert_eq!(b.open(b"user-1", &locked).as_deref(), Some("JBSWY3DPEHPK3PXP"));
        assert!(b.is_current(&locked));
    }

    #[test]
    fn the_same_secret_locks_differently_each_time() {
        let b = SecretBox::from_hex(KEY).unwrap();
        assert_ne!(b.seal(b"u", "same"), b.seal(b"u", "same"), "a fresh random nonce every time");
    }

    #[test]
    fn it_refuses_the_wrong_key_the_wrong_row_and_tampering() {
        let b = SecretBox::from_hex(KEY).unwrap();
        let other = SecretBox::from_hex(KEY2).unwrap();
        let locked = b.seal(b"user-1", "secret");
        assert!(other.open(b"user-1", &locked).is_none(), "wrong key");
        assert!(b.open(b"user-2", &locked).is_none(), "copied into another person's row");
        let mut damaged = locked.clone().into_bytes();
        let last = damaged.len() - 1;
        damaged[last] = if damaged[last] == b'0' { b'1' } else { b'0' };
        assert!(b.open(b"user-1", &String::from_utf8(damaged).unwrap()).is_none(), "one changed character");
        assert!(b.open(b"user-1", "JBSWY3DPEHPK3PXP").is_none(), "plain text is not locked text");
        assert!(b.open(b"user-1", "enc2:abcd").is_none(), "no key id or body");
        assert!(b.open(b"user-1", "enc1:abcd").is_none(), "too short");
    }

    #[test]
    fn keys_must_be_exactly_32_bytes_of_hex() {
        assert!(SecretBox::from_hex("zz").is_err());
        assert!(SecretBox::from_hex("00ff").is_err());
        assert!(SecretBox::from_hex(KEY).is_ok());
        assert!(SecretBox::with_previous(KEY, &["not hex"]).is_err());
    }

    #[test]
    fn rotation_old_secrets_open_with_the_old_key_kept_and_are_not_current() {
        let old = SecretBox::from_hex(KEY).unwrap();
        let locked_with_old = old.seal(b"u", "S3CRET");
        // The new key becomes current; the old one is kept only to unlock.
        let rotating = SecretBox::with_previous(KEY2, &[KEY]).unwrap();
        assert_eq!(rotating.open(b"u", &locked_with_old).as_deref(), Some("S3CRET"));
        assert!(!rotating.is_current(&locked_with_old), "still needs re-locking");
        let relocked = rotating.seal(b"u", "S3CRET");
        assert!(rotating.is_current(&relocked));
        // After the old key is dropped, only the re-locked copy still opens.
        let finished = SecretBox::from_hex(KEY2).unwrap();
        assert_eq!(finished.open(b"u", &relocked).as_deref(), Some("S3CRET"));
        assert!(finished.open(b"u", &locked_with_old).is_none(), "the dropped key cannot be guessed");
        assert_ne!(old.current_id(), finished.current_id());
    }

    #[test]
    fn older_enc1_text_without_a_key_id_still_opens() {
        use aes_gcm::aead::Aead as _;
        // Build text the way the first version did.
        let key = hex::decode(KEY).unwrap();
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let nonce = [7u8; NONCE_LEN];
        let locked = cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: b"OLD", aad: b"u" }).unwrap();
        let v1 = format!("enc1:{}{}", hex::encode(nonce), hex::encode(locked));
        let b = SecretBox::with_previous(KEY2, &[KEY]).unwrap();
        assert_eq!(b.open(b"u", &v1).as_deref(), Some("OLD"));
        assert!(!b.is_current(&v1), "the old format is always re-locked");
    }
}
