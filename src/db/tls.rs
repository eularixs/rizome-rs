//! TLS for the tokio-postgres driver. `prefer` and `require` encrypt without
//! checking the certificate, even with sslrootcert (as sqlx; libpq's `require`
//! would check it). `verify-ca` checks the chain against sslrootcert only, not
//! the host name (as libpq). `verify-full` checks the host name and the chain,
//! against the public roots and sslrootcert (as sqlx).

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{ring, verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use std::sync::Arc;
use tokio_postgres::config::SslMode;
use tokio_postgres_rustls::MakeRustlsConnect;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl Mode {
    pub fn parse(s: &str) -> Result<Mode, String> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "disable" | "allow" => Mode::Disable, // sqlx treats allow as disable too
            "prefer" => Mode::Prefer,
            "require" => Mode::Require,
            "verify-ca" => Mode::VerifyCa,
            "verify-full" => Mode::VerifyFull,
            _ => return Err(format!("unknown value {s:?} for `ssl_mode`")),
        })
    }

    pub fn driver(self) -> SslMode {
        match self {
            Mode::Disable => SslMode::Disable,
            Mode::Prefer => SslMode::Prefer,
            _ => SslMode::Require,
        }
    }
}

/// The CAs a verifying mode trusts; root is sslrootcert, a PEM file.
fn trusted(mode: Mode, root: Option<&str>) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    if mode == Mode::VerifyFull {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    } else if root.is_none() {
        // Without the host name, a public CA would vouch for any server.
        return Err("sslmode verify-ca needs sslrootcert; use verify-full to trust public CAs".into());
    }
    if let Some(path) = root {
        for cert in CertificateDer::pem_file_iter(path).map_err(|e| format!("sslrootcert {path}: {e}"))? {
            roots.add(cert.map_err(|e| format!("sslrootcert {path}: {e}"))?).map_err(|e| format!("sslrootcert {path}: {e}"))?;
        }
    }
    Ok(roots)
}

#[allow(deprecated)] // ring, as in the sqlx driver: aws-lc needs a C toolchain
pub fn connector(mode: Mode, root: Option<&str>) -> Result<MakeRustlsConnect, String> {
    let provider = Arc::new(ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().map_err(|e| e.to_string())?;
    let chain = if matches!(mode, Mode::VerifyCa | Mode::VerifyFull) {
        Some(WebPkiServerVerifier::builder_with_provider(Arc::new(trusted(mode, root)?), provider.clone()).build().map_err(|e| e.to_string())?)
    } else {
        None
    };
    let verifier = Arc::new(Verifier { provider, chain, host: mode == Mode::VerifyFull });
    Ok(MakeRustlsConnect::new(builder.dangerous().with_custom_certificate_verifier(verifier).with_no_client_auth()))
}

#[derive(Debug)]
struct Verifier {
    provider: Arc<CryptoProvider>,
    chain: Option<Arc<WebPkiServerVerifier>>, // None: accept any certificate
    host: bool,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(&self, cert: &CertificateDer<'_>, intermediates: &[CertificateDer<'_>], name: &ServerName<'_>, ocsp: &[u8], now: UnixTime)
        -> Result<ServerCertVerified, Error> {
        let Some(chain) = &self.chain else { return Ok(ServerCertVerified::assertion()) };
        match chain.verify_server_cert(cert, intermediates, name, ocsp, now) {
            Err(Error::InvalidCertificate(CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. })) if !self.host =>
                Ok(ServerCertVerified::assertion()),
            r => r,
        }
    }

    fn verify_tls12_signature(&self, msg: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(msg, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, msg: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(msg, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CA: &str = "-----BEGIN CERTIFICATE-----
MIIBaTCCAQ6gAwIBAgIUDyd+CKeDkux6k4VrV33OBe7yLEIwCgYIKoZIzj0EAwIw
GTEXMBUGA1UEAwwOcml6b21lLXRlc3QtY2EwIBcNMjYxMjI4MDYyMjAwWhgPMjEy
NjEyMDQwNjIyMDBaMBkxFzAVBgNVBAMMDnJpem9tZS10ZXN0LWNhMFkwEwYHKoZI
zj0CAQYIKoZIzj0DAQcDQgAE6g1ttW1jbGR4TG/KeXMQ4QsVN291J0KknnKGLCkN
m3Pqu4uVhhNOowD60wZ4iIF899jxopnamElxN7t4E40kMqMyMDAwHQYDVR0OBBYE
FH20ivMqpNE/7NufGM7luPTRqeVDMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0E
AwIDSQAwRgIhAI1yP43Go7MGWUEmkQS62/gjqaNUaYssWvIs24MYTcgnAiEA/n1K
7EXbmI1iOJENo5+3qBqvhLRaH3P2kO0II4yoc/w=
-----END CERTIFICATE-----
";

    #[test]
    fn verify_ca_trusts_only_sslrootcert() {
        let f = std::env::temp_dir().join(format!("rizome-ca-{}.pem", std::process::id()));
        std::fs::write(&f, CA).unwrap();
        let ca = f.to_str();
        assert_eq!(trusted(Mode::VerifyCa, ca).unwrap().len(), 1);
        assert_eq!(trusted(Mode::VerifyFull, ca).unwrap().len(), webpki_roots::TLS_SERVER_ROOTS.len() + 1);
        std::fs::remove_file(&f).unwrap();

        assert!(connector(Mode::VerifyCa, None).err().unwrap().contains("needs sslrootcert"));
        assert!(connector(Mode::VerifyCa, Some("/missing.pem")).is_err());
        assert!(connector(Mode::VerifyFull, None).is_ok());
    }
}
