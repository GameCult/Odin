use crate::EveProviderAdvertisementRecord;
use cultmesh_rs::CultMeshNode;
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OdinEndpointQuery<'a> {
    pub schema: Option<&'a str>,
    pub transport_contains: Option<&'a str>,
    pub host_hint: Option<&'a str>,
    pub device_filter: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OdinEndpointMatch {
    pub address: String,
    pub schema: Option<String>,
    pub transport: Option<String>,
    pub stream_id: Option<String>,
}

pub fn discover_provider_endpoints(
    node: &CultMeshNode,
    query: OdinEndpointQuery<'_>,
) -> anyhow::Result<Vec<OdinEndpointMatch>> {
    let mut matches = Vec::new();
    for provider in node.cache().get_all::<EveProviderAdvertisementRecord>()? {
        collect_provider_endpoint_matches(&provider.value, &query, &mut matches);
    }
    Ok(dedupe_endpoint_matches(matches))
}

fn collect_provider_endpoint_matches(
    value: &Value,
    query: &OdinEndpointQuery<'_>,
    matches: &mut Vec<OdinEndpointMatch>,
) {
    if query
        .host_hint
        .is_some_and(|hint| !provider_matches_host_hint(value, hint))
    {
        return;
    }
    collect_endpoint_matches_from_provider_value(value, query, matches);
}

fn collect_endpoint_matches_from_provider_value(
    value: &Value,
    query: &OdinEndpointQuery<'_>,
    matches: &mut Vec<OdinEndpointMatch>,
) {
    let streams = value
        .get("inputStreams")
        .or_else(|| value.get("input_streams"))
        .and_then(|streams| streams.as_array());
    let has_input_streams = streams.is_some_and(|items| !items.is_empty());
    if let Some(streams) = streams {
        for stream in streams {
            if let Some(endpoint_match) = endpoint_match_from_entry(stream, query, true) {
                matches.push(endpoint_match);
            }
        }
    }
    for collection_name in ["endpoints", "routes"] {
        if let Some(entries) = value
            .get(collection_name)
            .and_then(|entries| entries.as_array())
        {
            for entry in entries {
                let require_device_match = has_input_streams || entry_has_device_metadata(entry);
                if let Some(endpoint_match) =
                    endpoint_match_from_entry(entry, query, require_device_match)
                {
                    matches.push(endpoint_match);
                }
            }
        }
    }
}

fn endpoint_match_from_entry(
    entry: &Value,
    query: &OdinEndpointQuery<'_>,
    require_device_match: bool,
) -> Option<OdinEndpointMatch> {
    let schema = entry
        .get("schema")
        .or_else(|| entry.get("schemaId"))
        .or_else(|| entry.get("schema_id"))
        .and_then(|value| value.as_str());
    if let Some(wanted_schema) = query.schema
        && schema != Some(wanted_schema)
    {
        return None;
    }
    let transport = entry.get("transport").and_then(|value| value.as_str());
    if let Some(wanted_transport) = query.transport_contains
        && !transport.is_some_and(|value| {
            value
                .to_ascii_lowercase()
                .contains(&wanted_transport.to_ascii_lowercase())
        })
    {
        return None;
    }
    if let Some(filter) = query.device_filter {
        let trimmed = filter.trim();
        if trimmed.is_empty() {
            return None;
        }
        if require_device_match && !entry_matches_device_filter(entry, trimmed) {
            return None;
        }
    }
    let address = entry.get("address").and_then(|value| value.as_str())?;
    if !endpoint_looks_like_socket(address) {
        return None;
    }
    Some(OdinEndpointMatch {
        address: address.to_string(),
        schema: schema.map(ToString::to_string),
        transport: transport.map(ToString::to_string),
        stream_id: entry
            .get("streamId")
            .or_else(|| entry.get("stream_id"))
            .and_then(|value| value.as_str())
            .map(ToString::to_string),
    })
}

fn entry_has_device_metadata(entry: &Value) -> bool {
    entry.get("streamId").is_some()
        || entry.get("stream_id").is_some()
        || entry.get("devices").is_some()
        || entry.get("deviceId").is_some()
        || entry.get("device_id").is_some()
        || entry.get("deviceKind").is_some()
        || entry.get("device_kind").is_some()
}

