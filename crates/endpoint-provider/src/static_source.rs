// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Endpoint source backed by a parsed static endpoint listing.

use async_trait::async_trait;

use super::{Endpoint, EndpointSnapshot, EndpointSource, EndpointSourceError};

/// A single parsed static configuration snapshot. File reloads are owned by
/// the caller, so inventory and attestation share the same endpoint listing.
#[derive(Clone, Debug)]
pub struct StaticEndpointSource {
    endpoints: EndpointSnapshot,
}

impl StaticEndpointSource {
    pub fn new(endpoints: Vec<Endpoint>) -> Self {
        Self {
            endpoints: endpoints.into(),
        }
    }

    /// Borrow the configured definitions for synchronous configuration tools.
    pub fn endpoints(&self) -> &[Endpoint] {
        &self.endpoints
    }
}

#[async_trait]
impl EndpointSource for StaticEndpointSource {
    async fn discover(&self) -> Result<EndpointSnapshot, EndpointSourceError> {
        Ok(self.endpoints.clone())
    }
}
