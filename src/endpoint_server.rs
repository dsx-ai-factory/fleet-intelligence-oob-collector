// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use super::{Shutdown, config};

pub(super) async fn run(
    path: String,
    server: endpoint_provider::Config,
    mut shutdown: Shutdown,
) -> Result<(), Box<dyn std::error::Error>> {
    if server.mode == endpoint_provider::ServerMode::None {
        shutdown.wait().await;
        return Ok(());
    }
    let selected = tokio::select! {
        biased;
        () = shutdown.wait() => return Ok(()),
        selected = config::load_provider_source_config(&path) => selected?,
    };
    let credentials_file = selected
        .settings
        .credentials_file()
        .map(std::path::Path::to_owned);
    let source = std::sync::Arc::new(ServerSource {
        path,
        credentials_file: credentials_file.clone(),
    });
    endpoint_provider::serve(source, credentials_file, server, async move {
        shutdown.wait().await;
        Ok(())
    })
    .await
    .map_err(|error| error as Box<dyn std::error::Error>)
}

// Enclosing TOML parsing stays in the collector. The provider only sees its own
// source interface; each refresh reloads endpoint definitions and placement.
struct ServerSource {
    path: String,
    credentials_file: Option<std::path::PathBuf>,
}

#[async_trait::async_trait]
impl endpoint_provider::EndpointSource for ServerSource {
    async fn discover(
        &self,
    ) -> Result<endpoint_provider::EndpointSnapshot, endpoint_provider::EndpointSourceError> {
        let selected = config::load_provider_source_config(&self.path)
            .await
            .map_err(|error| error.to_string())?;
        if selected.settings.credentials_file() != self.credentials_file.as_deref() {
            return Err("credential file path changed; restart the endpoint server".into());
        }
        let endpoints = selected
            .discover_for_health()
            .await
            .map_err(|error| error.to_string())?;
        Ok(endpoints.into())
    }
}

#[cfg(test)]
mod server_source_tests {
    use super::*;
    use endpoint_provider::EndpointSource;

    #[tokio::test]
    async fn reloads_endpoint_definitions_and_rejects_credential_path_changes() {
        let directory = std::env::temp_dir().join(format!(
            "ep-source-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("config.toml");
        let config = |ip: &str, credentials: &str| {
            format!(
                "[credentials]\nfile = '{credentials}'\n[[targets]]\nip = '{ip}'\nmac = '001122334455'\n"
            )
        };
        std::fs::write(&path, config("192.0.2.1", "credentials.json")).unwrap();
        let source = ServerSource {
            path: path.to_string_lossy().into_owned(),
            credentials_file: Some(directory.join("credentials.json")),
        };
        assert_eq!(
            source.discover().await.unwrap()[0].ip.to_string(),
            "192.0.2.1"
        );
        std::fs::write(&path, config("192.0.2.2", "credentials.json")).unwrap();
        assert_eq!(
            source.discover().await.unwrap()[0].ip.to_string(),
            "192.0.2.2"
        );
        std::fs::write(&path, config("192.0.2.2", "other.json")).unwrap();
        assert!(
            source
                .discover()
                .await
                .unwrap_err()
                .to_string()
                .contains("restart")
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}
