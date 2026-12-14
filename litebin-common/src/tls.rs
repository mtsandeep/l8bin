use std::sync::Arc;

use rustls::crypto::CryptoProvider;

/// The crypto provider every litebin TLS config is built with.
// TODO: move to `aws_lc_rs`, rustls's default provider, which has the post-quantum key exchange
// `ring` lacks. A change of its own — it swaps the crypto under every TLS path.
#[allow(deprecated)] // litebin stays on `ring` until then
pub fn crypto_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Verifies a server's cert chain against the trusted CA but skips the hostname
/// check, which stands in for a fixed name. Agents are reached by IP and their
/// certs carry no IP SAN, so a client connects as `agent` and this verifier
/// checks the chain against that name.
#[derive(Debug)]
pub struct NoHostnameVerifier {
    root_store: rustls::RootCertStore,
}

impl NoHostnameVerifier {
    pub fn new(root_store: rustls::RootCertStore) -> Self {
        Self { root_store }
    }
}

impl rustls::client::danger::ServerCertVerifier for NoHostnameVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        use rustls::client::WebPkiServerVerifier;
        let verifier =
            WebPkiServerVerifier::builder_with_provider(Arc::new(self.root_store.clone()), Arc::new(crypto_provider()))
                .build()
                .map_err(|_| rustls::Error::General("failed to build verifier".into()))?;
        // Verify cert chain but pass a dummy server name to skip hostname check.
        // Agent certs must include SAN=DNS:agent for this to work.
        let dummy_name = rustls::pki_types::ServerName::try_from("agent")
            .map_err(|_| rustls::Error::General("invalid server name".into()))?;
        verifier.verify_server_cert(end_entity, intermediates, &dummy_name, _ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        use rustls::crypto::verify_tls12_signature;
        verify_tls12_signature(message, cert, dss, &crypto_provider().signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        use rustls::crypto::verify_tls13_signature;
        verify_tls13_signature(message, cert, dss, &crypto_provider().signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        crypto_provider().signature_verification_algorithms.supported_schemes()
    }
}
