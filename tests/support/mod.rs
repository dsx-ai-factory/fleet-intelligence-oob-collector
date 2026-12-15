// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::net::{Ipv4Addr, SocketAddr};

use tokio::net::TcpSocket;

/// Reserve a loopback port that refuses connections for the life of the socket.
pub(crate) fn unavailable_bmc() -> TcpSocket {
    // Releasing an ephemeral port lets another test bind its server there.
    let socket = TcpSocket::new_v4().expect("open unavailable BMC socket");
    socket
        .bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .expect("reserve unavailable BMC port");
    socket
}
