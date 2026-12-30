// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use super::{RuntimeOptions, Shutdown};
use bmc_inventory::config;
use target_provider::Provider;

pub(super) struct TargetServer(Option<(Arc<Provider>, PathBuf)>);

impl TargetServer {
    pub fn new(options: &RuntimeOptions) -> Result<Self, Box<dyn Error>> {
        let Some(socket) = &options.target_socket else {
            return Ok(Self(None));
        };
        let client = Provider::client_builder()?
            .danger_accept_invalid_certs(options.inventory.insecure_tls)
            .build()?;
        Ok(Self(Some((Provider::new(client), socket.clone()))))
    }

    pub async fn discover(&self, path: &str) -> Result<config::CollectorConfig, Box<dyn Error>> {
        let snapshot = config::load_runtime_targets(path).await?;
        if let Some((provider, _)) = &self.0 {
            // A missing profile blocks that device's grants. Collection requires all profiles.
            provider
                .publish(&snapshot.targets, snapshot.credentials.as_ref())
                .await;
        }
        snapshot.resolve()
    }

    pub async fn serve(&self, mut shutdown: Shutdown) -> Result<(), Box<dyn Error>> {
        if let Some((provider, socket)) = &self.0 {
            if !shutdown.is_requested() {
                provider
                    .clone()
                    .serve(socket.clone(), shutdown.wait())
                    .await
                    .map_err(|error| error as Box<dyn Error>)?;
            }
        } else {
            shutdown.wait().await;
        }
        Ok(())
    }
}
