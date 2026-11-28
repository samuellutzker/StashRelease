//! Sync authentication.
//!
//! The server stores `Argon2id(SHA-256(password))` (the PHC string in `password_hash`); clients
//! store `SHA-256(password)` as lowercase hex, never the password itself.
//!
//! **SCRAM (current).** A challenge–response modelled on SCRAM-SHA-256 (RFC 5802/7677), so no
//! replayable secret ever crosses the wire and the client can tell a real server from an impostor:
//!
//! ```text
//! P              = UTF-8 bytes of the lowercase hex SHA-256(password)   (what clients store)
//! SaltedPassword = PBKDF2-HMAC-SHA256(P, salt, iterations)
//! ClientKey      = HMAC(SaltedPassword, "Client Key")
//! StoredKey      = SHA-256(ClientKey)                                    (server stores)
//! ServerKey      = HMAC(SaltedPassword, "Server Key")                    (server stores)
//! AuthMessage    = "stash-scram-sha256-v1," server_nonce "," client_nonce "," salt_b64 "," iterations
//! ClientProof    = ClientKey XOR HMAC(StoredKey, AuthMessage)           (client → server)
//! ServerSig      = HMAC(ServerKey, AuthMessage)                          (server → client in AuthOk)
//! ```
//!
//! The server checks `SHA-256(ClientProof XOR HMAC(StoredKey, AuthMessage)) == StoredKey`. Both
//! nonces are fresh per connection, so a captured proof is useless for another session. Neither
//! StoredKey nor ServerKey lets anyone log in. The client checks ServerSig, which only a server
//! holding the verifier can produce.
//!
//! **Legacy.** Clients from before SCRAM send the raw `SHA-256(password)` hex (replayable). They're
//! accepted while `allow_legacy_auth` is on (the default, so older apps keep working) or while no
//! SCRAM verifier exists yet. A successful legacy login creates the verifier, so servers upgraded in
//! place get one without the operator re-entering the password.

use argon2::{password_hash::PasswordHash, Argon2, PasswordVerifier};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::{Arc, RwLock};
use tracing::{info, warn};

type HmacSha256 = Hmac<Sha256>;

/// Prefix of the stored verifier string and the AuthMessage domain separator.
const SCRAM_TAG: &str = "scram-sha256";
const AUTH_MESSAGE_PREFIX: &str = "stash-scram-sha256-v1";

/// PBKDF2 iterations for new verifiers (OWASP's recommendation for PBKDF2-HMAC-SHA256). Clients
/// cache SaltedPassword per (salt, iterations), so this cost is paid once per device, not per login.
#[cfg(not(test))]
pub const SCRAM_ITERATIONS: u32 = 600_000;
#[cfg(test)]
pub const SCRAM_ITERATIONS: u32 = 4096;

/// Lowest iteration count a client accepts from a server. A fake server offering a tiny count
/// would otherwise get a proof that is cheap to brute-force offline.
#[cfg(not(test))]
pub const SCRAM_MIN_ITERATIONS: u32 = 100_000;
#[cfg(test)]
pub const SCRAM_MIN_ITERATIONS: u32 = 4096;
/// Highest iteration count a client accepts (a fake server could otherwise stall the client).
pub const SCRAM_MAX_ITERATIONS: u32 = 10_000_000;

/// Verify a legacy WS auth attempt or a web login: `argon2_hash` is the stored PHC string;
/// `sha256_hex` is the hex-encoded SHA-256 of the password.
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

/// [`verify_hash`] off the async runtime, at most [`MAX_PARALLEL_VERIFY`] at a time. Argon2 is
/// deliberately expensive (tens of ms of CPU and 19 MiB each, more on a Raspberry Pi), so a flood
/// of login attempts from many addresses must not be able to run hundreds at once and stall the
/// server; excess attempts simply wait their turn.
pub async fn verify_hash_bounded(argon2_hash: String, sha256_hex: String) -> bool {
    static PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_PARALLEL_VERIFY);
    let Ok(_permit) = PERMITS.acquire().await else {
        return false;
    };
    tokio::task::spawn_blocking(move || verify_hash(&argon2_hash, &sha256_hex))
        .await
        .unwrap_or(false)
}

