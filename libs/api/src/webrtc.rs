use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub const DEFAULT_WEBRTC_ICE_ADDR: &str = "udp://auto";
const LOOPBACK_WEBRTC_ICE_ADDR: &str = "127.0.0.1:0";

/// Resolved ICE transport configuration for one protocol (UDP or TCP).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IceTransportAddrs {
    /// Transport disabled.
    Disabled,
    /// Per-connection ephemeral binds (`"auto"` or port `0`).
    PerConnection(Vec<SocketAddr>),
    /// Single shared mux bound once at startup (fixed non-zero port, e.g. `0.0.0.0:8189`).
    Mux(SocketAddr),
}

/// Resolved server-side ICE transport configuration across UDP and TCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedIceTransports {
    pub udp: IceTransportAddrs,
    pub tcp: IceTransportAddrs,
}

/// Per-connection ICE bind addresses for outgoing peers and CLI tools.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IceClientAddrs {
    pub udp: Vec<SocketAddr>,
    pub tcp: Vec<SocketAddr>,
}

/// Candidate type emitted for `[webrtc] ice_external_ips` entries via
/// `SettingEngineBuilder::with_nat_1to1_ips`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IceExternalIpType {
    /// Replace matching local `typ host` candidate addresses with external
    /// `typ host` addresses (UDP and passive ICE-TCP; works with `ice_lite = true`).
    #[default]
    Host,
    /// Keep local `typ host` candidates and advertise external IPs as
    /// `typ srflx` on UDP candidates (requires `ice_lite = false` and UDP ICE).
    Srflx,
}

impl IceClientAddrs {
    pub fn is_empty(&self) -> bool {
        self.udp.is_empty() && self.tcp.is_empty()
    }

    pub fn loopback_udp() -> Self {
        Self {
            udp: vec![loopback_webrtc_ice_addr()],
            tcp: Vec::new(),
        }
    }

