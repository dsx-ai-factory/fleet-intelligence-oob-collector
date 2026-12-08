// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use rustls::pki_types::CertificateDer;

/// Server TLS material, loaded once at startup. Restart after rotation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsConfig {
    /// PEM server certificate chain, with a SAN matching the client's URL.
    pub cert: PathBuf,
    /// PEM private key matching the server certificate.
    pub key: PathBuf,
    /// PEM client CA bundle. When supplied, every client must authenticate.
    pub client_ca: Option<PathBuf>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

async fn certificates(path: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    let bytes = tokio::fs::read(path).await?;
    let certificates =
        rustls_pemfile::certs(&mut Cursor::new(bytes)).collect::<io::Result<Vec<_>>>()?;
    if certificates.is_empty() {
        return Err(invalid("TLS certificate file contains no certificates"));
    }
    Ok(certificates)
}

impl TlsConfig {
    pub(crate) async fn load(&self) -> io::Result<RustlsConfig> {
        let chain = certificates(&self.cert).await?;
        let key = tokio::fs::read(&self.key).await?;
        let key = rustls_pemfile::private_key(&mut Cursor::new(key))?
            .ok_or_else(|| invalid("TLS key file contains no private key"))?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|_| invalid("invalid TLS protocol configuration"))?;
        let builder = if let Some(path) = &self.client_ca {
            let mut roots = rustls::RootCertStore::empty();
            for certificate in certificates(path).await? {
                roots
                    .add(certificate)
                    .map_err(|_| invalid("invalid client CA"))?;
            }
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots),
                provider,
            )
            .build()
            .map_err(|_| invalid("invalid client CA verifier"))?;
            builder.with_client_cert_verifier(verifier)
        } else {
            builder.with_no_client_auth()
        };
        let mut config = builder
            .with_single_cert(chain, key)
            .map_err(|_| invalid("invalid server certificate or mismatched private key"))?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(RustlsConfig::from_config(Arc::new(config)))
    }
}

pub(crate) type ServerFuture = std::pin::Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

pub(crate) async fn serve_tcp(
    listener: std::net::TcpListener,
    tls: Option<RustlsConfig>,
    router: Router,
    mut stopped: tokio::sync::watch::Receiver<bool>,
) -> io::Result<()> {
    let handle = axum_server::Handle::new();
    let server: ServerFuture = match tls {
        Some(tls) => Box::pin(
            axum_server::from_tcp_rustls(listener, tls)?
                .handle(handle.clone())
                .serve(router.into_make_service()),
        ),
        None => Box::pin(
            axum_server::from_tcp(listener)?
                .handle(handle.clone())
                .serve(router.into_make_service()),
        ),
    };
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => result,
        _ = stopped.changed() => {
            handle.graceful_shutdown(Some(Duration::from_secs(10)));
            server.await
        }
    }
}
