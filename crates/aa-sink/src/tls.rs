//! Android Auto Head-Unit TLS 1.2 client (`rustls` + `ring`).
//!
//! In Android Auto (GAL), the Android phone is the TLS 1.2 *server* and the head unit is the
//! TLS 1.2 *client*. The phone verifies that the head unit's client certificate chains to the
//! Google Automotive Link root CA. Certificates are never embedded in this binary; they are loaded
//! at runtime from `/data/aa/{headunit.crt,headunit.key}` (or provisioned via Web UI / helper).

use crate::frame::RecordCipher;
use anyhow::{anyhow, Context, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::ResolvesClientCert;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Default directories searched in order for `headunit.crt` and `headunit.key`.
pub const DEFAULT_CERT_DIRS: &[&str] = &[
    "/data/aa",
    "/boot/CP2AA-AA",
    "/etc/cp2aa/aa",
    "/etc/openauto",
];

pub struct AaIdentity {
    pub certs: Vec<CertificateDer<'static>>,
    pub key: PrivateKeyDer<'static>,
    pub source: PathBuf,
}

impl AaIdentity {
    pub fn from_dir(dir: &Path) -> Result<Self> {
        let crt_path = dir.join("headunit.crt");
        let key_path = dir.join("headunit.key");
        let crt_pem =
            std::fs::read(&crt_path).with_context(|| format!("reading {}", crt_path.display()))?;
        let key_pem =
            std::fs::read(&key_path).with_context(|| format!("reading {}", key_path.display()))?;
        Self::from_pem_bytes(&crt_pem, &key_pem, dir.to_path_buf())
    }

    pub fn from_pem_bytes(crt_pem: &[u8], key_pem: &[u8], source: PathBuf) -> Result<Self> {
        let certs = CertificateDer::pem_slice_iter(crt_pem)
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("parsing headunit.crt PEM")?;
        if certs.is_empty() {
            return Err(anyhow!("headunit.crt contains no PEM certificate"));
        }
        let key = PrivateKeyDer::from_pem_slice(key_pem).context("parsing headunit.key PEM")?;
        let id = Self { certs, key, source };
        // Verify immediately that rustls/ring accepts the private key.
        let _ = AaTlsClient::new(&id)?;
        Ok(id)
    }

    pub fn discover(extra_dir: Option<&Path>) -> Result<Self> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(d) = extra_dir {
            dirs.push(d.to_path_buf());
        }
        for d in DEFAULT_CERT_DIRS {
            let p = PathBuf::from(d);
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
        let mut errs = Vec::new();
        for dir in &dirs {
            match Self::from_dir(dir) {
                Ok(id) => return Ok(id),
                Err(e) => errs.push(format!("{}: {e:#}", dir.display())),
            }
        }
        Err(anyhow!(
            "missing headunit.crt + headunit.key ({})",
            errs.join("; ")
        ))
    }

    /// Atomically install `headunit.crt` and `headunit.key` into `target_dir` (e.g. `/data/aa`)
    /// after validating that they form a working TLS 1.2 client identity.
    pub fn install_pem(target_dir: &Path, crt_pem: &[u8], key_pem: &[u8]) -> Result<Self> {
        let id = Self::from_pem_bytes(crt_pem, key_pem, target_dir.to_path_buf())?;
        std::fs::create_dir_all(target_dir)
            .with_context(|| format!("creating {}", target_dir.display()))?;
        write_atomic(&target_dir.join("headunit.crt"), crt_pem, 0o644)?;
        write_atomic(&target_dir.join("headunit.key"), key_pem, 0o600)?;
        Ok(id)
    }
}

fn write_atomic(path: &Path, data: &[u8], _mode: u32) -> Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f =
            std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(std::fs::Permissions::from_mode(_mode));
        }
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("renaming {}", path.display()))?;
    Ok(())
}

/// Abstract TLS 1.2 engine so `AaSession` can be unit-tested deterministically without sockets.
pub trait TlsEngine: RecordCipher + Send {
    fn client_hello(&mut self) -> Result<Vec<u8>>;
    fn feed_handshake(&mut self, incoming: &[u8]) -> Result<Vec<u8>>;
    fn is_handshaking(&self) -> bool;
}

pub struct AaTlsClient {
    conn: ClientConnection,
}

