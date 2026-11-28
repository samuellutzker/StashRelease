//! TLS support for the sync WebSocket (wss://).
//!
//! Home servers rarely have a CA-signed certificate, so by default we generate
//! a self-signed one and let clients pin it by its SHA-256 fingerprint
//! (trust-on-first-use). A user-supplied cert/key (e.g. from a reverse proxy or
//! an internal CA) is used as-is if the paths already exist.

use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context};
use sha2::{Digest, Sha256};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

pub struct Tls {
    pub acceptor: TlsAcceptor,
    /// Uppercase, colon-separated SHA-256 of the leaf certificate (DER).
    pub fingerprint: String,
}

/// Resolve the cert/key paths (defaulting under `<data_dir>/tls/`), generating a
/// self-signed pair if they don't yet exist, then build a `TlsAcceptor`.
pub fn load(
    data_dir: &str,
    cert_path: Option<&str>,
    key_path: Option<&str>,
) -> anyhow::Result<Tls> {
    let default_dir = format!("{}/tls", data_dir);
    let cert_path = cert_path
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{}/cert.pem", default_dir));
    let key_path = key_path
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{}/key.pem", default_dir));

    if !Path::new(&cert_path).exists() || !Path::new(&key_path).exists() {
        generate_self_signed(&cert_path, &key_path)
            .context("generating self-signed certificate")?;
    }

    let certs = load_certs(&cert_path)?;
    let key = load_key(&key_path)?;
    let leaf = certs
        .first()
        .ok_or_else(|| anyhow!("no certificate found in {}", cert_path))?;
    let fingerprint = fingerprint_of(leaf);

    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("building rustls ServerConfig")?;

    Ok(Tls {
        acceptor: TlsAcceptor::from(Arc::new(config)),
        fingerprint,
    })
}

fn generate_self_signed(cert_path: &str, key_path: &str) -> anyhow::Result<()> {
    use rcgen::{CertificateParams, DistinguishedName, DnType};

    let mut params =
        CertificateParams::new(vec!["localhost".to_string(), "stash-server".to_string()])?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Stash Sync Server");
    params.distinguished_name = dn;

    let key_pair = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;

    if let Some(dir) = Path::new(cert_path).parent() {
        std::fs::create_dir_all(dir).ok();
    }
    std::fs::write(cert_path, cert.pem())?;
    std::fs::write(key_path, key_pair.serialize_pem())?;
    Ok(())
}

fn load_certs(path: &str) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening cert file {}", path))?;
    let mut reader = BufReader::new(file);
    let certs = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("parsing certs in {}", path))?;
    if certs.is_empty() {
        return Err(anyhow!("no certificates in {}", path));
    }
    Ok(certs)
}

fn load_key(path: &str) -> anyhow::Result<PrivateKeyDer<'static>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening key file {}", path))?;
    let mut reader = BufReader::new(file);
    rustls_pemfile::private_key(&mut reader)
        .with_context(|| format!("parsing key in {}", path))?
        .ok_or_else(|| anyhow!("no private key found in {}", path))
}

/// Uppercase colon-separated hex SHA-256 of a DER certificate — the value
/// clients pin. Matches the common "openssl x509 -fingerprint -sha256" format.
pub fn fingerprint_of(cert: &CertificateDer<'_>) -> String {
    let digest = Sha256::digest(cert.as_ref());
    digest
        .iter()
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(":")
}

// ── Web UI certificate with hot reload ──────────────────────────────────────────
// For the web app the browser must trust the certificate (a self-signed one can't be installed as
// a PWA), so it's a CA-issued cert — Let's Encrypt or `tailscale cert` — which is renewed every
// ~60–90 days. The resolver re-reads the files when they change, so a renewal takes effect without
// restarting the server.

use std::sync::{Mutex, RwLock};
use std::time::SystemTime;
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;