pub const MAX_PARALLEL_VERIFY: usize = 2;

// ── SCRAM primitives (shared by the server side and the mirror client) ─────────────

fn hmac(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut m = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    m.update(msg);
    m.finalize().into_bytes().into()
}

fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn xor32(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = a[i] ^ b[i];
    }
    out
}

/// Constant-time equality for 32-byte values.
fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `SaltedPassword` from the stored client secret (`SHA-256(password)` hex).
pub fn salted_password(password_sha256_hex: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(
        password_sha256_hex.trim().to_ascii_lowercase().as_bytes(),
        salt,
        iterations,
        &mut out,
    );
    out
}

pub fn auth_message(
    server_nonce: &str,
    client_nonce: &str,
    salt_b64: &str,
    iterations: u32,
) -> String {
    format!("{AUTH_MESSAGE_PREFIX},{server_nonce},{client_nonce},{salt_b64},{iterations}")
}

/// Client side: the proof to send, and the server signature to expect back in `AuthOk`.
pub fn client_proof(salted: &[u8; 32], auth_message: &str) -> ([u8; 32], [u8; 32]) {
    let client_key = hmac(salted, b"Client Key");
    let stored_key = sha256(&client_key);
    let client_sig = hmac(&stored_key, auth_message.as_bytes());
    let server_key = hmac(salted, b"Server Key");
    let server_sig = hmac(&server_key, auth_message.as_bytes());
    (xor32(&client_key, &client_sig), server_sig)
}

/// A random nonce for one exchange (base64 of 18 random bytes).
pub fn new_nonce() -> String {
    let mut b = [0u8; 18];
    OsRng.fill_bytes(&mut b);
    B64.encode(b)
}

/// SCRAM parameters the server announces in its `Challenge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScramParams {
    /// Base64 salt.
    pub salt: String,
    pub iterations: u32,
}

/// What the server stores for SCRAM. Serialized into the config file as
/// `scram-sha256$<iterations>$<salt>$<stored_key>$<server_key>$<binding>` (base64 fields), where
/// `binding` ties it to one specific `password_hash`: if that hash is changed by other means
/// (hand-edited config, an older server version), the stale verifier is ignored instead of keeping
/// the old password valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScramVerifier {
    iterations: u32,
    salt: Vec<u8>,
    stored_key: [u8; 32],
    server_key: [u8; 32],
    binding: String,
}

/// Short fingerprint of the Argon2 PHC string the verifier belongs to.
fn binding_for(argon2_phc: &str) -> String {
    hex::encode(&sha256(argon2_phc.as_bytes())[..8])
}

impl ScramVerifier {
    /// Derive a fresh verifier (new random salt) from the client secret `SHA-256(password)` hex,
    /// bound to `argon2_phc`.
    pub fn derive(password_sha256_hex: &str, argon2_phc: &str, iterations: u32) -> Self {
        let mut salt = vec![0u8; 16];
        OsRng.fill_bytes(&mut salt);
        let salted = salted_password(password_sha256_hex, &salt, iterations);
        let client_key = hmac(&salted, b"Client Key");
        ScramVerifier {
            iterations,
            salt,
            stored_key: sha256(&client_key),
            server_key: hmac(&salted, b"Server Key"),
            binding: binding_for(argon2_phc),
        }
    }

    pub fn to_config_string(&self) -> String {
        format!(
            "{SCRAM_TAG}${}${}${}${}${}",
            self.iterations,
            B64.encode(&self.salt),
            B64.encode(self.stored_key),
            B64.encode(self.server_key),
            self.binding
        )
    }

