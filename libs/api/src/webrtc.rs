use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub const DEFAULT_WEBRTC_ICE_UDP_ADDR: &str = "auto";
const LOOPBACK_WEBRTC_ICE_UDP_ADDR: &str = "127.0.0.1:0";
const WEBRTC_ICE_UDP_ADDRS_ENV: &str = "LIVE777_WEBRTC_ICE_UDP_ADDRS";
const WEBRTC_ICE_TCP_ADDRS_ENV: &str = "LIVE777_WEBRTC_ICE_TCP_ADDRS";
const LEGACY_WEBRTC_ICE_UDP_ADDR_ENV: &str = "LIVE777_WEBRTC_ICE_UDP_ADDR";
const LEGACY_LIVETWO_WEBRTC_ICE_UDP_ADDR_ENV: &str = "LIVETWO_WEBRTC_ICE_UDP_ADDR";

/// Resolved ICE transport configuration for one protocol (UDP or TCP).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IceTransportAddrs {
    /// Transport disabled (e.g. `ice_tcp_addrs = []`).
    Disabled,
    /// Per-connection ephemeral binds (`"auto"` or port `0`).
    PerConnection(Vec<SocketAddr>),
    /// Single shared mux bound once at startup (fixed non-zero port, e.g. `0.0.0.0:8189`).
    Mux(SocketAddr),
}

enum ClassifiedIceAddrs {
    Disabled,
    Ephemeral {
        has_auto: bool,
        explicit: Vec<SocketAddr>,
    },
    Mux(SocketAddr),
}

fn classify_ice_addrs(raw: &[String], allow_empty: bool) -> Result<ClassifiedIceAddrs, String> {
    let mut has_auto = false;
    let mut explicit_ephemeral = Vec::new();
    let mut fixed = Vec::new();
    let mut saw_token = false;

    for value in raw {
        for token in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            saw_token = true;
            if token.eq_ignore_ascii_case("auto") {
                has_auto = true;
                continue;
            }
            let addr: SocketAddr = token
                .parse()
                .map_err(|err| format!("invalid WebRTC ICE address '{token}': {err}"))?;
            if addr.port() != 0 {
                fixed.push(addr);
            } else {
                explicit_ephemeral.push(addr);
            }
        }
    }

    if !saw_token && allow_empty {
        return Ok(ClassifiedIceAddrs::Disabled);
    }

    if fixed.len() > 1 {
        return Err(format!(
            "at most one fixed-port WebRTC ICE mux address is supported per transport, got {fixed:?}"
        ));
    }
    if let Some(&mux_addr) = fixed.first() {
        if has_auto || !explicit_ephemeral.is_empty() {
            return Err(format!(
                "fixed-port WebRTC ICE mux address '{mux_addr}' cannot be mixed with ephemeral or 'auto' addresses"
            ));
        }
        return Ok(ClassifiedIceAddrs::Mux(mux_addr));
    }

    Ok(ClassifiedIceAddrs::Ephemeral {
        has_auto,
        explicit: explicit_ephemeral,
    })
}

