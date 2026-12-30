//! The single place that builds TLS configuration.

use std::sync::{Arc, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

use crate::{CellsError, Result, ServerUrl};

#[derive(Debug, Clone, Default)]
pub struct TlsTrust {
    /// SHA-256 of the one certificate the user accepted for this account.
    pub pinned_sha256: Option<[u8; 32]>,
}

// `ring` is deprecated in favour of aws-lc for its post-quantum key exchange. aws-lc needs cmake
// to build, which we do not require from contributors.
#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn tls_error(e: rustls::Error) -> CellsError {
    CellsError::server("tls", e.to_string())
}

/// Verifies against the pinned certificate, or records what the server presents.
#[derive(Debug)]
struct FingerprintVerifier {
    provider: Arc<CryptoProvider>,
    pinned: Option<[u8; 32]>,
    seen: Mutex<Option<[u8; 32]>>,
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if let Ok(mut seen) = self.seen.lock() {
            *seen = Some(actual);
        }
        match self.pinned {
            Some(expected) if expected != actual => Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            )),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    // The signature checks prove that the peer owns the certificate. They must stay real.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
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
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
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

/// Builds the TLS configuration shared by REST, sign-in, S3 and gRPC. No ALPN is set.
pub(crate) fn client_config(trust: &TlsTrust) -> Result<ClientConfig> {
    let provider = provider();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(tls_error)?;
    let verifier: Arc<dyn ServerCertVerifier> = match trust.pinned_sha256 {
        Some(pin) => Arc::new(FingerprintVerifier {
            provider,
            pinned: Some(pin),
            seen: Mutex::new(None),
        }),
        None => Arc::new(rustls_platform_verifier::Verifier::new(provider).map_err(tls_error)?),
    };
    Ok(builder
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

/// Reads the fingerprint of the server certificate without sending any request.
pub async fn probe_certificate(url: &ServerUrl) -> Result<[u8; 32]> {
    let provider = provider();
    let verifier = Arc::new(FingerprintVerifier {
        provider: provider.clone(),
        pinned: None,
        seen: Mutex::new(None),
    });
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(tls_error)?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();

    let host = url
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let name = ServerName::try_from(host.clone())
        .map_err(|_| CellsError::server("tls", "invalid host"))?;
    let handshake = async {
        let tcp = tokio::net::TcpStream::connect((host.as_str(), url.port())).await?;
        tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), handshake)
        .await
        .map_err(|_| CellsError::Offline("timeout".into()))?;
    let seen = verifier.seen.lock().ok().and_then(|s| *s);
    match (seen, result) {
        (Some(fingerprint), _) => Ok(fingerprint),
        (None, Err(e)) => Err(CellsError::Offline(e.to_string())),
        (None, Ok(_)) => Err(CellsError::server("tls", "no certificate received")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_accepts_only_the_pinned_certificate() {
        let cert = CertificateDer::from(vec![1, 2, 3]);
        let pin: [u8; 32] = Sha256::digest(cert.as_ref()).into();
        let verifier = FingerprintVerifier {
            provider: provider(),
            pinned: Some(pin),
            seen: Mutex::new(None),
        };
        let name = ServerName::try_from("x").unwrap();
        let check = |c: &CertificateDer<'_>| {
            verifier.verify_server_cert(c, &[], &name, &[], UnixTime::now())
        };
        assert!(check(&cert).is_ok());
        assert!(check(&CertificateDer::from(vec![9])).is_err());
    }
}
