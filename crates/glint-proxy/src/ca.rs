use dashmap::DashMap;
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
    IsCa, KeyPair, KeyUsagePurpose, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CaError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("certificate generation error: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("tls config error: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("pem parse error: {0}")]
    Pem(String),
}

/// Manages Glint's local Root CA (`~/.glint/ca.pem`) and dynamic leaf cert cache for MITM domains.
pub struct CertificateAuthority {
    ca_cert_pem: String,
    ca_cert: Certificate,
    ca_key: KeyPair,
    ca_cert_path: PathBuf,
    leaf_cache: DashMap<String, Arc<ServerConfig>>,
}

impl CertificateAuthority {
    /// Load an existing Root CA from `glint_dir` or generate & persist a fresh one.
    pub fn load_or_generate(glint_dir: &Path) -> Result<Self, CaError> {
        // Ensure ring crypto provider is installed for rustls 0.23
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();

        std::fs::create_dir_all(glint_dir)?;
        let cert_path = glint_dir.join("ca.pem");
        let key_path = glint_dir.join("ca-key.pem");

        if cert_path.exists() && key_path.exists() {
            let cert_pem = std::fs::read_to_string(&cert_path)?;
            let key_pem = std::fs::read_to_string(&key_path)?;
            if let Ok(ca_key) = KeyPair::from_pem(&key_pem) {
                if let Ok(params) = CertificateParams::from_ca_cert_pem(&cert_pem) {
                    if let Ok(ca_cert) = params.self_signed(&ca_key) {
                        return Ok(Self {
                            ca_cert_pem: cert_pem,
                            ca_cert,
                            ca_key,
                            ca_cert_path: cert_path,
                            leaf_cache: DashMap::new(),
                        });
                    }
                }
            }
        }

        // Generate a fresh 10-year local Root CA
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "Glint Local AI Debugger Root CA");
        dn.push(DnType::OrganizationName, "Glint Debugger");
        params.distinguished_name = dn;
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];

        let ca_key = KeyPair::generate()?;
        let ca_cert = params.self_signed(&ca_key)?;
        let ca_cert_pem = ca_cert.pem();
        let ca_key_pem = ca_key.serialize_pem();

        std::fs::write(&cert_path, &ca_cert_pem)?;
        std::fs::write(&key_path, &ca_key_pem)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
        }

        Ok(Self {
            ca_cert_pem,
            ca_cert,
            ca_key,
            ca_cert_path: cert_path,
            leaf_cache: DashMap::new(),
        })
    }

    pub fn ca_cert_path(&self) -> &Path {
        &self.ca_cert_path
    }

    pub fn ca_cert_pem(&self) -> &str {
        &self.ca_cert_pem
    }

    /// Generate one-click terminal environment variables for Python (`httpx`/`requests`) & Node.js (`fetch`/`undici`) (spec §3.1).
    pub fn terminal_env_snippet(&self, proxy_port: u16) -> String {
        let cert_path = self.ca_cert_path.display();
        format!(
            "export HTTPS_PROXY=\"http://127.0.0.1:{proxy_port}\"\n\
             export SSL_CERT_FILE=\"{cert_path}\"\n\
             export NODE_EXTRA_CA_CERTS=\"{cert_path}\""
        )
    }

    /// Generate Windows PowerShell environment variables snippet.
    pub fn powershell_env_snippet(&self, proxy_port: u16) -> String {
        let cert_path = self.ca_cert_path.display();
        format!(
            "$env:HTTPS_PROXY=\"http://127.0.0.1:{proxy_port}\"\n\
             $env:SSL_CERT_FILE=\"{cert_path}\"\n\
             $env:NODE_EXTRA_CA_CERTS=\"{cert_path}\""
        )
    }

    /// Dynamically sign (and cache) a leaf TLS ServerConfig for `host`.
    pub fn server_config_for_host(&self, host: &str) -> Result<Arc<ServerConfig>, CaError> {
        let clean_host = host
            .split(':')
            .next()
            .unwrap_or(host)
            .to_ascii_lowercase();
        if let Some(existing) = self.leaf_cache.get(&clean_host) {
            return Ok(Arc::clone(existing.value()));
        }

        let mut params = CertificateParams::new(vec![clean_host.clone()])?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, clean_host.clone());
        params.distinguished_name = dn;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
            params.subject_alt_names = vec![SanType::IpAddress(ip)];
        }

        let leaf_key = KeyPair::generate()?;
        let leaf_cert = params.signed_by(&leaf_key, &self.ca_cert, &self.ca_key)?;

        let leaf_pem = leaf_cert.pem();
        let leaf_key_pem = leaf_key.serialize_pem();

        let mut cert_chain: Vec<CertificateDer<'static>> =
            rustls_pemfile::certs(&mut BufReader::new(leaf_pem.as_bytes()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| CaError::Pem(e.to_string()))?;
        let ca_certs: Vec<CertificateDer<'static>> =
            rustls_pemfile::certs(&mut BufReader::new(self.ca_cert_pem.as_bytes()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| CaError::Pem(e.to_string()))?;
        cert_chain.extend(ca_certs);

        let key_der: PrivateKeyDer<'static> =
            rustls_pemfile::private_key(&mut BufReader::new(leaf_key_pem.as_bytes()))
                .map_err(|e| CaError::Pem(e.to_string()))?
                .ok_or_else(|| CaError::Pem("missing leaf private key".into()))?;

        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(cert_chain, key_der)?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

        let arc = Arc::new(cfg);
        self.leaf_cache.insert(clean_host, Arc::clone(&arc));
        Ok(arc)
    }
}

/// Default Glint home directory (`~/.glint`).
pub fn default_glint_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("GLINT_HOME") {
        return PathBuf::from(custom);
    }
    directories::BaseDirs::new()
        .map(|d| d.home_dir().join(".glint"))
        .unwrap_or_else(|| PathBuf::from(".glint"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ca_generation_and_dynamic_leaf_signing() {
        let tmp = std::env::temp_dir().join(format!("glint-ca-test-{}", uuid::Uuid::new_v4()));
        let ca = CertificateAuthority::load_or_generate(&tmp).unwrap();
        assert!(ca.ca_cert_path().exists());
        let cfg1 = ca.server_config_for_host("api.openai.com").unwrap();
        let cfg2 = ca.server_config_for_host("api.openai.com").unwrap();
        assert!(Arc::ptr_eq(&cfg1, &cfg2));
        let snippet = ca.terminal_env_snippet(9090);
        assert!(snippet.contains("HTTPS_PROXY=\"http://127.0.0.1:9090\""));
        assert!(snippet.contains("SSL_CERT_FILE"));
        assert!(snippet.contains("NODE_EXTRA_CA_CERTS"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
