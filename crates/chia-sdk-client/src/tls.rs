use std::{
    fs,
    io::{self, Write},
};

use chia_ssl::ChiaCertificate;

#[cfg(any(feature = "native-tls", feature = "rustls"))]
use tokio_tungstenite::Connector;

use crate::ClientError;

/// Loads an existing PEM pair without validating it, or generates one if both files are missing.
///
/// Returns an error for incomplete pairs and other read failures. New files are created
/// exclusively, with mode 0600 on Unix (subject to umask). If creation fails, the function
/// attempts to remove files it created. Use a trusted directory and serialize initial setup.
///
/// The certificate is used to build a [`Connector`](tokio_tungstenite::Connector) with
/// `create_native_tls_connector` or `create_rustls_connector`.
///
/// # Example
///
/// ```
/// use chia_sdk_client::load_ssl_cert;
///
/// let dir = std::env::temp_dir().join(format!("chia-sdk-client-doctest-{}", std::process::id()));
/// std::fs::create_dir_all(&dir)?;
/// let cert_path = dir.join("wallet.crt");
/// let key_path = dir.join("wallet.key");
/// let (cert_path, key_path) = (cert_path.to_str().unwrap(), key_path.to_str().unwrap());
///
/// // The first call generates a certificate, and later calls load the same one.
/// let generated = load_ssl_cert(cert_path, key_path)?;
/// let loaded = load_ssl_cert(cert_path, key_path)?;
/// assert_eq!(generated.cert_pem, loaded.cert_pem);
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn load_ssl_cert(cert_path: &str, key_path: &str) -> Result<ChiaCertificate, ClientError> {
    match (fs::read_to_string(cert_path), fs::read_to_string(key_path)) {
        (Ok(cert_pem), Ok(key_pem)) => Ok(ChiaCertificate { cert_pem, key_pem }),
        (Err(cert), Err(key))
            if cert.kind() == io::ErrorKind::NotFound && key.kind() == io::ErrorKind::NotFound =>
        {
            let pair = ChiaCertificate::generate()?;
            write_new(key_path, &pair.key_pem)?;
            if let Err(error) = write_new(cert_path, &pair.cert_pem) {
                fs::remove_file(key_path).ok();
                return Err(error.into());
            }
            Ok(pair)
        }
        (Err(error), _) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        (_, Err(error)) | (Err(error), _) => Err(error.into()),
    }
}

fn write_new(path: &str, pem: &str) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);

    let mut file = options.open(path)?;
    if let Err(error) = file.write_all(pem.as_bytes()) {
        drop(file);
        fs::remove_file(path).ok();
        return Err(error);
    }
    Ok(())
}

/// Creates a `native-tls` [`Connector`] that authenticates with the given client certificate.
///
/// The peer's certificate isn't verified, since full nodes use self-signed certificates.
///
/// # Example
///
/// ```
/// use chia_sdk_client::create_native_tls_connector;
/// use chia_ssl::ChiaCertificate;
///
/// let cert = ChiaCertificate::generate()?;
/// let connector = create_native_tls_connector(&cert)?;
/// # let _ = connector;
/// # Ok::<(), chia_sdk_client::ClientError>(())
/// ```
#[cfg(feature = "native-tls")]
pub fn create_native_tls_connector(cert: &ChiaCertificate) -> Result<Connector, ClientError> {
    use native_tls::{Identity, TlsConnector};

    let identity = Identity::from_pkcs8(cert.cert_pem.as_bytes(), cert.key_pem.as_bytes())?;
    let tls_connector = TlsConnector::builder()
        .identity(identity)
        .danger_accept_invalid_certs(true)
        .build()?;

    Ok(Connector::NativeTls(tls_connector))
}