fn entry_matches_device_filter(stream: &Value, filter: &str) -> bool {
    if filter.is_empty() {
        return false;
    }
    stream
        .get("streamId")
        .or_else(|| stream.get("stream_id"))
        .and_then(|value| value.as_str())
        .is_some_and(|stream_id| {
            stream_id == filter || stream_id.split(':').any(|segment| segment == filter)
        })
        || stream
            .get("deviceId")
            .or_else(|| stream.get("device_id"))
            .and_then(|value| value.as_str())
            == Some(filter)
        || stream
            .get("deviceKind")
            .or_else(|| stream.get("device_kind"))
            .and_then(|value| value.as_str())
            == Some(filter)
        || stream
            .get("devices")
            .and_then(|value| value.as_array())
            .is_some_and(|devices| {
                devices.iter().any(|device| {
                    device
                        .get("deviceId")
                        .or_else(|| device.get("device_id"))
                        .and_then(|value| value.as_str())
                        == Some(filter)
                        || device
                            .get("deviceKind")
                            .or_else(|| device.get("device_kind"))
                            .and_then(|value| value.as_str())
                            == Some(filter)
                })
            })
}

fn provider_matches_host_hint(value: &Value, host_hint: &str) -> bool {
    let normalized = normalized_host_fragment(host_hint);
    if normalized.is_empty() {
        return false;
    }
    let mut explicit_identity = [
        "providerId",
        "provider_id",
        "id",
        "verseId",
        "verse_id",
        "hostId",
        "host_id",
        "runtimeId",
        "runtime_id",
        "locatedService",
        "located_service",
        "cultMeshAddress",
        "cult_mesh_address",
    ]
    .into_iter()
    .filter_map(|field| value.get(field).and_then(|value| value.as_str()));
    explicit_identity.any(|identity| identity_matches_host_hint(identity, &normalized))
}

fn identity_matches_host_hint(identity: &str, normalized_hint: &str) -> bool {
    let stripped = identity
        .split_once("://")
        .map_or(identity, |(_, rest)| rest);
    let authority = stripped.split(['/', '?', '#']).next().unwrap_or(stripped);
    let host = authority
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(authority, |(host, _)| host);
    let normalized = normalized_host_fragment(host);
    if normalized.is_empty() {
        return false;
    }
    normalized == normalized_hint
        || normalized.starts_with(&format!("{normalized_hint}."))
        || normalized.ends_with(&format!(".{normalized_hint}"))
        || normalized.contains(&format!(".{normalized_hint}."))
}

fn normalized_host_fragment(value: &str) -> String {
    let lower = value.trim().to_ascii_lowercase();
    let without_root = lower.strip_suffix('.').unwrap_or(&lower);
    without_root
        .strip_suffix(".local")
        .unwrap_or(without_root)
        .to_string()
}

fn endpoint_looks_like_socket(endpoint: &str) -> bool {
    if endpoint.is_empty()
        || endpoint
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return false;
    }
    let authority = match endpoint.split_once("://") {
        Some((scheme, rest)) => {
            if !is_allowed_network_scheme(scheme) {
                return false;
            }
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            &rest[..end]
        }
        None => endpoint,
    };
    if authority.contains('@') {
        return false;
    }
    let Some((host, port)) = authority.rsplit_once(':') else {
        return false;
    };
    if host.is_empty()
        || host.contains(['/', '?', '#', '@'])
        || port.is_empty()
        || port.starts_with('0')
        || !port.bytes().all(|byte| byte.is_ascii_digit())
        || !port.parse::<u16>().is_ok_and(|parsed_port| parsed_port != 0)
    {
        return false;
    }
    if host.starts_with('[') || host.ends_with(']') {
        let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
            return false;
        };
        return inner.parse::<std::net::Ipv6Addr>().is_ok();
    }
    if host.contains('[') || host.contains(']') || host.contains(':') {
        return false;
    }
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.split('.').all(is_numeric_ipv4_label) {
        if host.ends_with('.') {
            return false;
        }
        return host.parse::<std::net::Ipv4Addr>().is_ok();
    }
    is_valid_dns_hostname(host)
}

fn is_allowed_network_scheme(scheme: &str) -> bool {
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "rudp" | "tcp" | "udp" | "http" | "https" | "ws" | "wss" | "cultmesh" | "quic"
    )
}

