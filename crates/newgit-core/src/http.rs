//! Where every outbound HTTP agent newgit makes starts, so every TLS session
//! uses the same cryptography.
//!
//! The provider is aws-lc-rs, not ring: ring's key exchange is classical
//! ECDHE only, and anything recorded today (tokens, tracker data, the SSH
//! keys tracker encryption trusts) could be read once ECDH falls to a quantum
//! computer. aws-lc-rs offers the hybrid X25519MLKEM768 first and falls back
//! to X25519 for a server that does not speak it (#523).
//!
//! ureq is built without a provider of its own, so an agent that does not
//! start here has none, and its first `https://` request panics rather than
//! quietly negotiating with something else.

use std::sync::{Arc, OnceLock};

use rustls::CipherSuite;
use rustls::crypto::CryptoProvider;
use ureq::config::ConfigBuilder;
use ureq::tls::{TlsConfig, TlsConfigBuilder};
use ureq::typestate::AgentScope;

/// An agent with newgit's TLS and ureq's defaults otherwise.
pub fn agent() -> ureq::Agent {
    config().build().into()
}

/// The builder for an agent that needs its own timeouts or error handling.
/// Replacing its `tls_config` drops the provider; start that from [`tls`].
pub fn config() -> ConfigBuilder<AgentScope> {
    ureq::Agent::config_builder().tls_config(tls().build())
}

/// The TLS settings for an agent that also needs its own root certificates.
pub fn tls() -> TlsConfigBuilder {
    TlsConfig::builder().unversioned_rustls_crypto_provider(provider())
}

/// aws-lc-rs's defaults, less TLS 1.3's AES-128 suite: Grover's search
/// halves a symmetric key's strength, and AES-256 and ChaCha20 keep 128 bits
/// against it. TLS 1.2 is left alone; it has no post-quantum key exchange,
/// so its cipher strength buys nothing against a recorded session.
///
/// One instance for the process: ureq pools connections by provider, so a
/// fresh one per agent would never share a connection.
pub fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            let mut provider = rustls::crypto::aws_lc_rs::default_provider();
            provider
                .cipher_suites
                .retain(|suite| suite.suite() != CipherSuite::TLS13_AES_128_GCM_SHA256);
            Arc::new(provider)
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;

    #[test]
    fn hybrid_post_quantum_key_exchange_is_offered_first() {
        let groups: Vec<NamedGroup> = provider().kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(groups.first(), Some(&NamedGroup::X25519MLKEM768));
        assert!(groups.contains(&NamedGroup::X25519), "{groups:?}");
    }

    #[test]
    fn tls13_suites_are_256_bit() {
        let tls13: Vec<CipherSuite> = provider()
            .cipher_suites
            .iter()
            .filter(|suite| suite.tls13().is_some())
            .map(|suite| suite.suite())
            .collect();
        assert_eq!(
            tls13,
            [
                CipherSuite::TLS13_AES_256_GCM_SHA384,
                CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            ]
        );
    }
}