    pub fn parse(s: &str) -> Option<Self> {
        let parts: Vec<&str> = s.trim().split('$').collect();
        let [tag, iters, salt, stored, server, binding] = parts.as_slice() else {
            return None;
        };
        if *tag != SCRAM_TAG {
            return None;
        }
        Some(ScramVerifier {
            iterations: iters.parse().ok().filter(|i| *i > 0)?,
            salt: B64.decode(salt).ok().filter(|s| !s.is_empty())?,
            stored_key: B64.decode(stored).ok()?.try_into().ok()?,
            server_key: B64.decode(server).ok()?.try_into().ok()?,
            binding: binding.to_string(),
        })
    }

    pub fn matches_hash(&self, argon2_phc: &str) -> bool {
        self.binding == binding_for(argon2_phc)
    }

    pub fn params(&self) -> ScramParams {
        ScramParams {
            salt: B64.encode(&self.salt),
            iterations: self.iterations,
        }
    }

    /// Check a client proof. On success returns the base64 server signature for `AuthOk`.
    pub fn verify(
        &self,
        server_nonce: &str,
        client_nonce: &str,
        proof_b64: &str,
    ) -> Option<String> {
        let proof: [u8; 32] = B64.decode(proof_b64.trim()).ok()?.try_into().ok()?;
        let msg = auth_message(
            server_nonce,
            client_nonce,
            &B64.encode(&self.salt),
            self.iterations,
        );
        let client_sig = hmac(&self.stored_key, msg.as_bytes());
        let client_key = xor32(&proof, &client_sig);
        if !ct_eq(&sha256(&client_key), &self.stored_key) {
            return None;
        }
        Some(B64.encode(hmac(&self.server_key, msg.as_bytes())))
    }
}

// ── The server's credential store ───────────────────────────────────────────────

struct Creds {
    argon2: String,
    scram: Option<ScramVerifier>,
}

/// The current password credential: the Argon2 hash (legacy auth, web login, web session key) and
/// the SCRAM verifier, kept consistent. Shared by the sync listener and the web UI.
pub struct AuthStore {
    creds: RwLock<Creds>,
    allow_legacy: bool,
    /// Config file to write an upgraded verifier into (None when the hash didn't come from it,
    /// e.g. `--password-hash` on the command line).
    persist_path: Option<String>,
    /// Signed into every web session cookie; bumping it logs out all browsers (see web.rs).
    session_epoch: std::sync::atomic::AtomicU64,
}

/// Outcome of a legacy (raw-hash) login attempt.
#[derive(Debug, PartialEq, Eq)]
pub enum LegacyOutcome {
    Ok,
    Rejected,
    /// Correct or not, legacy auth is switched off (`allow_legacy_auth = false`).
    Disabled,
}

