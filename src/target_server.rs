// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::{RuntimeOptions, Shutdown};
use target_provider::Provider;

pub(super) struct TargetServer {
    socket: PathBuf,
    pub provider: Arc<Provider>,
}

impl TargetServer {
    pub fn new(options: &RuntimeOptions) -> Result<Option<Self>, reqwest::Error> {
        let Some(socket) = &options.target_socket else {
            return Ok(None);
        };
        let client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(options.inventory.insecure_tls)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Some(Self {
            socket: socket.clone(),
            provider: Provider::new(client),
        }))
    }
}

pub(super) async fn serve(
    server: Option<&TargetServer>,
    mut shutdown: Shutdown,
) -> Result<(), Box<dyn Error>> {
    let Some(server) = server else {
        shutdown.wait().await;
        return Ok(());
    };
    server
        .provider
        .clone()
        .serve(server.socket.clone(), shutdown.wait())
        .await
        .map_err(|error| error as Box<dyn Error>)
}