impl AaTlsClient {
    pub fn new(id: &AaIdentity) -> Result<Self> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        // Load key directly via ring's key_provider rather than `with_client_auth_cert`, because
        // `webpki` rejects X.509 v1 client certificates (`UnsupportedCertVersion`), whereas the
        // phone's BoringSSL server validates X.509 v1 client certificates natively.
        let signing_key = provider
            .key_provider
            .load_private_key(id.key.clone_key())
            .map_err(|e| anyhow!("invalid headunit private key: {e}"))?;
        let certified = Arc::new(CertifiedKey::new(id.certs.clone(), signing_key));
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS12])
            .map_err(|e| anyhow!("TLS 1.2 config: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptPhoneServerCert))
            .with_client_cert_resolver(Arc::new(FixedClientCert(certified)));
        let server_name = ServerName::try_from("android.auto")
            .expect("valid static DNS name")
            .to_owned();
        Ok(Self {
            conn: ClientConnection::new(Arc::new(cfg), server_name)?,
        })
    }

    fn flush_tls_out(&mut self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        while self.conn.wants_write() {
            self.conn.write_tls(&mut out)?;
        }
        Ok(out)
    }

    fn feed_tls_in(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let n = self.conn.read_tls(&mut data)?;
            if n == 0 {
                break;
            }
            self.conn
                .process_new_packets()
                .map_err(|e| anyhow!("AA TLS error: {e}"))?;
        }
        Ok(())
    }
}

impl RecordCipher for AaTlsClient {
    fn encrypt_record(&mut self, plaintext: &[u8]) -> Result<Vec<u8>> {
        self.conn.writer().write_all(plaintext)?;
        self.flush_tls_out()
    }

    fn decrypt_record(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        self.feed_tls_in(ciphertext)?;
        let mut out = Vec::new();
        let mut tmp = [0u8; 16 * 1024];
        loop {
            match self.conn.reader().read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(out)
    }
}

impl TlsEngine for AaTlsClient {
    fn client_hello(&mut self) -> Result<Vec<u8>> {
        self.flush_tls_out()
    }

    fn feed_handshake(&mut self, incoming: &[u8]) -> Result<Vec<u8>> {
        self.feed_tls_in(incoming)?;
        self.flush_tls_out()
    }

    fn is_handshaking(&self) -> bool {
        self.conn.is_handshaking()
    }
}

#[derive(Debug)]
struct FixedClientCert(Arc<CertifiedKey>);

impl ResolvesClientCert for FixedClientCert {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        _sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct AcceptPhoneServerCert;

impl ServerCertVerifier for AcceptPhoneServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::{DistinguishedName, ServerConfig, ServerConnection};

    #[derive(Debug)]
    struct VerifyClientSig;
    impl ClientCertVerifier for VerifyClientSig {
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }
        fn verify_client_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _now: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            Ok(ClientCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(
                message,
                cert,
                dss,
                &rustls::crypto::ring::default_provider().signature_verification_algorithms,
            )
        }
        fn verify_tls13_signature(
            &self,
            _m: &[u8],
            _c: &CertificateDer<'_>,
            _d: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Err(rustls::Error::General("unexpected TLS 1.3".into()))
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    #[test]
    fn tls12_client_auth_handshake_and_record_roundtrip() {
        let hu_ck = rcgen::generate_simple_self_signed(vec!["headunit".into()]).unwrap();
        let id = AaIdentity::from_pem_bytes(
            hu_ck.cert.pem().as_bytes(),
            hu_ck.key_pair.serialize_pem().as_bytes(),
            PathBuf::from("<mem>"),
        )
        .unwrap();
        let mut client = AaTlsClient::new(&id).unwrap();

        let srv_ck = rcgen::generate_simple_self_signed(vec!["phone".into()]).unwrap();
        let srv_cfg =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS12])
                .unwrap()
                .with_client_cert_verifier(Arc::new(VerifyClientSig))
                .with_single_cert(
                    vec![srv_ck.cert.der().clone()],
                    PrivateKeyDer::try_from(srv_ck.key_pair.serialize_der()).unwrap(),
                )
                .unwrap();
        let mut server = ServerConnection::new(Arc::new(srv_cfg)).unwrap();

        let mut c2s = client.client_hello().unwrap();
        for _ in 0..8 {
            let mut slice = c2s.as_slice();
            while !slice.is_empty() {
                server.read_tls(&mut slice).unwrap();
                server.process_new_packets().unwrap();
            }
            let mut s2c = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut s2c).unwrap();
            }
            c2s = client.feed_handshake(&s2c).unwrap();
            if !client.is_handshaking() && !server.is_handshaking() && c2s.is_empty() {
                break;
            }
        }
        assert!(!client.is_handshaking() && !server.is_handshaking());

        let ct = client.encrypt_record(b"gal-record").unwrap();
        let mut s = ct.as_slice();
        server.read_tls(&mut s).unwrap();
        server.process_new_packets().unwrap();
        let mut plain = [0u8; 32];
        let n = server.reader().read(&mut plain).unwrap();
        assert_eq!(&plain[..n], b"gal-record");
    }
}
