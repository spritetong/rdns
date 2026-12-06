// Copyright (c) 2026 Sprite Tong <spritetong@gmail.com>
// SPDX-License-Identifier: MPL-2.0
// rdns is licensed under the Mozilla Public License Version 2.0.

//! Cloudflare provider plugin for automatic Zone ID and DNS Record ID discovery.

use crate::error::RdnsError;
use crate::provider::plugin::{ProviderPlugin, ProviderPluginContext};
use async_trait::async_trait;
use serde::Deserialize;
use std::collections::HashMap;

const DEFAULT_API_BASE_URL: &str = "https://api.cloudflare.com/client/v4";
const USER_AGENT: &str = "rdns/1.1";

/// Static plugin instance mounted on the `cloudflare` provider.
pub static CLOUDFLARE_PLUGIN: CloudflarePlugin = CloudflarePlugin::new(DEFAULT_API_BASE_URL);

/// Cloudflare helper plugin that queries missing `zone_id`, `record_id_v4`,
/// and `record_id_v6` values via Cloudflare API v4 before DDNS updates.
#[derive(Debug, Clone, Copy)]
pub struct CloudflarePlugin {
    api_base_url: &'static str,
}

impl CloudflarePlugin {
    pub const fn new(api_base_url: &'static str) -> Self {
        Self { api_base_url }
    }
}

#[derive(Debug, Deserialize)]
struct CfApiResponse<T> {
    success: bool,
    #[serde(default)]
    errors: Vec<CfApiError>,
    result: Option<T>,
    result_info: Option<CfResultInfo>,
}

