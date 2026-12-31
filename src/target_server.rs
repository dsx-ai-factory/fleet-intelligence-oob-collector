// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use super::{RuntimeOptions, Shutdown};
use bmc_dispatch::{BmcCredentials, DispatchError, Dispatcher, FailureKind, RequestGate};
use bmc_inventory::config;
use target_provider::{Provider, SessionAuth, SessionClient, SessionError, SessionRequest};
use tokio::sync::Semaphore;

const MAX_CONCURRENT_LOGINS: usize = 32;

struct DispatchingSessionClient {
    client: reqwest::Client,
    gate: Arc<RequestGate>,
    logins: Arc<Semaphore>,
}

#[async_trait::async_trait]
impl SessionClient for DispatchingSessionClient {
    async fn send(&self, request: SessionRequest<'_>) -> Result<reqwest::Response, SessionError> {
        // Bound detached login workers, including time spent waiting for admission.
        let _permit = if matches!(request, SessionRequest::Create(..)) {
            Some(
                self.logins
                    .try_acquire()
                    .map_err(|_| SessionError::Unavailable)?,
            )
        } else {
            None
        };
        let account = match &request {
            SessionRequest::Create(_, account)
            | SessionRequest::Delete(_, SessionAuth::Basic(account)) => Some(*account),
            _ => None,
        };
        let operation = self.client.send(request);
        if let Some(account) = account {
            let credentials =
                BmcCredentials::new(account.username.clone(), account.password.clone());
            self.gate
                .execute_classified(&credentials, operation, |error| match error {
                    SessionError::Http(reqwest::StatusCode::UNAUTHORIZED) => {
                        FailureKind::CredentialsRejected
                    }
                    _ => FailureKind::Permanent,
                })
                .await
        } else {
            // An expired token says nothing about the BMC password.
            self.gate.execute(operation).await
        }
        .map_err(|error| match error {
            DispatchError::Transport(error) => error,
            _ => SessionError::Unavailable,
        })
    }
}

pub(super) struct TargetServer {
    pub(super) dispatcher: Arc<Dispatcher>,
    api: Option<(Arc<Provider>, PathBuf)>,
}

impl TargetServer {
    pub fn new(
        options: &RuntimeOptions,
        dispatcher: Arc<Dispatcher>,
    ) -> Result<Self, Box<dyn Error>> {
        let Some(socket) = &options.target_socket else {
            return Ok(Self {
                dispatcher,
                api: None,
            });
        };
        let client = Provider::client_builder()?
            .danger_accept_invalid_certs(options.inventory.insecure_tls)
            .build()?;
        let logins = Arc::new(Semaphore::new(MAX_CONCURRENT_LOGINS));
        let scheduler = dispatcher.clone();
        let provider = Provider::new(move |id| {
            Some(Arc::new(DispatchingSessionClient {
                client: client.clone(),
                gate: scheduler.session_gate(id)?,
                logins: logins.clone(),
            }))
        });
        Ok(Self {
            dispatcher,
            api: Some((provider, socket.clone())),
        })
    }

    pub async fn discover(&self, path: &str) -> Result<config::CollectorConfig, Box<dyn Error>> {
        let (settings, snapshot) = config::load_runtime_targets(path).await?;
        // Reset once before publication. A login during enrollment counts for this cycle.
        self.dispatcher
            .sync_endpoints(snapshot.targets().iter().map(|t| t.id().to_string()))?;
        self.dispatcher.clear_credential_rejections();
        if let Some((provider, _)) = &self.api {
            // A missing profile blocks that device's grants. Collection requires all profiles.
            provider.publish(&snapshot).await?;
        }
        settings.resolve(snapshot)
    }

    pub async fn serve(&self, mut shutdown: Shutdown) -> Result<(), Box<dyn Error>> {
        if let Some((provider, socket)) = &self.api {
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

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::{StatusCode, header::HeaderValue};
    use std::sync::atomic::Ordering;
    use target_provider::BasicAuthCredentials;

    #[tokio::test]
    async fn only_password_rejections_block_other_workflows() {
        let (port, attempts) = crate::tests::spawn_bmc_accepting_good_password(false).await;
        let url = reqwest::Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let dispatcher = Dispatcher::start(
            bmc_dispatch::DispatcherConfig {
                global_max_in_flight: 1,
                bmc_max_in_flight: 1,
                bmc_requests_per_second: 100,
                bmc_burst: 10,
                workflow_queue_capacity: 4,
            },
            ["bmc".into()],
        )
        .unwrap();
        let client = DispatchingSessionClient {
            gate: dispatcher.session_gate("bmc").unwrap(),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            logins: Arc::new(Semaphore::new(1)),
        };
        let account = BasicAuthCredentials {
            username: "user".into(),
            password: "fixture".into(),
        };
        let credentials = BmcCredentials::new(account.username.clone(), account.password.clone());
        let token = HeaderValue::from_static("expired");
        let login = || client.send(SessionRequest::Create(url.clone(), &account));
        let rejected = SessionError::Http(StatusCode::UNAUTHORIZED);
        let busy = client.logins.acquire().await.unwrap();
        assert_eq!(login().await.unwrap_err(), SessionError::Unavailable);
        assert_eq!(
            client
                .send(SessionRequest::Verify(url.clone(), &token))
                .await
                .unwrap_err(),
            rejected
        );
        assert!(!dispatcher.credentials_rejected("bmc"));
        drop(busy);
        assert_eq!(login().await.unwrap_err(), rejected);
        for gate in [
            dispatcher.inventory_gate("bmc"),
            dispatcher.attestation_gate("bmc"),
        ] {
            assert!(matches!(
                gate.unwrap()
                    .execute_classified(&credentials, async { Ok::<_, ()>(()) }, |_| {
                        FailureKind::Permanent
                    })
                    .await,
                Err(DispatchError::CredentialsRejected)
            ));
        }
        assert_eq!(
            client
                .send(SessionRequest::Delete(
                    url.clone(),
                    SessionAuth::Token(&token)
                ))
                .await
                .unwrap_err(),
            rejected
        );
        dispatcher.clear_credential_rejections();
        assert_eq!(
            client
                .send(SessionRequest::Delete(
                    url.clone(),
                    SessionAuth::Basic(&account)
                ))
                .await
                .unwrap_err(),
            rejected
        );
        assert_eq!(login().await.unwrap_err(), SessionError::Unavailable);
        dispatcher.clear_credential_rejections();
        let _ = dispatcher
            .inventory_gate("bmc")
            .unwrap()
            .execute_classified(&credentials, async { Err::<(), _>(()) }, |_| {
                FailureKind::CredentialsRejected
            })
            .await;
        assert_eq!(login().await.unwrap_err(), SessionError::Unavailable);
        let rotated = BasicAuthCredentials {
            password: "rotated".into(),
            username: account.username.clone(),
        };
        assert_eq!(
            client
                .send(SessionRequest::Create(url.clone(), &rotated))
                .await
                .unwrap_err(),
            rejected
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 5);
    }
}