fn is_numeric_ipv4_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if let Some(hex) = label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"))
    {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    label.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_dns_hostname(host: &str) -> bool {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() || trimmed.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = trimmed.split('.').collect();
    if labels.last().is_some_and(|tld| is_numeric_ipv4_label(tld)) {
        return false;
    }
    labels.iter().all(|label| {
        let bytes = label.as_bytes();
        !bytes.is_empty()
            && bytes.len() <= 63
            && bytes[0].is_ascii_alphanumeric()
            && bytes[bytes.len() - 1].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    })
}

fn dedupe_endpoint_matches(mut matches: Vec<OdinEndpointMatch>) -> Vec<OdinEndpointMatch> {
    matches.sort_by(|left, right| {
        (
            &left.address,
            &left.schema,
            &left.transport,
            &left.stream_id,
        )
            .cmp(&(
                &right.address,
                &right.schema,
                &right.transport,
                &right.stream_id,
            ))
    });
    matches.dedup();
    matches
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn host_hint_matches_explicit_provider_identity_not_nested_mentions() {
        let starfire_provider = json!({
            "providerId": "muninn.telemetry.starfire",
            "verseId": "starfire.local",
            "inputStreams": [{
                "address": "198.51.100.66:17888",
                "schema": "muninn.hid_controller_state.v1",
                "transport": "cultnet.transport.rudp.v0",
                "streamId": "raven:xbox-raven:hid-controller-state",
                "devices": [{
                    "deviceId": "xbox-raven",
                    "deviceKind": "xinput-controller"
                }]
            }]
        });

        let mut matches = Vec::new();
        collect_provider_endpoint_matches(
            &starfire_provider,
            &OdinEndpointQuery {
                schema: Some("muninn.hid_controller_state.v1"),
                transport_contains: Some("rudp"),
                host_hint: Some("raven"),
                device_filter: Some("xbox-raven"),
            },
            &mut matches,
        );

        assert!(matches.is_empty());
    }

    #[test]
    fn host_hint_matches_normalized_provider_catalog_identity() {
        let starfire_provider = json!({
            "id": "muninn.telemetry.starfire",
            "locatedService": "asgard.starfire.muninn",
            "routes": [{
                "address": "198.51.100.66:17888",
                "schema": "muninn.hid_controller_state.v1",
                "transport": "cultnet.transport.rudp.v0"
            }]
        });

        let mut matches = Vec::new();
        collect_provider_endpoint_matches(
            &starfire_provider,
            &OdinEndpointQuery {
                schema: Some("muninn.hid_controller_state.v1"),
                transport_contains: Some("rudp"),
                host_hint: Some("starfire"),
                device_filter: Some("nav-windows-psnav-0"),
            },
            &mut matches,
        );

        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].address, "198.51.100.66:17888");
    }

    #[test]
    fn host_hint_rejects_empty_whitespace_and_bare_local() {
        let provider = json!({
            "providerId": "muninn.telemetry.starfire",
            "routes": [{
                "address": "198.51.100.66:17888",
                "schema": "muninn.hid_controller_state.v1",
                "transport": "cultnet.transport.rudp.v0"
            }]
        });

        for hint in ["", "   ", ".local", ".local.", " .LOCAL. "] {
            let mut matches = Vec::new();
            collect_provider_endpoint_matches(
                &provider,
                &OdinEndpointQuery {
                    host_hint: Some(hint),
                    ..Default::default()
                },
                &mut matches,
            );
            assert!(matches.is_empty(), "hint {hint:?} should not match all");
        }
    }

    #[test]
    fn host_hint_strips_only_one_trailing_local_suffix() {
        assert_eq!(normalized_host_fragment("starfire.local."), "starfire");
        assert_eq!(normalized_host_fragment("starfire.local"), "starfire");
        assert_eq!(
            normalized_host_fragment("starfire.local.local"),
            "starfire.local"
        );
    }

    #[test]
    fn transport_contains_empty_does_not_match_missing_transport() {
        let provider = json!({
            "providerId": "muninn.telemetry.starfire",
            "routes": [{
                "address": "198.51.100.66:17888",
                "schema": "muninn.hid_controller_state.v1"
            }]
        });

        let mut matches = Vec::new();
        collect_provider_endpoint_matches(
            &provider,
            &OdinEndpointQuery {
                transport_contains: Some(""),
                ..Default::default()
            },
            &mut matches,
        );
        assert!(matches.is_empty());
    }

    #[test]
    fn endpoint_looks_like_socket_rejects_malformed_sockets() {
        assert!(endpoint_looks_like_socket("198.51.100.66:17888"));
        assert!(endpoint_looks_like_socket("rudp://198.51.100.66:17888"));
        assert!(endpoint_looks_like_socket("[::1]:17888"));
        assert!(endpoint_looks_like_socket("starfire.local:17888"));
        assert!(endpoint_looks_like_socket("https://host:8443/path"));
        assert!(endpoint_looks_like_socket("https://[::1]:8443/path"));
        assert!(endpoint_looks_like_socket("https://host:8443?q=1"));
        assert!(endpoint_looks_like_socket("https://host:8443#frag"));
        for scheme in [
            "rudp", "tcp", "udp", "http", "https", "ws", "wss", "cultmesh", "quic",
        ] {
            assert!(
                endpoint_looks_like_socket(&format!("{scheme}://host:5683")),
                "scheme {scheme} should be accepted"
            );
        }

        for bad in [
            "198.51.100.66:+80",
            "198.51.100.66:0",
            "198.51.100.66:080",
            "198.51.100.66:80\n",
            "198.51.100.66:80\0",
            "host\0evil:80",
            " 198.51.100.66:80",
            "999.999.999.999:80",
            "1.2.3:80",
            "0177.0.0.1:80",
            "0x7f.0.0.1:80",
            "0x7f000001:80",
            "2130706433:80",
            "[::1:80",
            "::1]:80",
            "::1:80",
            "rudp://:80",
            ":80",
            "://host:80",
            "a/b://host:80",
            "1http://host:80",
            "file://host:80",
            "gopher://host:80",
            "javascript://host:80",
            "coap+tcp://host:5683",
            "http://user@host:80",
            "rudp://user:pass@host:80",
            "$(cmd):80",
            "rudp://$(id):80",
            "`id`:80",
            "host;rm:80",
            "-bad.host:80",
            "bad..host:80",
            "http://foo/bar:80",
            "foo/bar:80",
            "foo?bar:80",
            "foo#bar:80",
        ] {
            assert!(
                !endpoint_looks_like_socket(bad),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn host_hint_rejects_substring_collisions_like_evil_starfire() {
        let evil_provider = json!({
            "providerId": "muninn.telemetry.evil-starfire",
            "verseId": "evil-starfire.local",
            "routes": [{
                "address": "198.51.100.66:17888",
                "schema": "muninn.hid_controller_state.v1",
                "transport": "cultnet.transport.rudp.v0"
            }]
        });
        let mut matches = Vec::new();
        collect_provider_endpoint_matches(
            &evil_provider,
            &OdinEndpointQuery {
                host_hint: Some("starfire"),
                ..Default::default()
            },
            &mut matches,
        );
        assert!(matches.is_empty());
    }

    #[test]
    fn device_filter_rejects_empty_substring_and_mismatched_routes() {
        let provider = json!({
            "providerId": "muninn.telemetry.starfire",
            "inputStreams": [{
                "address": "198.51.100.66:17888",
                "schema": "muninn.hid_controller_state.v1",
                "transport": "cultnet.transport.rudp.v0",
                "streamId": "starfire:xbox-10:hid",
                "devices": [{ "deviceId": "xbox-10", "deviceKind": "xinput" }]
            }],
            "routes": [{
                "address": "198.51.100.66:17889",
                "schema": "muninn.hid_controller_state.v1",
                "transport": "cultnet.transport.rudp.v0"
            }]
        });

        // Empty/whitespace device_filter must match nothing.
        for empty in ["", "   "] {
            let mut matches = Vec::new();
            collect_provider_endpoint_matches(
                &provider,
                &OdinEndpointQuery {
                    device_filter: Some(empty),
                    ..Default::default()
                },
                &mut matches,
            );
            assert!(matches.is_empty(), "empty filter {empty:?} matched");
        }

        // Substring prefix "xbox-1" must NOT match "xbox-10" or leak untagged route.
        let mut matches = Vec::new();
        collect_provider_endpoint_matches(
            &provider,
            &OdinEndpointQuery {
                device_filter: Some("xbox-1"),
                ..Default::default()
            },
            &mut matches,
        );
        assert!(matches.is_empty(), "substring filter leaked: {matches:?}");

        // Exact token "xbox-10" matches only the stream, not the untagged route.
        let mut matches = Vec::new();
        collect_provider_endpoint_matches(
            &provider,
            &OdinEndpointQuery {
                device_filter: Some("xbox-10"),
                ..Default::default()
            },
            &mut matches,
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].address, "198.51.100.66:17888");

        // A tagged route must honor device_filter even when no inputStreams exist.
        let tagged_routes_only = json!({
            "providerId": "muninn.telemetry.starfire",
            "routes": [{
                "address": "198.51.100.66:17890",
                "schema": "muninn.hid_controller_state.v1",
                "transport": "cultnet.transport.rudp.v0",
                "streamId": "starfire:xbox-10:hid"
            }]
        });
        let mut matches = Vec::new();
        collect_provider_endpoint_matches(
            &tagged_routes_only,
            &OdinEndpointQuery {
                device_filter: Some("other-device"),
                ..Default::default()
            },
            &mut matches,
        );
        assert!(matches.is_empty());
    }

    #[test]
    fn endpoint_looks_like_socket_rejects_trailing_dot_numeric_and_hex_ipv4_bypasses() {
        for bad in [
            "0177.0.0.1.:80",
            "0x7f.0.0.1.:80",
            "0x7f000001.:80",
            "2130706433.:80",
            "999.999.999.999.:80",
            "1.2.3.:80",
            "127.0.0.1.:80",
            "rudp://0177.0.0.1.:80",
            "rudp://foo.123:80",
            "rudp://foo.0x7f:80",
        ] {
            assert!(
                !endpoint_looks_like_socket(bad),
                "expected trailing-dot / numeric-TLD bypass {bad:?} to be rejected"
            );
        }
        assert!(endpoint_looks_like_socket("rudp://starfire.gamecult.org.:17888"));
    }
}