#[derive(Debug)]
pub struct ReloadingCert {
    cert_path: String,
    key_path: String,
    current: RwLock<Arc<CertifiedKey>>,
    /// Modification times of (cert, key) when last loaded.
    loaded_mtimes: Mutex<(Option<SystemTime>, Option<SystemTime>)>,
}

fn mtime(path: &str) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn certified_key(cert_path: &str, key_path: &str) -> anyhow::Result<CertifiedKey> {
    let certs = load_certs(cert_path)?;
    let key = load_key(key_path)?;
    let signing_key = aws_lc_rs::default_provider()
        .key_provider
        .load_private_key(key)
        .map_err(|e| anyhow!("unsupported private key in {key_path}: {e}"))?;
    Ok(CertifiedKey::new(certs, signing_key))
}

impl ReloadingCert {
    pub fn load(cert_path: &str, key_path: &str) -> anyhow::Result<Arc<Self>> {
        let mtimes = (mtime(cert_path), mtime(key_path));
        let ck = certified_key(cert_path, key_path)?;
        Ok(Arc::new(ReloadingCert {
            cert_path: cert_path.to_string(),
            key_path: key_path.to_string(),
            current: RwLock::new(Arc::new(ck)),
            loaded_mtimes: Mutex::new(mtimes),
        }))
    }

    /// Re-read the files if either changed since the last load. Ok(true) = swapped in a new cert.
    /// A half-written renewal (unparsable, or a key that doesn't match) keeps the old cert and is
    /// retried on the next call.
    pub fn reload_if_changed(&self) -> anyhow::Result<bool> {
        let now = (mtime(&self.cert_path), mtime(&self.key_path));
        let mut last = self.loaded_mtimes.lock().unwrap_or_else(|e| e.into_inner());
        if *last == now {
            return Ok(false);
        }
        let ck = certified_key(&self.cert_path, &self.key_path)?;
        ck.keys_match()
            .map_err(|e| anyhow!("certificate and key don't match: {e}"))?;
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(ck);
        *last = now;
        Ok(true)
    }

    /// Fingerprint of the certificate currently served.
    pub fn fingerprint(&self) -> String {
        let ck = self
            .current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        ck.cert.first().map(fingerprint_of).unwrap_or_default()
    }

    pub fn acceptor(self: &Arc<Self>) -> TlsAcceptor {
        let config = ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(Arc::clone(self) as Arc<dyn ResolvesServerCert>);
        TlsAcceptor::from(Arc::new(config))
    }
}

impl ResolvesServerCert for ReloadingCert {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(
            self.current
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        )
    }
}

// ── Mirror client TLS (connecting to a peer over wss://) ────────────────────────

use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{
    aws_lc_rs, verify_tls12_signature, verify_tls13_signature, CryptoProvider,
};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};

