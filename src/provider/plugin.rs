// Copyright (c) 2026 Sprite Tong <spritetong@gmail.com>
// SPDX-License-Identifier: MPL-2.0
// rdns is licensed under the Mozilla Public License Version 2.0.

//! Provider plugin trait and execution context for pre-update argument resolution.

use crate::error::RdnsError;
use async_trait::async_trait;
use std::collections::HashMap;
use std::fmt::Debug;

/// Runtime context passed to a [`ProviderPlugin`] before rendering and sending a DDNS update.
pub struct ProviderPluginContext<'a> {
    pub task_name: &'a str,
    pub domain: Option<&'a str>,
    pub ipv4: Option<&'a str>,
    pub ipv6: Option<&'a str>,
    pub http_client: &'a reqwest::Client,
    #[allow(dead_code)]
    pub dry_run: bool,
}

/// Extension hook attached to a predefined [`crate::provider::Provider`].
///
/// Plugins run before template rendering and HTTP execution so they can
/// dynamically resolve missing provider parameters (such as Cloudflare Zone/Record IDs).
#[async_trait]
pub trait ProviderPlugin: Send + Sync + Debug {
    /// Inspect and populate missing entries in `args` before the update request is rendered.
    async fn prepare_args(
        &self,
        ctx: &ProviderPluginContext<'_>,
        args: &mut HashMap<String, Option<String>>,
    ) -> Result<(), RdnsError>;
}