fn expand_ephemeral_addrs(
    has_auto: bool,
    explicit: Vec<SocketAddr>,
    protocol: &str,
) -> Vec<SocketAddr> {
    let mut addrs = Vec::new();
    if has_auto {
        addrs.extend(discover_webrtc_ice_udp_addrs());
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
    addrs
}

pub fn validate_webrtc_ice_udp_addrs(configured: &[String]) -> Result<(), String> {
    classify_ice_addrs(configured, false).map(|_| ())
}

pub fn validate_webrtc_ice_tcp_addrs(configured: &[String]) -> Result<(), String> {
    classify_ice_addrs(configured, true).map(|_| ())
}

pub fn resolve_webrtc_ice_udp_transport(
    configured: Option<&[String]>,
) -> Result<IceTransportAddrs, String> {
    let raw_addrs = std::env::var(WEBRTC_ICE_UDP_ADDRS_ENV)
        .or_else(|_| std::env::var(LEGACY_WEBRTC_ICE_UDP_ADDR_ENV))
        .or_else(|_| std::env::var(LEGACY_LIVETWO_WEBRTC_ICE_UDP_ADDR_ENV))
        .ok()
        .map(|addr| vec![addr])
        .or_else(|| configured.map(ToOwned::to_owned))
        .unwrap_or_else(|| vec![DEFAULT_WEBRTC_ICE_UDP_ADDR.to_string()]);

    match classify_ice_addrs(&raw_addrs, false)? {
        ClassifiedIceAddrs::Mux(addr) => Ok(IceTransportAddrs::Mux(addr)),
        ClassifiedIceAddrs::Ephemeral { has_auto, explicit } => {
            let addrs = expand_ephemeral_addrs(has_auto, explicit, "UDP");
            let addrs = if addrs.is_empty() {
                fallback_webrtc_ice_udp_addrs()
            } else {
                addrs
            };
            Ok(IceTransportAddrs::PerConnection(addrs))
        }
        ClassifiedIceAddrs::Disabled => unreachable!("allow_empty = false"),
    }
}

pub fn resolve_webrtc_ice_tcp_transport(
    configured: Option<&[String]>,
) -> Result<IceTransportAddrs, String> {
    let raw_addrs = std::env::var(WEBRTC_ICE_TCP_ADDRS_ENV)
        .ok()
        .map(|addr| vec![addr])
        .or_else(|| configured.map(ToOwned::to_owned))
        .unwrap_or_default();

    match classify_ice_addrs(&raw_addrs, true)? {
        ClassifiedIceAddrs::Disabled => Ok(IceTransportAddrs::Disabled),
        ClassifiedIceAddrs::Mux(addr) => Ok(IceTransportAddrs::Mux(addr)),
        ClassifiedIceAddrs::Ephemeral { has_auto, explicit } => {
            let mut addrs = expand_ephemeral_addrs(has_auto, explicit, "TCP");
            if addrs.is_empty() {
                addrs = vec![
                    LOOPBACK_WEBRTC_ICE_UDP_ADDR
                        .parse()
                        .expect("loopback WebRTC ICE addr is valid"),
                ];
            }
            Ok(IceTransportAddrs::PerConnection(addrs))
        }
    }
}

/// Derive per-connection ephemeral UDP bind addresses for outgoing WebRTC
/// peers (e.g. WHEP pull sources) from the resolved server UDP transport.
pub fn outgoing_ice_udp_addrs(transport: &IceTransportAddrs) -> Vec<SocketAddr> {
    match transport {
        IceTransportAddrs::PerConnection(addrs) => addrs.clone(),
        IceTransportAddrs::Mux(addr) if !addr.ip().is_unspecified() => {
            vec![SocketAddr::new(addr.ip(), 0)]
        }
        IceTransportAddrs::Mux(_) | IceTransportAddrs::Disabled => {
            let addrs = discover_webrtc_ice_udp_addrs();
            if addrs.is_empty() {
                fallback_webrtc_ice_udp_addrs()
            } else {
                addrs
            }
        }
    }
}

pub fn resolve_webrtc_ice_udp_addrs(configured: Option<Vec<String>>) -> Vec<SocketAddr> {
    let raw_addrs = std::env::var(WEBRTC_ICE_UDP_ADDRS_ENV)
        .or_else(|_| std::env::var(LEGACY_WEBRTC_ICE_UDP_ADDR_ENV))
        .or_else(|_| std::env::var(LEGACY_LIVETWO_WEBRTC_ICE_UDP_ADDR_ENV))
        .ok()
        .map(|addr| vec![addr])
        .or(configured)
        .unwrap_or_else(|| vec![DEFAULT_WEBRTC_ICE_UDP_ADDR.to_string()]);

    let addrs = raw_addrs
        .iter()
        .flat_map(|value| value.split(','))
        .flat_map(|addr| {
            let addr = addr.trim();
            if addr.is_empty() {
                return Vec::new();
            }
            if addr.eq_ignore_ascii_case("auto") {
                return discover_webrtc_ice_udp_addrs();
            }
            let parsed = match addr.parse::<SocketAddr>() {
                Ok(addr) if addr.ip().is_unspecified() => {
                    tracing::warn!(
                        "Ignoring unspecified WebRTC ICE UDP address '{addr}': unspecified address is not suitable as an ICE candidate address"
                    );
                    None
                }
                Ok(addr) => Some(addr),
                Err(error) => {
                    tracing::warn!("Ignoring invalid WebRTC ICE UDP address '{addr}': {error}");
                    None
                }
            };
            parsed.into_iter().collect()
        })
        .collect::<Vec<_>>();

    if addrs.is_empty() {
        fallback_webrtc_ice_udp_addrs()
    } else {
        addrs
    }
}

fn discover_webrtc_ice_udp_addrs() -> Vec<SocketAddr> {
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

fn fallback_webrtc_ice_udp_addrs() -> Vec<SocketAddr> {
    tracing::warn!(
        "No non-loopback WebRTC ICE UDP address discovered; falling back to {LOOPBACK_WEBRTC_ICE_UDP_ADDR}. Remote browsers may fail unless ice_udp_addrs is configured explicitly."
    );
    vec![
        LOOPBACK_WEBRTC_ICE_UDP_ADDR
            .parse()
            .expect("loopback WebRTC ICE UDP addr is valid"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn with_clean_env(test: impl FnOnce()) {
        let _guard = ENV_LOCK.lock().unwrap();
        let old_addrs = std::env::var(WEBRTC_ICE_UDP_ADDRS_ENV).ok();
        let old_tcp_addrs = std::env::var(WEBRTC_ICE_TCP_ADDRS_ENV).ok();
        let old_addr = std::env::var(LEGACY_WEBRTC_ICE_UDP_ADDR_ENV).ok();
        let old_livetwo_addr = std::env::var(LEGACY_LIVETWO_WEBRTC_ICE_UDP_ADDR_ENV).ok();

        unsafe {
            std::env::remove_var(WEBRTC_ICE_UDP_ADDRS_ENV);
            std::env::remove_var(WEBRTC_ICE_TCP_ADDRS_ENV);
            std::env::remove_var(LEGACY_WEBRTC_ICE_UDP_ADDR_ENV);
            std::env::remove_var(LEGACY_LIVETWO_WEBRTC_ICE_UDP_ADDR_ENV);
        }

        test();

        unsafe {
            match old_addrs {
                Some(value) => std::env::set_var(WEBRTC_ICE_UDP_ADDRS_ENV, value),
                None => std::env::remove_var(WEBRTC_ICE_UDP_ADDRS_ENV),
            }
            match old_tcp_addrs {
                Some(value) => std::env::set_var(WEBRTC_ICE_TCP_ADDRS_ENV, value),
                None => std::env::remove_var(WEBRTC_ICE_TCP_ADDRS_ENV),
            }
            match old_addr {
                Some(value) => std::env::set_var(LEGACY_WEBRTC_ICE_UDP_ADDR_ENV, value),
                None => std::env::remove_var(LEGACY_WEBRTC_ICE_UDP_ADDR_ENV),
            }
            match old_livetwo_addr {
                Some(value) => std::env::set_var(LEGACY_LIVETWO_WEBRTC_ICE_UDP_ADDR_ENV, value),
                None => std::env::remove_var(LEGACY_LIVETWO_WEBRTC_ICE_UDP_ADDR_ENV),
            }
        }
    }

    #[test]
    fn defaults_to_auto_without_benchmarking_udp_addr_without_config_or_env() {
        with_clean_env(|| {
            let addrs = resolve_webrtc_ice_udp_addrs(None);
            assert!(
                addrs
                    .iter()
                    .all(|addr| !matches!(addr.ip(), IpAddr::V4(ip) if is_benchmarking_ipv4(ip))),
                "default WebRTC ICE UDP addrs must not advertise benchmarking candidates: {addrs:?}"
            );
        });
    }

    #[test]
    fn uses_configured_udp_addr_without_env() {
        with_clean_env(|| {
            assert_eq!(
                resolve_webrtc_ice_udp_addrs(Some(vec!["127.0.0.1:0".to_string()])),
                vec!["127.0.0.1:0".parse::<SocketAddr>().unwrap()]
            );
        });
    }

    #[test]
    fn env_overrides_configured_udp_addr() {
        with_clean_env(|| {
            unsafe {
                std::env::set_var(WEBRTC_ICE_UDP_ADDRS_ENV, "127.0.0.1:0");
            }

            assert_eq!(
                resolve_webrtc_ice_udp_addrs(Some(vec!["192.168.1.10:0".to_string()])),
                vec!["127.0.0.1:0".parse::<SocketAddr>().unwrap()]
            );
        });
    }

    #[test]
    fn parses_multiple_udp_addrs_from_comma_separated_env() {
        with_clean_env(|| {
            unsafe {
                std::env::set_var(WEBRTC_ICE_UDP_ADDRS_ENV, "127.0.0.1:0,192.168.1.10:0");
            }

            assert_eq!(
                resolve_webrtc_ice_udp_addrs(None),
                vec![
                    "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
                    "192.168.1.10:0".parse::<SocketAddr>().unwrap(),
                ]
            );
        });
    }

    #[test]
    fn skips_invalid_udp_addrs_and_keeps_valid_entries() {
        with_clean_env(|| {
            assert_eq!(
                resolve_webrtc_ice_udp_addrs(Some(vec![
                    "not-a-socket".to_string(),
                    "127.0.0.1:0".to_string(),
                ])),
                vec!["127.0.0.1:0".parse::<SocketAddr>().unwrap()]
            );
        });
    }

    #[test]
    fn falls_back_to_default_when_all_udp_addrs_are_invalid() {
        with_clean_env(|| {
            assert_eq!(
                resolve_webrtc_ice_udp_addrs(Some(vec!["not-a-socket".to_string()])),
                fallback_webrtc_ice_udp_addrs()
            );
        });
    }

    #[test]
    fn unspecified_ipv4_udp_addr_is_not_returned_as_candidate_addr() {
        with_clean_env(|| {
            let addrs = resolve_webrtc_ice_udp_addrs(Some(vec!["0.0.0.0:0".to_string()]));

            assert_eq!(addrs, fallback_webrtc_ice_udp_addrs());
            assert!(!addrs.iter().any(|addr| addr.ip().is_unspecified()));
        });
    }

    #[test]
    fn unspecified_ipv6_udp_addr_is_not_returned_as_candidate_addr() {
        with_clean_env(|| {
            let addrs = resolve_webrtc_ice_udp_addrs(Some(vec!["[::]:0".to_string()]));

            assert_eq!(addrs, fallback_webrtc_ice_udp_addrs());
            assert!(!addrs.iter().any(|addr| addr.ip().is_unspecified()));
        });
    }

    #[test]
    fn benchmarking_ipv4_addr_is_not_usable_auto_candidate() {
        let ip = "198.18.0.1".parse().unwrap();

        assert!(!is_usable_auto_candidate_ip(ip));
    }

    #[test]
    fn resolve_transport_fixed_port_enables_mux() {
        with_clean_env(|| {
            for addr in ["0.0.0.0:8189", "[::]:8189", "127.0.0.1:8189"] {
                let configured = [addr.to_string()];
                assert_eq!(
                    resolve_webrtc_ice_udp_transport(Some(&configured)),
                    Ok(IceTransportAddrs::Mux(addr.parse().unwrap()))
                );
                assert_eq!(
                    resolve_webrtc_ice_tcp_transport(Some(&configured)),
                    Ok(IceTransportAddrs::Mux(addr.parse().unwrap()))
                );
            }
        });
    }

    #[test]
    fn resolve_transport_ephemeral_and_disabled() {
        with_clean_env(|| {
            assert_eq!(
                resolve_webrtc_ice_udp_transport(Some(&["127.0.0.1:0".to_string()])),
                Ok(IceTransportAddrs::PerConnection(vec![
                    "127.0.0.1:0".parse().unwrap()
                ]))
            );
            assert!(matches!(
                resolve_webrtc_ice_udp_transport(Some(&["auto".to_string()])),
                Ok(IceTransportAddrs::PerConnection(addrs)) if !addrs.is_empty() && addrs.iter().all(|a| a.port() == 0)
            ));
            assert_eq!(
                resolve_webrtc_ice_tcp_transport(None),
                Ok(IceTransportAddrs::Disabled)
            );
            assert_eq!(
                resolve_webrtc_ice_tcp_transport(Some(&[])),
                Ok(IceTransportAddrs::Disabled)
            );
            assert_eq!(
                resolve_webrtc_ice_tcp_transport(Some(&["127.0.0.1:0".to_string()])),
                Ok(IceTransportAddrs::PerConnection(vec![
                    "127.0.0.1:0".parse().unwrap()
                ]))
            );
        });
    }

    #[test]
    fn validate_ice_addrs_rejects_invalid_multiple_and_mixed_entries() {
        for bad in [
            vec![":8189".to_string()],
            vec!["8189".to_string()],
            vec!["not-an-addr".to_string()],
            vec!["0.0.0.0:8189".to_string(), "0.0.0.0:8190".to_string()],
            vec!["0.0.0.0:8189".to_string(), "auto".to_string()],
            vec!["0.0.0.0:8189".to_string(), "127.0.0.1:0".to_string()],
        ] {
            assert!(
                validate_webrtc_ice_udp_addrs(&bad).is_err(),
                "expected UDP validation error for {bad:?}"
            );
            assert!(
                validate_webrtc_ice_tcp_addrs(&bad).is_err(),
                "expected TCP validation error for {bad:?}"
            );
        }
    }

    #[test]
    fn resolve_transport_respects_env_overrides() {
        with_clean_env(|| {
            unsafe {
                std::env::set_var(WEBRTC_ICE_UDP_ADDRS_ENV, "127.0.0.1:8189");
                std::env::set_var(WEBRTC_ICE_TCP_ADDRS_ENV, "127.0.0.1:8189");
            }
            assert_eq!(
                resolve_webrtc_ice_udp_transport(Some(&["auto".to_string()])),
                Ok(IceTransportAddrs::Mux("127.0.0.1:8189".parse().unwrap()))
            );
            assert_eq!(
                resolve_webrtc_ice_tcp_transport(None),
                Ok(IceTransportAddrs::Mux("127.0.0.1:8189".parse().unwrap()))
            );
        });
    }

    #[test]
    fn outgoing_ice_udp_addrs_never_pins_mux_port() {
        let concrete = IceTransportAddrs::Mux("192.168.1.10:8189".parse().unwrap());
        assert_eq!(
            outgoing_ice_udp_addrs(&concrete),
            vec!["192.168.1.10:0".parse::<SocketAddr>().unwrap()]
        );

        let wildcard = IceTransportAddrs::Mux("0.0.0.0:8189".parse().unwrap());
        let out = outgoing_ice_udp_addrs(&wildcard);
        assert!(!out.is_empty());
        assert!(
            out.iter()
                .all(|a| a.port() == 0 && !a.ip().is_unspecified())
        );
    }
}
