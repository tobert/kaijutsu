//! Device SSH identity generation for Android pairing.
//!
//! Each phone generates its own revocable Ed25519 keypair. Kotlin encrypts
//! `private_key_openssh` at rest using Android Keystore (StrongBox / Titan M2)
//! and displays `public_key_openssh` (copy / QR) so the person authorizes the
//! device with `kaijutsu-server add-key '<pubkey-file>' --as '<character>'`
//! (adding `--role user --fingerprint 'SHA256:...'` for a root character).

use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, HashAlg, PrivateKey};
use serde::{Deserialize, Serialize};

/// Freshly generated Ed25519 device keypair material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeypairMaterial {
    /// OpenSSH private key PEM text. Must be encrypted by Android Keystore
    /// before touching persistent storage; never logged.
    pub private_key_openssh: String,
    /// Single-line OpenSSH public key (`ssh-ed25519 AAAA... <comment>`).
    pub public_key_openssh: String,
    /// OpenSSH SHA-256 fingerprint (`SHA256:...`), matching `auth.db` and `ssh-add -l`.
    pub fingerprint: String,
}

/// Generate a new Ed25519 keypair for this Android device.
pub fn generate_ed25519_keypair(comment: &str) -> Result<KeypairMaterial, String> {
    let mut key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .map_err(|e| format!("failed to generate Ed25519 key: {e}"))?;
    if !comment.is_empty() {
        key.set_comment(comment);
    }
    let private_key_openssh = key
        .to_openssh(LineEnding::LF)
        .map_err(|e| format!("failed to encode OpenSSH private key: {e}"))?
        .to_string();
    let public_key = key.public_key();
    let public_key_openssh = public_key
        .to_openssh()
        .map_err(|e| format!("failed to encode OpenSSH public key: {e}"))?;
    let fingerprint = public_key.fingerprint(HashAlg::Sha256).to_string();
    Ok(KeypairMaterial {
        private_key_openssh,
        public_key_openssh,
        fingerprint,
    })
}

/// Compute the SHA-256 fingerprint of an OpenSSH private key PEM string without
/// exposing the secret material.
pub fn fingerprint_from_openssh_private(pem: &str) -> Result<String, String> {
    let key = russh::keys::decode_secret_key(pem, None)
        .map_err(|e| format!("invalid OpenSSH private key: {e}"))?;
    Ok(key.public_key().fingerprint(HashAlg::Sha256).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_client::KeySource;

    #[test]
    fn generated_ed25519_keypair_roundtrips_into_key_source() {
        let kp = generate_ed25519_keypair("pixel11-kaijutsu").expect("generate keypair");
        assert!(kp.public_key_openssh.starts_with("ssh-ed25519 "));
        assert!(kp.public_key_openssh.ends_with(" pixel11-kaijutsu"));
        assert!(kp.fingerprint.starts_with("SHA256:"));
        assert_eq!(
            fingerprint_from_openssh_private(&kp.private_key_openssh).unwrap(),
            kp.fingerprint
        );
        let source = KeySource::from_openssh_str(&kp.private_key_openssh, None)
            .expect("KeySource accepts generated PEM");
        assert!(matches!(source, KeySource::InMemory(_)));
    }
}
