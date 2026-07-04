use argon2::{password_hash::PasswordHash, Argon2, PasswordVerifier};

/// Verify a WS auth attempt: argon2_hash is the stored PHC string; sha256_hex is the
/// hex-encoded SHA-256 of the password sent by the client.
pub fn verify_hash(argon2_hash: &str, sha256_hex: &str) -> bool {
    let Ok(sha256_bytes) = hex::decode(sha256_hex) else {
        return false;
    };
    let Ok(parsed) = PasswordHash::new(argon2_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(&sha256_bytes, &parsed)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{hash_password, sha256_hex};

    #[test]
    fn round_trips_correct_password() {
        // The server stores Argon2id(SHA-256(pw)); the client sends SHA-256(pw) as hex.
        let stored = hash_password("hunter2");
        assert!(verify_hash(&stored, &sha256_hex("hunter2")));
    }

    #[test]
    fn rejects_wrong_password() {
        let stored = hash_password("hunter2");
        assert!(!verify_hash(&stored, &sha256_hex("wrong")));
    }

    #[test]
    fn rejects_non_hex_client_input() {
        let stored = hash_password("hunter2");
        // Not valid hex → hex::decode fails → false (never reaches argon2).
        assert!(!verify_hash(&stored, "zzzz"));
        // Odd-length hex is also invalid.
        assert!(!verify_hash(&stored, "abc"));
    }

    #[test]
    fn rejects_malformed_stored_hash() {
        // A non-PHC stored hash can't be parsed → false, even with the right password bytes.
        assert!(!verify_hash("not-a-phc-string", &sha256_hex("hunter2")));
        assert!(!verify_hash("", &sha256_hex("hunter2")));
    }
}