    pub fn loopback_tcp() -> Self {
        Self {
            udp: Vec::new(),
            tcp: vec![loopback_webrtc_ice_addr()],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IceProtocol {
    Udp,
    Tcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedIceEndpoint {
    Auto,
    Socket(SocketAddr),
}

struct PartitionedEndpoints {
    udp: Vec<ParsedIceEndpoint>,
    tcp: Vec<ParsedIceEndpoint>,
    total_tokens: usize,
}

fn parse_ice_token(token: &str) -> Result<(IceProtocol, ParsedIceEndpoint), String> {
    let (protocol, rest) = if let Some((scheme, target)) = token.split_once("://") {
        if scheme.eq_ignore_ascii_case("udp") {
            (IceProtocol::Udp, target.trim())
        } else if scheme.eq_ignore_ascii_case("tcp") {
            (IceProtocol::Tcp, target.trim())
        } else {
            return Err(format!(
                "unsupported WebRTC ICE protocol in '{token}' (expected 'udp://' or 'tcp://')"
            ));
        }
    } else {
        (IceProtocol::Udp, token)
    };

    if rest.is_empty() {
        return Err(format!("missing WebRTC ICE address in '{token}'"));
    }
    if rest.eq_ignore_ascii_case("auto") {
        return Ok((protocol, ParsedIceEndpoint::Auto));
    }
    let addr: SocketAddr = rest
        .parse()
        .map_err(|err| format!("invalid WebRTC ICE address '{token}': {err}"))?;
    Ok((protocol, ParsedIceEndpoint::Socket(addr)))
}

fn partition_ice_tokens(raw: &[String]) -> Result<PartitionedEndpoints, String> {
    let mut udp = Vec::new();
    let mut tcp = Vec::new();
    let mut total_tokens = 0;

    for value in raw {
        for token in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            total_tokens += 1;
            let (protocol, endpoint) = parse_ice_token(token)?;
            match protocol {
                IceProtocol::Udp => udp.push(endpoint),
                IceProtocol::Tcp => tcp.push(endpoint),
            }
        }
    }

    Ok(PartitionedEndpoints {
        udp,
        tcp,
        total_tokens,
    })
}

enum ClassifiedIceAddrs {
    Disabled,
    Ephemeral,
    Mux(SocketAddr),
}

fn classify_protocol_endpoints(
    endpoints: &[ParsedIceEndpoint],
    protocol: &str,
) -> Result<ClassifiedIceAddrs, String> {
    if endpoints.is_empty() {
        return Ok(ClassifiedIceAddrs::Disabled);
    }

    let mut has_auto = false;
    let mut explicit_ephemeral = Vec::new();
    let mut fixed = Vec::new();

    for &endpoint in endpoints {
        match endpoint {
            ParsedIceEndpoint::Auto => has_auto = true,
            ParsedIceEndpoint::Socket(addr) if addr.port() != 0 => fixed.push(addr),
            ParsedIceEndpoint::Socket(addr) => explicit_ephemeral.push(addr),
        }
    }

    if fixed.len() > 1 {
        return Err(format!(
            "at most one fixed-port WebRTC ICE {protocol} mux address is supported, got {fixed:?}"
        ));
    }
    if let Some(&mux_addr) = fixed.first() {
        if has_auto || !explicit_ephemeral.is_empty() {
            return Err(format!(
                "fixed-port WebRTC ICE {protocol} mux address '{mux_addr}' cannot be mixed with ephemeral or 'auto' addresses"
            ));
        }
        return Ok(ClassifiedIceAddrs::Mux(mux_addr));
    }

    Ok(ClassifiedIceAddrs::Ephemeral)
}

fn expand_ephemeral_addrs(endpoints: &[ParsedIceEndpoint], protocol: &str) -> Vec<SocketAddr> {
    let mut has_auto = false;
    let mut explicit = Vec::new();
    for &endpoint in endpoints {
        match endpoint {
            ParsedIceEndpoint::Auto => has_auto = true,
            ParsedIceEndpoint::Socket(addr) => explicit.push(addr),
        }
    }

    let mut addrs = Vec::new();
    if has_auto {
        addrs.extend(discover_webrtc_ice_addrs());
    }
    for addr in explicit {
        if addr.ip().is_unspecified() {
            tracing::warn!(
                "Ignoring unspecified WebRTC ICE {protocol} address '{addr}': unspecified address is not suitable as an ICE candidate address"
            );
        } else {
            addrs.push(addr);
        }
    }
    if addrs.is_empty() {
        fallback_webrtc_ice_addrs(protocol)
    } else {
        addrs
    }
}

pub fn validate_webrtc_ice_addrs(configured: &[String]) -> Result<(), String> {
    let partitioned = partition_ice_tokens(configured)?;
    if partitioned.total_tokens == 0 {
        return Ok(());
    }
    classify_protocol_endpoints(&partitioned.udp, "UDP")?;
    classify_protocol_endpoints(&partitioned.tcp, "TCP")?;
    Ok(())
}

/// Whether `[webrtc] ice_addrs` enables a UDP transport (empty config defaults
/// to `udp://auto`).
pub fn webrtc_ice_addrs_has_udp(configured: &[String]) -> Result<bool, String> {
    let partitioned = partition_ice_tokens(configured)?;
    Ok(partitioned.total_tokens == 0 || !partitioned.udp.is_empty())
}

/// Validate and canonicalize `[webrtc] ice_external_ips` entries formatted as
/// `<external-ip>` or `<external-ip>/<local-ip>`, matching the invariants of
/// `rtc-ice`'s `ExternalIpMapper::new`. Exact duplicate mappings are removed
/// while preserving insertion order.
pub fn normalize_webrtc_ice_external_ips(entries: &[String]) -> Result<Vec<String>, String> {
    #[derive(Default)]
    struct FamilyState {
        sole: Option<IpAddr>,
        explicit: std::collections::HashMap<IpAddr, IpAddr>,
    }

    let mut ipv4 = FamilyState::default();
    let mut ipv6 = FamilyState::default();
    let mut normalized = Vec::with_capacity(entries.len());

    for raw in entries {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("entries must not be empty".to_string());
        }
        let mut parts = trimmed.split('/');
        let ext_raw = parts.next().unwrap_or("").trim();
        let local_raw = parts.next().map(str::trim);
        if parts.next().is_some() {
            return Err(format!(
                "invalid entry '{trimmed}': expected <external-ip> or <external-ip>/<local-ip>"
            ));
        }
        let external: IpAddr = ext_raw
            .parse()
            .map_err(|e| format!("invalid external IP '{ext_raw}': {e}"))?;
        if external.is_unspecified() || external.is_multicast() {
            return Err(format!(
                "external IP '{external}' must not be unspecified or multicast"
            ));
        }
        let local = match local_raw {
            Some("") => {
                return Err(format!(
                    "invalid entry '{trimmed}': missing local IP after '/'"
                ));
            }
            Some(val) => {
                let ip: IpAddr = val
                    .parse()
                    .map_err(|e| format!("invalid local IP '{val}': {e}"))?;
                if ip.is_unspecified() || ip.is_multicast() {
                    return Err(format!(
                        "local IP '{ip}' must not be unspecified or multicast"
                    ));
                }
                if ip.is_ipv4() != external.is_ipv4() {
                    return Err(format!(
                        "invalid entry '{trimmed}': external and local IPs must share the same address family"
                    ));
                }
                Some(ip)
            }
            None => None,
        };

        let state = if external.is_ipv4() {
            &mut ipv4
        } else {
            &mut ipv6
        };
        match local {
            None => {
                if state.sole == Some(external) {
                    continue;
                }
                if state.sole.is_some() || !state.explicit.is_empty() {
                    return Err(format!(
                        "invalid entry '{trimmed}': wildcard and multiple/explicit mappings cannot be combined within the same IP family"
                    ));
                }
                state.sole = Some(external);
                normalized.push(external.to_string());
            }
            Some(loc) => {
                if state.sole.is_some() {
                    return Err(format!(
                        "invalid entry '{trimmed}': wildcard and explicit <external-ip>/<local-ip> mappings cannot be combined within the same IP family"
                    ));
                }
                if let Some(&prev) = state.explicit.get(&loc) {
                    if prev == external {
                        continue;
                    }
                    return Err(format!(
                        "invalid entry '{trimmed}': local IP '{loc}' is already mapped to '{prev}'"
                    ));
                }
                state.explicit.insert(loc, external);
                normalized.push(format!("{external}/{loc}"));
            }
        }
    }

    Ok(normalized)
}

pub fn validate_webrtc_ice_client_addr_arg(raw: &str) -> Result<(), String> {
    let partitioned = partition_ice_tokens(&[raw.to_string()])?;
    if partitioned.total_tokens == 0 {
        return Err("ICE address must not be empty".to_string());
    }
    for endpoint in partitioned.udp.into_iter().chain(partitioned.tcp) {
        if let ParsedIceEndpoint::Socket(addr) = endpoint
            && addr.ip().is_unspecified()
        {
            return Err(format!(
                "unspecified ICE address '{addr}' is not suitable as an ICE candidate address"
            ));
        }
    }
    Ok(())
}

pub fn resolve_webrtc_ice_transports(
    configured: &[String],
) -> Result<ResolvedIceTransports, String> {
    let partitioned = partition_ice_tokens(configured)?;
    if partitioned.total_tokens == 0 {
        return Ok(ResolvedIceTransports {
            udp: IceTransportAddrs::PerConnection(discover_or_fallback("UDP")),
            tcp: IceTransportAddrs::Disabled,
        });
    }

    let udp = match classify_protocol_endpoints(&partitioned.udp, "UDP")? {
        ClassifiedIceAddrs::Disabled => IceTransportAddrs::Disabled,
        ClassifiedIceAddrs::Mux(addr) => IceTransportAddrs::Mux(addr),
        ClassifiedIceAddrs::Ephemeral => {
            IceTransportAddrs::PerConnection(expand_ephemeral_addrs(&partitioned.udp, "UDP"))
        }
    };
    let tcp = match classify_protocol_endpoints(&partitioned.tcp, "TCP")? {
        ClassifiedIceAddrs::Disabled => IceTransportAddrs::Disabled,
        ClassifiedIceAddrs::Mux(addr) => IceTransportAddrs::Mux(addr),
        ClassifiedIceAddrs::Ephemeral => {
            IceTransportAddrs::PerConnection(expand_ephemeral_addrs(&partitioned.tcp, "TCP"))
        }
    };

    Ok(ResolvedIceTransports { udp, tcp })
}

fn outgoing_protocol_addrs(transport: &IceTransportAddrs, protocol: &str) -> Vec<SocketAddr> {
    match transport {
        IceTransportAddrs::Disabled => Vec::new(),
        IceTransportAddrs::PerConnection(addrs) => addrs.clone(),
        IceTransportAddrs::Mux(addr) if !addr.ip().is_unspecified() => {
            vec![SocketAddr::new(addr.ip(), 0)]
        }
        IceTransportAddrs::Mux(_) => discover_or_fallback(protocol),
    }
}

/// Derive per-connection ephemeral bind addresses for outgoing WebRTC peers
/// (e.g. WHEP pull sources) from the resolved server ICE transports.
pub fn outgoing_ice_addrs(transports: &ResolvedIceTransports) -> IceClientAddrs {
    IceClientAddrs {
        udp: outgoing_protocol_addrs(&transports.udp, "UDP"),
        tcp: outgoing_protocol_addrs(&transports.tcp, "TCP"),
    }
}

pub fn resolve_webrtc_ice_client_addrs(configured: &[String]) -> Result<IceClientAddrs, String> {
    let partitioned = partition_ice_tokens(configured)?;
    if partitioned.total_tokens == 0 {
        return Ok(IceClientAddrs {
            udp: discover_or_fallback("UDP"),
            tcp: Vec::new(),
        });
    }

    let udp = if partitioned.udp.is_empty() {
        Vec::new()
    } else {
        expand_ephemeral_addrs(&partitioned.udp, "UDP")
    };
    let tcp = if partitioned.tcp.is_empty() {
        Vec::new()
    } else {
        expand_ephemeral_addrs(&partitioned.tcp, "TCP")
    };

    Ok(IceClientAddrs { udp, tcp })
}

fn discover_or_fallback(protocol: &str) -> Vec<SocketAddr> {
    let addrs = discover_webrtc_ice_addrs();
    if addrs.is_empty() {
        fallback_webrtc_ice_addrs(protocol)
    } else {
        addrs
    }
}

fn discover_webrtc_ice_addrs() -> Vec<SocketAddr> {
    let mut addrs = [
        discover_local_addr("8.8.8.8:80"),
        discover_local_addr("[2001:4860:4860::8888]:80"),
    ]
    .into_iter()
    .flatten()
    .filter(|addr| is_usable_auto_candidate_ip(addr.ip()))
    .map(|addr| SocketAddr::new(addr.ip(), 0))
    .collect::<Vec<_>>();

    addrs.sort_unstable();
    addrs.dedup();
    addrs
}

fn discover_local_addr(remote: &str) -> Option<SocketAddr> {
    let remote = remote.parse::<SocketAddr>().ok()?;
    let bind_addr = if remote.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = std::net::UdpSocket::bind(bind_addr).ok()?;
    socket.connect(remote).ok()?;
    socket.local_addr().ok()
}

fn is_usable_auto_candidate_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !ip.is_unspecified()
                && !ip.is_loopback()
                && !ip.is_multicast()
                && !is_benchmarking_ipv4(ip)
        }
        IpAddr::V6(ip) => !ip.is_unspecified() && !ip.is_loopback() && !ip.is_multicast(),
    }
}

