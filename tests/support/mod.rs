// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::net::Ipv4Addr;

use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub(crate) struct UnavailableBmc {
    port: u16,
    server: JoinHandle<()>,
}

impl UnavailableBmc {
    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for UnavailableBmc {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Keep the port reserved and close each connection before TLS negotiation.
pub(crate) async fn unavailable_bmc() -> UnavailableBmc {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("listen on unavailable BMC port");
    let port = listener
        .local_addr()
        .expect("unavailable BMC address")
        .port();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    UnavailableBmc { port, server }
}