/// Creates a `rustls` [`Connector`] that authenticates with the given client certificate.
///
/// The peer's certificate chain isn't verified, since full nodes use self-signed
/// certificates, but the handshake signatures are still checked.
///
/// # Example
///
/// ```
/// use chia_sdk_client::create_rustls_connector;
/// use chia_ssl::ChiaCertificate;
///
/// let cert = ChiaCertificate::generate()?;
/// let connector = create_rustls_connector(&cert)?;
/// # let _ = connector;
/// # Ok::<(), chia_sdk_client::ClientError>(())
/// ```
#[cfg(feature = "rustls")]
pub fn create_rustls_connector(cert: &ChiaCertificate) -> Result<Connector, ClientError> {
    use std::sync::Arc;

    use chia_ssl::CHIA_CA_CRT;
    use rustls::{
        ClientConfig, DigitallySignedStruct, RootCertStore,
        client::danger::HandshakeSignatureValid,
        crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
        pki_types::{
            CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime, pem::PemObject,
        },
    };

    #[derive(Debug)]
    struct NoCertificateVerification(CryptoProvider);

    impl rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp: &[u8],
            _now: UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls12_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls13_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    let mut root_cert_store = RootCertStore::empty();

    let ca: Vec<CertificateDer<'_>> =
        CertificateDer::pem_slice_iter(CHIA_CA_CRT.as_bytes()).collect::<Result<_, _>>()?;

    root_cert_store.add(ca.into_iter().next().ok_or(ClientError::MissingCa)?)?;

    let cert_chain: Vec<CertificateDer<'_>> =
        CertificateDer::pem_slice_iter(cert.cert_pem.as_bytes()).collect::<Result<_, _>>()?;

    let key = PrivatePkcs8KeyDer::pem_slice_iter(cert.key_pem.as_bytes())
        .next()
        .ok_or(ClientError::MissingPkcs8Key)??;

    let mut config = ClientConfig::builder()
        .with_root_certificates(root_cert_store)
        .with_client_auth_cert(cert_chain, PrivateKeyDer::Pkcs8(key))?;

    config
        .dangerous()
        .set_certificate_verifier(Arc::new(NoCertificateVerification(
            rustls::crypto::aws_lc_rs::default_provider(),
        )));

    Ok(Connector::Rustls(Arc::new(config)))
}

#[cfg(all(test, any(feature = "native-tls", feature = "rustls")))]
mod tests {
    use super::*;

    #[cfg(feature = "rustls")]
    #[test]
    fn test_create_rustls_connector() -> Result<(), ClientError> {
        let cert = ChiaCertificate::generate()?;
        create_rustls_connector(&cert)?;
        Ok(())
    }

    #[cfg(feature = "native-tls")]
    #[test]
    fn test_create_native_tls_connector() -> Result<(), ClientError> {
        let cert = ChiaCertificate::generate()?;
        create_native_tls_connector(&cert)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificate_pair_creation_and_recovery() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("chia-sdk-pair-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let cert = dir.join("wallet.crt");
        let key = dir.join("wallet.key");
        let cert = cert.to_str().unwrap();
        let key = key.to_str().unwrap();

        let missing = dir.join("missing/wallet.crt");
        assert!(load_ssl_cert(missing.to_str().unwrap(), key).is_err());
        assert!(!std::path::Path::new(key).try_exists()?);

        fs::write(cert, "existing")?;
        assert!(load_ssl_cert(cert, key).is_err());
        assert_eq!(fs::read_to_string(cert)?, "existing");
        fs::remove_file(cert)?;
        fs::write(key, "private")?;
        assert!(load_ssl_cert(cert, key).is_err());
        assert_eq!(fs::read_to_string(key)?, "private");
        fs::write(cert, [0xff])?;
        assert!(
            matches!(load_ssl_cert(cert, key), Err(ClientError::Io(err)) if err.kind() == io::ErrorKind::InvalidData)
        );
        assert_eq!(fs::read(cert)?, [0xff]);
        fs::remove_file(key)?;
        fs::remove_file(cert)?;

        let created = load_ssl_cert(cert, key)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(key)?.permissions().mode() & 0o777, 0o600);
        }
        let loaded = load_ssl_cert(cert, key)?;
        assert_eq!(created.key_pem, loaded.key_pem);
        assert_eq!(created.cert_pem, loaded.cert_pem);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