impl AuthStore {
    /// `scram_cfg` is the stored verifier string, if any; a malformed one, or one bound to a
    /// different `password_hash`, is ignored (and recreated on the next legacy login).
    pub fn new(
        argon2: String,
        scram_cfg: Option<&str>,
        allow_legacy: bool,
        persist_path: Option<String>,
    ) -> Self {
        let scram = scram_cfg.and_then(|s| match ScramVerifier::parse(s) {
            Some(v) if v.matches_hash(&argon2) => Some(v),
            Some(_) => {
                warn!("auth: password_scram belongs to a different password_hash — ignoring it");
                None
            }
            None => {
                warn!("auth: password_scram is malformed — ignoring it");
                None
            }
        });
        AuthStore {
            creds: RwLock::new(Creds { argon2, scram }),
            allow_legacy,
            persist_path,
            session_epoch: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn session_epoch(&self) -> u64 {
        self.session_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn set_session_epoch(&self, epoch: u64) {
        self.session_epoch
            .store(epoch, std::sync::atomic::Ordering::SeqCst)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Creds> {
        self.creds.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Creds> {
        self.creds.write().unwrap_or_else(|e| e.into_inner())
    }

    /// The Argon2 PHC string (web login, and the web session-cookie signing key).
    pub fn argon2(&self) -> String {
        self.read().argon2.clone()
    }

    pub fn has_scram(&self) -> bool {
        self.read().scram.is_some()
    }

    /// Legacy logins are accepted when allowed by config, or while there is no verifier yet (then
    /// they are the only way in, and the first one creates the verifier).
    pub fn legacy_allowed(&self) -> bool {
        self.allow_legacy || !self.has_scram()
    }

    /// Replace both credentials (web UI password change). The caller persists them.
    pub fn set(&self, argon2: String, scram: ScramVerifier) {
        let mut c = self.write();
        c.argon2 = argon2;
        c.scram = Some(scram);
    }

    /// Parameters for this connection's `Challenge`, or None if SCRAM isn't set up yet.
    pub fn challenge_params(&self) -> Option<ScramParams> {
        self.read().scram.as_ref().map(ScramVerifier::params)
    }

    /// Check a SCRAM proof; returns the server signature on success.
    pub fn verify_scram(
        &self,
        server_nonce: &str,
        client_nonce: &str,
        proof: &str,
    ) -> Option<String> {
        if client_nonce.is_empty() {
            return None;
        }
        self.read()
            .scram
            .as_ref()?
            .verify(server_nonce, client_nonce, proof)
    }

    /// Check a legacy login (raw `SHA-256(password)` hex). Blocking (Argon2) — the server uses
    /// [`verify_legacy_bounded`](Self::verify_legacy_bounded).
    #[cfg(test)]
    pub fn verify_legacy(&self, sha256_hex: &str) -> LegacyOutcome {
        if !self.legacy_allowed() {
            return LegacyOutcome::Disabled;
        }
        if verify_hash(&self.argon2(), sha256_hex) {
            LegacyOutcome::Ok
        } else {
            LegacyOutcome::Rejected
        }
    }

    /// [`verify_legacy`](Self::verify_legacy) without blocking the runtime (see
    /// [`verify_hash_bounded`]).
    pub async fn verify_legacy_bounded(&self, sha256_hex: &str) -> LegacyOutcome {
        if !self.legacy_allowed() {
            return LegacyOutcome::Disabled;
        }
        if verify_hash_bounded(self.argon2(), sha256_hex.to_string()).await {
            LegacyOutcome::Ok
        } else {
            LegacyOutcome::Rejected
        }
    }

    /// After a successful legacy login with no verifier yet: derive one from the (now verified)
    /// client secret and persist it. Runs PBKDF2 + file I/O off the async runtime; best-effort.
    pub fn upgrade_from_legacy(self: &Arc<Self>, sha256_hex: String) {
        if self.has_scram() {
            return;
        }
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let argon2 = me.argon2();
            let v = ScramVerifier::derive(&sha256_hex, &argon2, SCRAM_ITERATIONS);
            {
                let mut c = me.write();
                // Another login may have won the race, or the password changed meanwhile.
                if c.scram.is_some() || c.argon2 != argon2 {
                    return;
                }
                c.scram = Some(v.clone());
            }
            info!(
                "auth: created a SCRAM verifier — updated clients now use challenge–response login"
            );
            if let Some(path) = &me.persist_path {
                if let Err(e) = persist_verifier(path, &argon2, &v) {
                    warn!("auth: could not save password_scram to {path}: {e} (it will be recreated next start)");
                }
            }
        });
    }
}

fn persist_verifier(path: &str, argon2: &str, v: &ScramVerifier) -> anyhow::Result<()> {
    let mut cfg = crate::config::Config::load(path)?;
    // Only if the config still holds the hash this verifier is bound to.
    if cfg.password_hash.as_deref() != Some(argon2) {
        anyhow::bail!("password_hash in the config file changed");
    }
    cfg.password_scram = Some(v.to_config_string());
    crate::config::Config::save(path, &cfg)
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
        assert!(!verify_hash(&stored, "zzzz"));
        assert!(!verify_hash(&stored, "abc"));
    }

    #[test]
    fn rejects_malformed_stored_hash() {
        assert!(!verify_hash("not-a-phc-string", &sha256_hex("hunter2")));
        assert!(!verify_hash("", &sha256_hex("hunter2")));
    }

    /// Run a full client exchange against `v`: returns (server's answer, signature client expects).
    fn exchange(
        v: &ScramVerifier,
        client_secret: &str,
        sn: &str,
        cn: &str,
    ) -> (Option<String>, String) {
        let p = v.params();
        let salt = B64.decode(&p.salt).unwrap();
        let salted = salted_password(client_secret, &salt, p.iterations);
        let msg = auth_message(sn, cn, &p.salt, p.iterations);
        let (proof, expected_sig) = client_proof(&salted, &msg);
        (
            v.verify(sn, cn, &B64.encode(proof)),
            B64.encode(expected_sig),
        )
    }

    #[test]
    fn scram_accepts_right_password_and_signs_back() {
        let argon = hash_password("hunter2");
        let v = ScramVerifier::derive(&sha256_hex("hunter2"), &argon, SCRAM_ITERATIONS);
        let (answer, expected) =
            exchange(&v, &sha256_hex("hunter2"), "server-nonce", "client-nonce");
        assert_eq!(
            answer,
            Some(expected),
            "server signature must match what the client derives"
        );
        // Clients may store the hex in upper case; it is normalised.
        let (answer, _) = exchange(&v, &sha256_hex("hunter2").to_uppercase(), "s", "c");
        assert!(answer.is_some());
    }

    #[test]
    fn scram_rejects_wrong_password_and_replay() {
        let argon = hash_password("hunter2");
        let v = ScramVerifier::derive(&sha256_hex("hunter2"), &argon, SCRAM_ITERATIONS);
        assert!(exchange(&v, &sha256_hex("wrong"), "s1", "c1").0.is_none());

        // A proof captured from one session doesn't work under another server nonce.
        let p = v.params();
        let salted = salted_password(
            &sha256_hex("hunter2"),
            &B64.decode(&p.salt).unwrap(),
            p.iterations,
        );
        let (proof, _) = client_proof(&salted, &auth_message("s1", "c1", &p.salt, p.iterations));
        let proof = B64.encode(proof);
        assert!(v.verify("s1", "c1", &proof).is_some());
        assert!(
            v.verify("s2", "c1", &proof).is_none(),
            "replay under a new server nonce must fail"
        );
        assert!(v.verify("s1", "c2", &proof).is_none());
        // Garbage proofs.
        assert!(v.verify("s1", "c1", "not base64!").is_none());
        assert!(v.verify("s1", "c1", &B64.encode([0u8; 16])).is_none());
    }

    #[test]
    fn verifier_string_round_trips_and_binds_to_hash() {
        let argon = hash_password("hunter2");
        let v = ScramVerifier::derive(&sha256_hex("hunter2"), &argon, SCRAM_ITERATIONS);
        let s = v.to_config_string();
        assert!(s.starts_with("scram-sha256$4096$"));
        assert_eq!(ScramVerifier::parse(&s), Some(v.clone()));
        assert!(v.matches_hash(&argon));
        assert!(
            !v.matches_hash(&hash_password("hunter2")),
            "new salt = different PHC = no match"
        );
        assert!(ScramVerifier::parse("scram-sha256$x$y").is_none());
        assert!(ScramVerifier::parse("").is_none());
    }

    #[test]
    fn store_ignores_verifier_for_another_hash() {
        let old = hash_password("old");
        let v = ScramVerifier::derive(&sha256_hex("old"), &old, SCRAM_ITERATIONS);
        // password_hash changed by hand, verifier left behind → must not keep "old" working.
        let store = AuthStore::new(
            hash_password("new"),
            Some(&v.to_config_string()),
            false,
            None,
        );
        assert!(!store.has_scram());
        assert!(
            store.legacy_allowed(),
            "no verifier → legacy is the bootstrap path"
        );
    }

    #[test]
    fn legacy_policy() {
        let argon = hash_password("pw");
        let v =
            ScramVerifier::derive(&sha256_hex("pw"), &argon, SCRAM_ITERATIONS).to_config_string();

        let strict = AuthStore::new(argon.clone(), Some(&v), false, None);
        assert_eq!(
            strict.verify_legacy(&sha256_hex("pw")),
            LegacyOutcome::Disabled
        );

        let compat = AuthStore::new(argon.clone(), Some(&v), true, None);
        assert_eq!(compat.verify_legacy(&sha256_hex("pw")), LegacyOutcome::Ok);
        assert_eq!(
            compat.verify_legacy(&sha256_hex("no")),
            LegacyOutcome::Rejected
        );
    }

    #[tokio::test]
    async fn legacy_login_upgrades_and_persists() {
        let dir = std::env::temp_dir().join(format!("stash-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("conf.toml").to_string_lossy().to_string();
        let argon = hash_password("pw");
        let cfg = crate::config::Config {
            password_hash: Some(argon.clone()),
            ..Default::default()
        };
        crate::config::Config::save(&path, &cfg).unwrap();

        let store = Arc::new(AuthStore::new(
            argon.clone(),
            None,
            true,
            Some(path.clone()),
        ));
        assert!(store.challenge_params().is_none());
        assert_eq!(store.verify_legacy(&sha256_hex("pw")), LegacyOutcome::Ok);
        store.upgrade_from_legacy(sha256_hex("pw"));
        for _ in 0..100 {
            if store.has_scram() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(store.has_scram());
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Persisted, and a fresh store from the saved config accepts a SCRAM login.
        let saved = crate::config::Config::load(&path).unwrap();
        let reloaded = AuthStore::new(argon, saved.password_scram.as_deref(), true, None);
        let p = reloaded.challenge_params().expect("verifier persisted");
        let salted = salted_password(
            &sha256_hex("pw"),
            &B64.decode(&p.salt).unwrap(),
            p.iterations,
        );
        let (proof, sig) = client_proof(&salted, &auth_message("sn", "cn", &p.salt, p.iterations));
        assert_eq!(
            reloaded.verify_scram("sn", "cn", &B64.encode(proof)),
            Some(B64.encode(sig))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fixed test vector so the Android/iOS implementations can be checked against the server.
    #[test]
    fn cross_platform_vector() {
        let secret = sha256_hex("hunter2");
        let salt = b"stash-test-salt!";
        let salted = salted_password(&secret, salt, 4096);
        let salt_b64 = B64.encode(salt);
        let msg = auth_message("server-nonce", "client-nonce", &salt_b64, 4096);
        assert_eq!(
            msg,
            "stash-scram-sha256-v1,server-nonce,client-nonce,c3Rhc2gtdGVzdC1zYWx0IQ==,4096"
        );
        let (proof, sig) = client_proof(&salted, &msg);
        // Printed for the client test suites (cargo test cross_platform_vector -- --nocapture).
        println!(
            "salted={} proof={} sig={}",
            hex::encode(salted),
            B64.encode(proof),
            B64.encode(sig)
        );
        assert_eq!(
            hex::encode(salted),
            "0bb1601797cf803a1e49b4ddff6555237c1788d78d1de5d9018049256933eeb3"
        );
        assert_eq!(
            B64.encode(proof),
            "Fnb7lNFidyVkW1wbHkAEvPyKs09g/I04aBQwUNNH8Ig="
        );
        assert_eq!(
            B64.encode(sig),
            "KHi+RJ2dlWxNT/TY3o5jzVp9tb0pWl9XaGqB+C1pFOs="
        );
        assert_eq!(B64.encode(proof).len(), 44);
    }
}
