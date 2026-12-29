//! TLS for the tokio-postgres driver. `prefer` and `require` encrypt without
//! checking the certificate, even with sslrootcert (as sqlx; libpq's `require`
//! would check it). `verify-ca` checks the chain against sslrootcert only, not
//! the host name (as libpq). `verify-full` checks the host name and the chain,
//! against the public roots and sslrootcert (as sqlx).

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{ring, verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{pem, pem::PemObject, CertificateDer, PrivateKeyDer, ServerName, UnixTime};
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

type ClientAuth = (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>);

fn client_auth(cert: Option<&str>, key: Option<&str>) -> Result<Option<ClientAuth>, String> {
    let (cert, key) = match (cert, key) {
        (None, None) => return Ok(None),
        (Some(cert), Some(key)) => (cert, key),
        (Some(_), None) => return Err("sslcert is given without sslkey: give both or neither".into()),
        (None, Some(_)) => return Err("sslkey is given without sslcert: give both or neither".into()),
    };
    let bad = |name: &str, e: pem::Error| match e {
        pem::Error::Io(e) => format!("{name}: {e}"),
        pem::Error::NoItemsFound => format!("{name}: no unencrypted PEM block of the expected kind"),
        _ => format!("{name}: not a valid PEM file"),
    };
    let certs = CertificateDer::pem_file_iter(cert)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .and_then(|c| if c.is_empty() { Err(pem::Error::NoItemsFound) } else { Ok(c) })
        .map_err(|e| bad("sslcert", e))?;
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| bad("sslkey", e))?;
    Ok(Some((certs, key)))
}

#[allow(deprecated)] // ring, as in the sqlx driver: aws-lc needs a C toolchain
pub fn connector(mode: Mode, root: Option<&str>, cert: Option<&str>, key: Option<&str>) -> Result<MakeRustlsConnect, String> {
    let provider = Arc::new(ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().map_err(|e| e.to_string())?;
    let chain = if matches!(mode, Mode::VerifyCa | Mode::VerifyFull) {
        Some(WebPkiServerVerifier::builder_with_provider(Arc::new(trusted(mode, root)?), provider.clone()).build().map_err(|e| e.to_string())?)
    } else {
        None
    };
    let verifier = Arc::new(Verifier { provider, chain, host: mode == Mode::VerifyFull });
    let builder = builder.dangerous().with_custom_certificate_verifier(verifier);
    let config = match client_auth(cert, key)? {
        Some((certs, key)) => builder.with_client_auth_cert(certs, key).map_err(|e| format!("sslcert and sslkey: {e}"))?,
        None => builder.with_no_client_auth(),
    };
    Ok(MakeRustlsConnect::new(config))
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

        assert!(connector(Mode::VerifyCa, None, None, None).err().unwrap().contains("needs sslrootcert"));
        assert!(connector(Mode::VerifyCa, Some("/missing.pem"), None, None).is_err());
        assert!(connector(Mode::VerifyFull, None, None, None).is_ok());
    }

    #[test]
    fn bad_client_certificates_name_the_parameter() {
        let file = |name: &str, text: &str| {
            let f = std::env::temp_dir().join(format!("rizome-{name}-{}.pem", std::process::id()));
            std::fs::write(&f, text).unwrap();
            f.to_str().unwrap().to_string()
        };
        let cert = file("client-cert", CA);
        let secret = file("client-secret", "-----BEGIN PRIVATE KEY-----\nSECRET!\n-----END PRIVATE KEY-----\n");
        let open = file("client-open", "-----BEGIN PRIVATE KEY-----\nSECRET\n");
        let junk = file("client-junk", "-----BEGIN PRIVATE KEY-----\nU0VDUkVU\n-----END PRIVATE KEY-----\n");
        let err = |c: Option<&str>, k: Option<&str>| connector(Mode::Require, None, c, k).err().unwrap();
        let c = Some(cert.as_str());

        assert!(err(c, None).contains("sslcert is given without sslkey"));
        assert!(err(None, c).contains("sslkey is given without sslcert"));
        assert!(err(Some("/missing.pem"), c).starts_with("sslcert: "));
        assert!(err(c, Some("/missing.pem")).starts_with("sslkey: "));
        assert!(err(Some(&junk), c).starts_with("sslcert: "));
        assert!(err(c, c).starts_with("sslkey: "));
        for key in [&secret, &open, &junk] {
            let e = err(c, Some(key));
            assert!(e.contains("sslkey") && !e.contains("SECRET") && !e.contains("U0VDUkVU"), "{e}");
        }
        for f in [cert, secret, open, junk] {
            std::fs::remove_file(f).unwrap();
        }
    }
}