/// Verifier that pins a peer's self-signed certificate by SHA-256 fingerprint. Peer servers use a
/// self-signed cert (no CA), so we authenticate by the exact cert: if `pinned` is set the cert must
/// match it, otherwise we accept any cert (encrypt-only) but log its fingerprint so the admin can
/// pin it. Handshake signatures are still verified normally, so pinning genuinely prevents MITM.
#[derive(Debug)]
struct PinnedVerifier {
    pinned: Option<String>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: tokio_rustls::rustls::pki_types::UnixTime,
    ) -> Result<ServerCertVerified, tokio_rustls::rustls::Error> {
        let fp = fingerprint_of(end_entity);
        match &self.pinned {
            Some(pin) if !pin.eq_ignore_ascii_case(&fp) => {
                return Err(tokio_rustls::rustls::Error::General(format!(
                    "mirror peer certificate fingerprint mismatch: pinned {pin}, got {fp}"
                )));
            }
            Some(_) => {}
            None => tracing::warn!(
                "[mirror] peer TLS cert NOT pinned (encrypt-only); set mirror.fingerprint = \"{fp}\" to enforce"
            ),
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A tokio-tungstenite TLS connector for the mirror, pinning the peer cert by `fingerprint`
/// (None = encrypt-only, accept any cert).
pub fn mirror_connector(
    fingerprint: Option<String>,
) -> anyhow::Result<tokio_tungstenite::Connector> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedVerifier {
            pinned: fingerprint,
            provider,
        }))
        .with_no_client_auth();
    Ok(tokio_tungstenite::Connector::Rustls(Arc::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_cert_reloads_when_files_change() {
        let dir = std::env::temp_dir().join(format!("stash-webcert-{}", uuid::Uuid::new_v4()));
        let (c, k) = (
            dir.join("c.pem").to_string_lossy().to_string(),
            dir.join("k.pem").to_string_lossy().to_string(),
        );
        generate_self_signed(&c, &k).unwrap();
        let rc = ReloadingCert::load(&c, &k).unwrap();
        let first = rc.fingerprint();
        assert!(
            !rc.reload_if_changed().unwrap(),
            "unchanged files → no reload"
        );

        // A renewal: new cert + key written over the old files (mtime moves on).
        std::thread::sleep(std::time::Duration::from_millis(20));
        generate_self_signed(&c, &k).unwrap();
        let bump = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        for p in [&c, &k] {
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(bump)
                .unwrap();
        }
        assert!(rc.reload_if_changed().unwrap());
        assert_ne!(rc.fingerprint(), first, "new cert must be served");

        // A broken renewal keeps the current cert.
        let served = rc.fingerprint();
        std::fs::write(&c, "garbage").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&c)
            .unwrap()
            .set_modified(bump + std::time::Duration::from_secs(5))
            .unwrap();
        assert!(rc.reload_if_changed().is_err());
        assert_eq!(rc.fingerprint(), served);
        let _ = std::fs::remove_dir_all(&dir);
    }
    use tokio_rustls::rustls::pki_types::{ServerName, UnixTime};

    /// Generate a throwaway self-signed cert in a temp dir and return its leaf DER.
    fn test_leaf() -> CertificateDer<'static> {
        let dir = std::env::temp_dir().join(format!(
            "stash-tls-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        generate_self_signed(cert_path.to_str().unwrap(), key_path.to_str().unwrap()).unwrap();
        let certs = load_certs(cert_path.to_str().unwrap()).unwrap();
        let leaf = certs.into_iter().next().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        leaf
    }

    #[test]
    fn fingerprint_is_uppercase_colon_hex_of_32_bytes() {
        let fp = fingerprint_of(&test_leaf());
        let parts: Vec<&str> = fp.split(':').collect();
        assert_eq!(parts.len(), 32, "SHA-256 is 32 bytes: {fp}");
        for p in &parts {
            assert_eq!(p.len(), 2, "each byte is two hex digits: {p}");
            assert!(
                p.chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()),
                "fingerprint must be uppercase hex: {p}"
            );
        }
    }

    #[test]
    fn pinned_verifier_accepts_matching_rejects_mismatch_and_allows_none() {
        let leaf = test_leaf();
        let fp = fingerprint_of(&leaf);
        let provider = Arc::new(aws_lc_rs::default_provider());
        let name = ServerName::try_from("localhost").unwrap();
        let now = UnixTime::now();

        // Matching pin (compared case-insensitively) is accepted.
        let matching = PinnedVerifier {
            pinned: Some(fp.to_lowercase()),
            provider: Arc::clone(&provider),
        };
        assert!(matching
            .verify_server_cert(&leaf, &[], &name, &[], now)
            .is_ok());

        // A different pin is rejected (this is the MITM defense).
        let mismatch = PinnedVerifier {
            pinned: Some("00:11:22:33".to_string()),
            provider: Arc::clone(&provider),
        };
        assert!(mismatch
            .verify_server_cert(&leaf, &[], &name, &[], now)
            .is_err());

        // No pin = encrypt-only: any cert accepted (fingerprint just logged).
        let unpinned = PinnedVerifier {
            pinned: None,
            provider,
        };
        assert!(unpinned
            .verify_server_cert(&leaf, &[], &name, &[], now)
            .is_ok());
    }
}