fn is_benchmarking_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)
}

fn loopback_webrtc_ice_addr() -> SocketAddr {
    LOOPBACK_WEBRTC_ICE_ADDR
        .parse()
        .expect("loopback WebRTC ICE addr is valid")
}

fn fallback_webrtc_ice_addrs(protocol: &str) -> Vec<SocketAddr> {
    tracing::warn!(
        "No non-loopback WebRTC ICE {protocol} address discovered; falling back to {LOOPBACK_WEBRTC_ICE_ADDR}. Remote browsers may fail unless ice_addrs is configured explicitly."
    );
    vec![loopback_webrtc_ice_addr()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_defaults_to_udp_auto_without_benchmarking_ips_and_tcp_disabled() {
        let resolved = resolve_webrtc_ice_transports(&[]).unwrap();
        match resolved.udp {
            IceTransportAddrs::PerConnection(addrs) => {
                assert!(!addrs.is_empty());
                assert!(addrs.iter().all(|addr| {
                    addr.port() == 0
                        && !matches!(addr.ip(), IpAddr::V4(ip) if is_benchmarking_ipv4(ip))
                }));
            }
            other => panic!("expected UDP PerConnection, got {other:?}"),
        }
        assert_eq!(resolved.tcp, IceTransportAddrs::Disabled);
    }

    #[test]
    fn bare_entries_default_to_udp() {
        assert_eq!(
            resolve_webrtc_ice_transports(&["127.0.0.1:0".to_string()]),
            Ok(ResolvedIceTransports {
                udp: IceTransportAddrs::PerConnection(vec!["127.0.0.1:0".parse().unwrap()]),
                tcp: IceTransportAddrs::Disabled,
            })
        );
        assert_eq!(
            resolve_webrtc_ice_transports(&["0.0.0.0:8189".to_string()]),
            Ok(ResolvedIceTransports {
                udp: IceTransportAddrs::Mux("0.0.0.0:8189".parse().unwrap()),
                tcp: IceTransportAddrs::Disabled,
            })
        );
        let auto = resolve_webrtc_ice_transports(&["auto".to_string()]).unwrap();
        assert!(matches!(auto.udp, IceTransportAddrs::PerConnection(ref a) if !a.is_empty()));
        assert_eq!(auto.tcp, IceTransportAddrs::Disabled);
    }

    #[test]
    fn resolve_transports_supports_udp_tcp_combined_mixed_and_tcp_only() {
        assert_eq!(
            resolve_webrtc_ice_transports(&[
                "udp://0.0.0.0:8189".to_string(),
                "tcp://0.0.0.0:8189".to_string(),
            ]),
            Ok(ResolvedIceTransports {
                udp: IceTransportAddrs::Mux("0.0.0.0:8189".parse().unwrap()),
                tcp: IceTransportAddrs::Mux("0.0.0.0:8189".parse().unwrap()),
            })
        );

        assert_eq!(
            resolve_webrtc_ice_transports(&["tcp://0.0.0.0:8189".to_string()]),
            Ok(ResolvedIceTransports {
                udp: IceTransportAddrs::Disabled,
                tcp: IceTransportAddrs::Mux("0.0.0.0:8189".parse().unwrap()),
            })
        );

        assert_eq!(
            resolve_webrtc_ice_transports(&[
                "udp://0.0.0.0:8189".to_string(),
                "tcp://127.0.0.1:0".to_string(),
            ]),
            Ok(ResolvedIceTransports {
                udp: IceTransportAddrs::Mux("0.0.0.0:8189".parse().unwrap()),
                tcp: IceTransportAddrs::PerConnection(vec!["127.0.0.1:0".parse().unwrap()]),
            })
        );
    }

    #[test]
    fn validate_ice_addrs_rejects_invalid_schemes_multiple_mux_and_mixed_within_protocol() {
        for bad in [
            vec!["http://127.0.0.1:8189".to_string()],
            vec!["udp://".to_string()],
            vec![":8189".to_string()],
            vec!["8189".to_string()],
            vec!["not-an-addr".to_string()],
            vec![
                "udp://0.0.0.0:8189".to_string(),
                "udp://0.0.0.0:8190".to_string(),
            ],
            vec![
                "tcp://0.0.0.0:8189".to_string(),
                "tcp://0.0.0.0:8190".to_string(),
            ],
            vec!["udp://0.0.0.0:8189".to_string(), "udp://auto".to_string()],
            vec!["udp://0.0.0.0:8189".to_string(), "127.0.0.1:0".to_string()],
            vec![
                "tcp://0.0.0.0:8189".to_string(),
                "tcp://127.0.0.1:0".to_string(),
            ],
        ] {
            assert!(
                validate_webrtc_ice_addrs(&bad).is_err(),
                "expected validation error for {bad:?}"
            );
        }
    }

    #[test]
    fn client_addrs_resolve_protocols_and_handle_unspecified_fallback() {
        let default_client = resolve_webrtc_ice_client_addrs(&[]).unwrap();
        assert!(!default_client.udp.is_empty());
        assert!(default_client.tcp.is_empty());

        let udp_only = resolve_webrtc_ice_client_addrs(&["udp://127.0.0.1:0".to_string()]).unwrap();
        assert_eq!(udp_only, IceClientAddrs::loopback_udp());

        let tcp_only = resolve_webrtc_ice_client_addrs(&["tcp://127.0.0.1:0".to_string()]).unwrap();
        assert_eq!(tcp_only, IceClientAddrs::loopback_tcp());

        let both =
            resolve_webrtc_ice_client_addrs(&["udp://127.0.0.1:0,tcp://[::1]:0".to_string()])
                .unwrap();
        assert_eq!(
            both,
            IceClientAddrs {
                udp: vec!["127.0.0.1:0".parse().unwrap()],
                tcp: vec!["[::1]:0".parse().unwrap()],
            }
        );

        let unspec = resolve_webrtc_ice_client_addrs(&[
            "udp://0.0.0.0:0".to_string(),
            "tcp://[::]:0".to_string(),
        ])
        .unwrap();
        assert_eq!(
            unspec,
            IceClientAddrs {
                udp: fallback_webrtc_ice_addrs("UDP"),
                tcp: fallback_webrtc_ice_addrs("TCP"),
            }
        );
    }

    #[test]
    fn validate_client_addr_arg_checks_scheme_and_unspecified_ip() {
        for valid in [
            "auto",
            "udp://auto",
            "tcp://auto",
            "127.0.0.1:0",
            "udp://127.0.0.1:0",
            "tcp://[::1]:0",
            "udp://127.0.0.1:0,tcp://127.0.0.1:0",
        ] {
            assert_eq!(validate_webrtc_ice_client_addr_arg(valid), Ok(()));
        }

        for invalid in [
            "",
            "  ",
            "udp://",
            "http://127.0.0.1:0",
            "not-an-addr",
            "0.0.0.0:0",
            "udp://0.0.0.0:0",
            "tcp://[::]:0",
        ] {
            assert!(
                validate_webrtc_ice_client_addr_arg(invalid).is_err(),
                "expected client arg validation error for '{invalid}'"
            );
        }
    }

    #[test]
    fn benchmarking_ipv4_addr_is_not_usable_auto_candidate() {
        let ip = "198.18.0.1".parse().unwrap();
        assert!(!is_usable_auto_candidate_ip(ip));
    }

    #[test]
    fn outgoing_ice_addrs_never_pins_mux_port() {
        let concrete = ResolvedIceTransports {
            udp: IceTransportAddrs::Mux("192.168.1.10:8189".parse().unwrap()),
            tcp: IceTransportAddrs::Mux("192.168.1.10:8189".parse().unwrap()),
        };
        assert_eq!(
            outgoing_ice_addrs(&concrete),
            IceClientAddrs {
                udp: vec!["192.168.1.10:0".parse().unwrap()],
                tcp: vec!["192.168.1.10:0".parse().unwrap()],
            }
        );

        let tcp_only = ResolvedIceTransports {
            udp: IceTransportAddrs::Disabled,
            tcp: IceTransportAddrs::Mux("0.0.0.0:8189".parse().unwrap()),
        };
        let out = outgoing_ice_addrs(&tcp_only);
        assert!(out.udp.is_empty());
        assert!(!out.tcp.is_empty());
        assert!(
            out.tcp
                .iter()
                .all(|a| a.port() == 0 && !a.ip().is_unspecified())
        );
    }

    #[test]
    fn normalize_ice_external_ips_accepts_valid_wildcards_explicit_pairs_and_dedups() {
        let wildcards = normalize_webrtc_ice_external_ips(&[
            " 203.0.113.10 ".to_string(),
            "203.0.113.10".to_string(),
            "2001:0db8::0010".to_string(),
            "2001:db8::10".to_string(),
        ])
        .unwrap();
        assert_eq!(wildcards, vec!["203.0.113.10", "2001:db8::10"]);

        let explicit = normalize_webrtc_ice_external_ips(&[
            " 1.1.1.1 / 10.6.0.4 ".to_string(),
            "2.2.2.2/10.6.0.5".to_string(),
            "1.1.1.1/10.6.0.4".to_string(),
            "2001:0db8::1/fd00::1".to_string(),
        ])
        .unwrap();
        assert_eq!(
            explicit,
            vec![
                "1.1.1.1/10.6.0.4",
                "2.2.2.2/10.6.0.5",
                "2001:db8::1/fd00::1"
            ]
        );
    }

    #[test]
    fn normalize_ice_external_ips_rejects_invalid_and_conflicting_entries() {
        for bad in [
            vec!["".to_string()],
            vec!["not-an-ip".to_string()],
            vec!["203.0.113.10/".to_string()],
            vec!["203.0.113.10/10.0.0.1/extra".to_string()],
            vec!["0.0.0.0".to_string()],
            vec!["::".to_string()],
            vec!["224.0.0.1".to_string()],
            vec!["1.1.1.1/::1".to_string()],
            vec!["1.1.1.1".to_string(), "2.2.2.2".to_string()],
            vec!["1.1.1.1".to_string(), "2.2.2.2/10.0.0.1".to_string()],
            vec![
                "1.1.1.1/10.0.0.1".to_string(),
                "2.2.2.2/10.0.0.1".to_string(),
            ],
        ] {
            assert!(
                normalize_webrtc_ice_external_ips(&bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn webrtc_ice_addrs_has_udp_detects_tcp_only() {
        assert_eq!(webrtc_ice_addrs_has_udp(&[]), Ok(true));
        assert_eq!(
            webrtc_ice_addrs_has_udp(&["udp://auto".to_string()]),
            Ok(true)
        );
        assert_eq!(
            webrtc_ice_addrs_has_udp(&[
                "udp://0.0.0.0:8189".to_string(),
                "tcp://0.0.0.0:8189".to_string(),
            ]),
            Ok(true)
        );
        assert_eq!(
            webrtc_ice_addrs_has_udp(&["tcp://0.0.0.0:8189".to_string()]),
            Ok(false)
        );
    }
}