#[derive(Debug, Deserialize)]
struct CfApiError {
    code: Option<i64>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CfResultInfo {
    total_pages: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct CfZone {
    id: String,
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct CfDnsRecord {
    id: String,
    name: String,
    #[serde(rename = "type")]
    record_type: String,
}

fn get_non_empty_arg<'a>(
    args: &'a HashMap<String, Option<String>>,
    key: &str,
) -> Option<&'a str> {
    args.get(key)
        .and_then(|v| v.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn normalize_domain(domain: &str) -> String {
    domain.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn format_cf_errors(errors: &[CfApiError]) -> String {
    errors
        .iter()
        .map(|e| {
            let code = e
                .code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            let msg = e.message.as_deref().unwrap_or("Unknown Cloudflare error");
            format!("[{}] {}", code, msg)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

async fn cf_get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    query: &[(&str, String)],
) -> Result<CfApiResponse<T>, RdnsError> {
    let parsed_url = url::Url::parse_with_params(
        url,
        query.iter().map(|(k, v)| (*k, v.as_str())),
    )
    .map_err(|e| RdnsError::ProviderPlugin(format!("Invalid Cloudflare API URL '{}': {}", url, e)))?;

    let resp = client
        .get(parsed_url)
        .header("Authorization", format!("Bearer {}", token))
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .send()
        .await?;

    let status = resp.status();
    let body = resp.text().await?;

    if !status.is_success() {
        if let Ok(parsed) = serde_json::from_str::<CfApiResponse<serde_json::Value>>(&body)
            && !parsed.errors.is_empty()
        {
            return Err(RdnsError::ProviderPlugin(format!(
                "Cloudflare API HTTP {}: {}",
                status.as_u16(),
                format_cf_errors(&parsed.errors)
            )));
        }
        return Err(RdnsError::ProviderPlugin(format!(
            "Cloudflare API HTTP {}: {}",
            status.as_u16(),
            body.trim()
        )));
    }

    let parsed: CfApiResponse<T> = serde_json::from_str(&body).map_err(|e| {
        RdnsError::ProviderPlugin(format!("Failed to parse Cloudflare API response: {}", e))
    })?;

    if !parsed.success {
        let msg = if parsed.errors.is_empty() {
            "Cloudflare API returned success=false".to_string()
        } else {
            format_cf_errors(&parsed.errors)
        };
        return Err(RdnsError::ProviderPlugin(msg));
    }

    Ok(parsed)
}

async fn fetch_all_zones(
    client: &reqwest::Client,
    api_base_url: &str,
    token: &str,
) -> Result<Vec<CfZone>, RdnsError> {
    let mut zones = Vec::new();
    let mut page = 1u32;
    let url = format!("{}/zones", api_base_url.trim_end_matches('/'));

    loop {
        let resp: CfApiResponse<Vec<CfZone>> = cf_get_json(
            client,
            &url,
            token,
            &[("page", page.to_string()), ("per_page", "50".to_string())],
        )
        .await?;

        let batch = resp.result.unwrap_or_default();
        let batch_empty = batch.is_empty();
        zones.extend(batch);

        let total_pages = resp
            .result_info
            .and_then(|ri| ri.total_pages)
            .unwrap_or(1);
        if page >= total_pages || batch_empty {
            break;
        }
        page += 1;
    }

    Ok(zones)
}

fn find_matching_zone<'a>(zones: &'a [CfZone], domain: &str) -> Option<&'a CfZone> {
    let target = normalize_domain(domain);
    if target.is_empty() {
        return None;
    }

    zones
        .iter()
        .filter(|z| {
            let zone_name = normalize_domain(&z.name);
            !zone_name.is_empty()
                && (target == zone_name || target.ends_with(&format!(".{}", zone_name)))
        })
        .max_by_key(|z| normalize_domain(&z.name).len())
}

async fn fetch_domain_dns_records(
    client: &reqwest::Client,
    api_base_url: &str,
    zone_id: &str,
    domain: &str,
    token: &str,
) -> Result<Vec<CfDnsRecord>, RdnsError> {
    let mut records = Vec::new();
    let mut page = 1u32;
    let url = format!(
        "{}/zones/{}/dns_records",
        api_base_url.trim_end_matches('/'),
        zone_id
    );
    let normalized = normalize_domain(domain);

    loop {
        let resp: CfApiResponse<Vec<CfDnsRecord>> = cf_get_json(
            client,
            &url,
            token,
            &[
                ("name", normalized.clone()),
                ("page", page.to_string()),
                ("per_page", "100".to_string()),
            ],
        )
        .await?;

        let batch = resp.result.unwrap_or_default();
        let batch_empty = batch.is_empty();
        records.extend(batch);

        let total_pages = resp
            .result_info
            .and_then(|ri| ri.total_pages)
            .unwrap_or(1);
        if page >= total_pages || batch_empty {
            break;
        }
        page += 1;
    }

    Ok(records)
}

fn select_single_record_id<'a>(
    records: &'a [CfDnsRecord],
    domain: &str,
    record_type: &str,
    zone_id: &str,
    arg_name: &str,
) -> Result<&'a str, RdnsError> {
    let target = normalize_domain(domain);
    let matches: Vec<&str> = records
        .iter()
        .filter(|r| {
            r.record_type.eq_ignore_ascii_case(record_type)
                && normalize_domain(&r.name) == target
        })
        .map(|r| r.id.as_str())
        .collect();

    match matches.len() {
        0 => Err(RdnsError::ProviderPlugin(format!(
            "Cloudflare DNS '{}' record not found for domain '{}' in zone '{}'. Create the record first or specify '{}' explicitly.",
            record_type, domain, zone_id, arg_name
        ))),
        1 => Ok(matches[0]),
        count => Err(RdnsError::ProviderPlugin(format!(
            "Found {} Cloudflare DNS '{}' records for domain '{}' in zone '{}'; specify '{}' explicitly to disambiguate.",
            count, record_type, domain, zone_id, arg_name
        ))),
    }
}

#[async_trait]
impl ProviderPlugin for CloudflarePlugin {
    async fn prepare_args(
        &self,
        ctx: &ProviderPluginContext<'_>,
        args: &mut HashMap<String, Option<String>>,
    ) -> Result<(), RdnsError> {
        let need_zone = get_non_empty_arg(args, "zone_id").is_none();
        let need_v4 = ctx.ipv4.is_some() && get_non_empty_arg(args, "record_id_v4").is_none();
        let need_v6 = ctx.ipv6.is_some() && get_non_empty_arg(args, "record_id_v6").is_none();

        if !need_zone && !need_v4 && !need_v6 {
            return Ok(());
        }

        let token = get_non_empty_arg(args, "token")
            .ok_or_else(|| {
                RdnsError::ProviderPlugin(format!(
                    "Task '{}' requires Cloudflare 'token' to query missing IDs",
                    ctx.task_name
                ))
            })?
            .to_string();

        let domain = ctx
            .domain
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .ok_or_else(|| {
                RdnsError::ProviderPlugin(format!(
                    "Task '{}' requires 'domain' to query missing Cloudflare IDs",
                    ctx.task_name
                ))
            })?;

        let zone_id = if need_zone {
            tracing::info!(
                "[{}] Querying Cloudflare zone_id for domain '{}'",
                ctx.task_name,
                domain
            );
            let zones = fetch_all_zones(ctx.http_client, self.api_base_url, &token).await?;
            let matched = find_matching_zone(&zones, domain).ok_or_else(|| {
                RdnsError::ProviderPlugin(format!(
                    "No matching Cloudflare zone found for domain '{}' (check domain and token Zone:Read permission)",
                    domain
                ))
            })?;
            let resolved_zone_id = matched.id.clone();
            tracing::info!(
                "[{}] Resolved Cloudflare zone_id '{}' (zone '{}') for domain '{}'",
                ctx.task_name,
                resolved_zone_id,
                matched.name,
                domain
            );
            args.insert("zone_id".to_string(), Some(resolved_zone_id.clone()));
            resolved_zone_id
        } else {
            get_non_empty_arg(args, "zone_id")
                .expect("zone_id checked non-empty above")
                .to_string()
        };

        if need_v4 || need_v6 {
            tracing::info!(
                "[{}] Querying Cloudflare DNS record ID(s) for domain '{}' in zone '{}'",
                ctx.task_name,
                domain,
                zone_id
            );
            let records = fetch_domain_dns_records(
                ctx.http_client,
                self.api_base_url,
                &zone_id,
                domain,
                &token,
            )
            .await?;

            if need_v4 {
                let id_v4 =
                    select_single_record_id(&records, domain, "A", &zone_id, "record_id_v4")?
                        .to_string();
                tracing::info!(
                    "[{}] Resolved Cloudflare record_id_v4 '{}' for '{}'",
                    ctx.task_name,
                    id_v4,
                    domain
                );
                args.insert("record_id_v4".to_string(), Some(id_v4));
            }

            if need_v6 {
                let id_v6 =
                    select_single_record_id(&records, domain, "AAAA", &zone_id, "record_id_v6")?
                        .to_string();
                tracing::info!(
                    "[{}] Resolved Cloudflare record_id_v6 '{}' for '{}'",
                    ctx.task_name,
                    id_v6,
                    domain
                );
                args.insert("record_id_v6".to_string(), Some(id_v6));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_matching_zone_longest_suffix() {
        let zones = vec![
            CfZone {
                id: "z_root".to_string(),
                name: "example.com".to_string(),
            },
            CfZone {
                id: "z_sub".to_string(),
                name: "corp.example.com".to_string(),
            },
            CfZone {
                id: "z_other".to_string(),
                name: "notexample.com".to_string(),
            },
        ];

        assert_eq!(
            find_matching_zone(&zones, "example.com").map(|z| z.id.as_str()),
            Some("z_root")
        );
        assert_eq!(
            find_matching_zone(&zones, "home.example.com").map(|z| z.id.as_str()),
            Some("z_root")
        );
        assert_eq!(
            find_matching_zone(&zones, "vpn.corp.example.com.").map(|z| z.id.as_str()),
            Some("z_sub")
        );
        assert_eq!(
            find_matching_zone(&zones, "badexample.com").map(|z| z.id.as_str()),
            None
        );
    }

    #[test]
    fn test_select_single_record_id() {
        let records = vec![
            CfDnsRecord {
                id: "rec_a".to_string(),
                name: "sub.example.com".to_string(),
                record_type: "A".to_string(),
            },
            CfDnsRecord {
                id: "rec_aaaa".to_string(),
                name: "sub.example.com".to_string(),
                record_type: "AAAA".to_string(),
            },
            CfDnsRecord {
                id: "rec_dup_1".to_string(),
                name: "dup.example.com".to_string(),
                record_type: "A".to_string(),
            },
            CfDnsRecord {
                id: "rec_dup_2".to_string(),
                name: "dup.example.com".to_string(),
                record_type: "A".to_string(),
            },
        ];

        assert_eq!(
            select_single_record_id(&records, "sub.example.com", "A", "z1", "record_id_v4")
                .unwrap(),
            "rec_a"
        );
        assert_eq!(
            select_single_record_id(&records, "SUB.EXAMPLE.COM.", "AAAA", "z1", "record_id_v6")
                .unwrap(),
            "rec_aaaa"
        );
        assert!(
            select_single_record_id(&records, "missing.example.com", "A", "z1", "record_id_v4")
                .is_err()
        );
        assert!(
            select_single_record_id(&records, "dup.example.com", "A", "z1", "record_id_v4")
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_prepare_args_skips_when_all_ids_present() {
        let client = reqwest::Client::new();
        let ctx = ProviderPluginContext {
            task_name: "cf_test",
            domain: Some("sub.example.com"),
            ipv4: Some("1.2.3.4"),
            ipv6: Some("2001:db8::1"),
            http_client: &client,
            dry_run: false,
        };
        let mut args = HashMap::new();
        args.insert("token".to_string(), Some("tok".to_string()));
        args.insert("zone_id".to_string(), Some("z1".to_string()));
        args.insert("record_id_v4".to_string(), Some("r4".to_string()));
        args.insert("record_id_v6".to_string(), Some("r6".to_string()));

        // Should succeed without making any network call
        CLOUDFLARE_PLUGIN.prepare_args(&ctx, &mut args).await.unwrap();
        assert_eq!(args.get("zone_id").and_then(|v| v.as_deref()), Some("z1"));
    }

    #[tokio::test]
    async fn test_prepare_args_queries_missing_ids_against_mock_server() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url: &'static str = Box::leak(format!("http://{}/client/v4", addr).into_boxed_str());

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");

                let body = if first_line.contains("/client/v4/zones?") {
                    r#"{"success":true,"errors":[],"result":[{"id":"zone_123","name":"example.com"}],"result_info":{"total_pages":1}}"#
                } else if first_line.contains("/client/v4/zones/zone_123/dns_records?") {
                    r#"{"success":true,"errors":[],"result":[{"id":"rec_v4_1","name":"sub.example.com","type":"A"},{"id":"rec_v6_1","name":"sub.example.com","type":"AAAA"}],"result_info":{"total_pages":1}}"#
                } else {
                    r#"{"success":false,"errors":[{"code":404,"message":"not found"}]}"#
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let plugin = CloudflarePlugin::new(base_url);
        let client = reqwest::Client::new();
        let ctx = ProviderPluginContext {
            task_name: "cf_mock",
            domain: Some("sub.example.com"),
            ipv4: Some("1.2.3.4"),
            ipv6: Some("2001:db8::1"),
            http_client: &client,
            dry_run: false,
        };
        let mut args = HashMap::new();
        args.insert("token".to_string(), Some("secret_tok".to_string()));

        plugin.prepare_args(&ctx, &mut args).await.unwrap();
        server.await.unwrap();

        assert_eq!(
            args.get("zone_id").and_then(|v| v.as_deref()),
            Some("zone_123")
        );
        assert_eq!(
            args.get("record_id_v4").and_then(|v| v.as_deref()),
            Some("rec_v4_1")
        );
        assert_eq!(
            args.get("record_id_v6").and_then(|v| v.as_deref()),
            Some("rec_v6_1")
        );
    }
}
