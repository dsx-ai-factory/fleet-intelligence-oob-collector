// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use target_provider::Provider;
use tokio::sync::Mutex;

use super::{RuntimeOptions, Shutdown, config};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// Collection and the socket consume the same discovery and credential snapshot.
/// Serialize reloads so a slow refresh cannot overwrite a newer collection cycle.
pub(super) struct Targets {
    path: String,
    server: Option<(PathBuf, Arc<Provider>)>,
    credentials_file: Option<PathBuf>,
    refresh: Mutex<()>,
}

impl Targets {
    pub async fn new(
        options: &RuntimeOptions,
    ) -> Result<(Self, config::CollectorConfig), Box<dyn Error>> {
        let snapshot = config::load_runtime_targets(&options.inventory.config).await?;
        let initial = snapshot.resolve()?;
        let server = if let Some(socket) = &options.target_socket {
            let client = reqwest::Client::builder()
                .https_only(true)
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .danger_accept_invalid_certs(options.inventory.insecure_tls)
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .build()?;
            let provider = Provider::new(client);
            provider
                .publish(&snapshot.targets, snapshot.credentials.as_ref())
                .await;
            Some((socket.clone(), provider))
        } else {
            None
        };
        Ok((
            Self {
                path: options.inventory.config.clone(),
                server,
                credentials_file: initial.credentials_file.clone(),
                refresh: Mutex::new(()),
            },
            initial,
        ))
    }

    async fn refresh(&self) -> Result<config::RuntimeTargets, Box<dyn Error>> {
        let _guard = self.refresh.lock().await;
        let snapshot = config::load_runtime_targets(&self.path).await?;
        if let Some((_, provider)) = &self.server {
            if self.credentials_file.as_deref() == snapshot.credentials_file() {
                provider
                    .publish(&snapshot.targets, snapshot.credentials.as_ref())
                    .await;
            } else {
                tracing::warn!("credential file path changed; restart the target server");
            }
        }
        Ok(snapshot)
    }

    pub async fn load(&self) -> Result<config::CollectorConfig, Box<dyn Error>> {
        self.refresh().await?.resolve()
    }

    pub async fn serve(&self, mut shutdown: Shutdown) -> Result<(), Box<dyn Error>> {
        let Some((socket, provider)) = &self.server else {
            shutdown.wait().await;
            return Ok(());
        };
        let stop = async {
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.wait() => break,
                    result = async {
                        tokio::time::sleep(REFRESH_INTERVAL).await;
                        self.refresh().await
                    } => if let Err(error) = result {
                        tracing::warn!(%error, "target refresh failed, retaining snapshot until expiry");
                    }
                }
            }
        };
        provider
            .clone()
            .serve(socket.clone(), stop)
            .await
            .map_err(|error| error as Box<dyn Error>)
    }
}
