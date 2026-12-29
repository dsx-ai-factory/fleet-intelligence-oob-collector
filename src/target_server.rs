// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;
use std::time::Duration;

use super::{Shutdown, config};

pub(super) async fn run(
    path: String,
    socket: Option<PathBuf>,
    insecure_tls: bool,
    mut shutdown: Shutdown,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(socket) = socket else {
        shutdown.wait().await;
        return Ok(());
    };
    let selected = tokio::select! {
        biased;
        () = shutdown.wait() => return Ok(()),
        selected = config::load_source_config(&path) => selected?,
    };
    let credentials_file = selected
        .settings
        .credentials_file()
        .map(std::path::Path::to_owned);
    let source = std::sync::Arc::new(ServerSource {
        path,
        credentials_file: credentials_file.clone(),
    });
    let client = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(insecure_tls)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()?;
    target_provider::serve(source, credentials_file, socket, client, shutdown.wait())
        .await
        .map_err(|error| error as Box<dyn std::error::Error>)
}

// Enclosing TOML parsing stays in the collector. The provider only sees its own
// source interface; each refresh reloads target definitions and placement.
struct ServerSource {
    path: String,
    credentials_file: Option<PathBuf>,
}

#[async_trait::async_trait]
impl target_provider::TargetSource for ServerSource {
    async fn discover(
        &self,
    ) -> Result<target_provider::TargetSnapshot, target_provider::TargetSourceError> {
        let selected = config::load_source_config(&self.path)
            .await
            .map_err(|error| error.to_string())?;
        if selected.settings.credentials_file() != self.credentials_file.as_deref() {
            return Err("credential file path changed; restart the target server".into());
        }
        let mut targets = selected
            .discover()
            .await
            .map_err(|error| error.to_string())?;
        for target in &mut targets {
            let mut labels = selected.settings.shared_labels().clone();
            labels.append(&mut target.labels);
            target.labels = labels;
        }
        Ok(targets.into())
    }
}

#[cfg(test)]
mod server_source_tests {
    use super::*;
    use target_provider::TargetSource;

    #[tokio::test]
    async fn disabled_server_waits_for_shutdown_without_loading_config() {
        let (sender, receiver) = tokio::sync::watch::channel(false);
        let server = run(String::new(), None, false, Shutdown(receiver));
        tokio::pin!(server);
        tokio::select! {
            biased;
            result = &mut server => panic!("disabled server returned early: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        sender.send_replace(true);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn reloads_target_definitions_and_rejects_credential_path_changes() {
        let directory = std::env::temp_dir().join(format!(
            "target-source-{}-{}",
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
            source.discover().await.unwrap()[0].bmc.ip.to_string(),
            "192.0.2.1"
        );
        std::fs::write(&path, config("192.0.2.2", "credentials.json")).unwrap();
        assert_eq!(
            source.discover().await.unwrap()[0].bmc.ip.to_string(),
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
