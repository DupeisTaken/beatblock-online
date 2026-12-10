use anyhow::{anyhow, Context, Result};
use igd_next::{
    aio::{
        tokio::{search_gateway, Tokio},
        Gateway,
    },
    PortMappingProtocol, SearchOptions,
};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    time::Duration,
};
use tokio::sync::RwLock;

const DEFAULT_LEASE_SECONDS: u32 = 7_200;
const FAILED_MAPPING_CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct ActivePortMapping {
    port: u16,
    gateway: Gateway<Tokio>,
}

impl ActivePortMapping {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Removes the UDP mapping directly against the already-discovered gateway
    /// without waiting for a second SSDP discovery broadcast on room exit.
    pub async fn unmap(&self) -> Result<()> {
        self.gateway
            .remove_port(PortMappingProtocol::UDP, self.port)
            .await
            .context("router rejected removal of the UPnP UDP mapping")
    }
}

#[derive(Debug, Clone)]
pub struct PortMapping {
    pub local_address: SocketAddr,
    pub external_address: Option<SocketAddr>,
    pub method: &'static str,
    pub lease_seconds: u32,
    pub public_reachable: bool,
    active: ActivePortMapping,
}

impl PortMapping {
    pub fn active_mapping(&self) -> ActivePortMapping {
        self.active.clone()
    }

    pub async fn unmap(&self) -> Result<()> {
        self.active.unmap().await
    }
}

/// Attempts standards-based router discovery and creates a temporary UDP mapping.
/// A finite lease makes a crashed runtime self-cleaning; long rooms renew by
/// calling this operation again before the lease expires.
pub async fn map_host_port(port: u16) -> Result<PortMapping> {
    let slot = RwLock::new(None);
    map_host_port_tracked(port, &slot).await
}

/// Discovers the UPnP gateway, selects the local IPv4 interface routed toward
/// `gateway.addr` (avoiding VPN tunnel interfaces), records the active mapping
/// immediately after `add_port` succeeds so outer timeouts never leak router
/// state, and validates that the reported external IP is publicly routable.
pub async fn map_host_port_tracked(
    port: u16,
    active_slot: &RwLock<Option<ActivePortMapping>>,
) -> Result<PortMapping> {
    let gateway = search_gateway(SearchOptions::default())
        .await
        .context("no UPnP Internet Gateway Device answered discovery")?;
    map_on_gateway(gateway, port, active_slot).await
}

/// Renews an active port mapping by reusing the cached gateway handle first and
/// falling back to fresh SSDP discovery if the router address changed.
pub async fn renew_host_port_tracked(
    existing: Option<ActivePortMapping>,
    port: u16,
    active_slot: &RwLock<Option<ActivePortMapping>>,
) -> Result<PortMapping> {
    if let Some(existing) = existing {
        if existing.port == port {
            if let Ok(mapping) = map_on_gateway(existing.gateway, port, active_slot).await {
                return Ok(mapping);
            }
        }
    }
    map_host_port_tracked(port, active_slot).await
}

async fn map_on_gateway(
    gateway: Gateway<Tokio>,
    port: u16,
    active_slot: &RwLock<Option<ActivePortMapping>>,
) -> Result<PortMapping> {
    let local_ip = local_ipv4_for_target(gateway.addr)?;
    let local_address = SocketAddr::new(IpAddr::V4(local_ip), port);
    gateway
        .add_port(
            PortMappingProtocol::UDP,
            port,
            local_address,
            DEFAULT_LEASE_SECONDS,
            "Beatblock Online direct host",
        )
        .await
        .context("router rejected the UPnP UDP mapping")?;
    let active = ActivePortMapping {
        port,
        gateway: gateway.clone(),
    };
    *active_slot.write().await = Some(active.clone());

    let external_ip = match gateway.get_external_ip().await {
        Ok(ip) => ip,
        Err(error) => {
            if tokio::time::timeout(FAILED_MAPPING_CLEANUP_TIMEOUT, active.unmap())
                .await
                .is_ok_and(|result| result.is_ok())
            {
                let mut guard = active_slot.write().await;
                if guard.as_ref().is_some_and(|stored| stored.port == port) {
                    *guard = None;
                }
            }
            return Err(error).context("router did not report its public address");
        }
    };

    let (external_address, method, public_reachable) = classify_external_ip(external_ip, port);
    Ok(PortMapping {
        local_address,
        external_address,
        method,
        lease_seconds: DEFAULT_LEASE_SECONDS,
        public_reachable,
        active,
    })
}

/// Determines the local IPv4 address used by the OS routing table to reach the
/// discovered gateway without transmitting any UDP packet.
fn local_ipv4_for_target(target: SocketAddr) -> Result<Ipv4Addr> {
    if !target.is_ipv4() {
        return Err(anyhow!(
            "automatic router mapping currently requires an IPv4 gateway"
        ));
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .context("bind UDP probe socket for router interface discovery")?;
    socket
        .connect(target)
        .context("determine local IPv4 interface for UPnP gateway")?;
    match socket.local_addr()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Ok(ip),
        _ => Err(anyhow!("automatic router mapping currently requires IPv4")),
    }
}

fn is_cgnat_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    // RFC 6598 Shared Address Space: 100.64.0.0/10
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 64
}

pub fn is_globally_routable_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_this_network = octets[0] == 0;
    let is_benchmarking = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    let is_ietf_protocol = octets[0] == 192 && octets[1] == 0 && octets[2] == 0;
    let is_reserved = octets[0] >= 240;
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_private()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && !ip.is_multicast()
        && !ip.is_documentation()
        && !is_cgnat_ipv4(ip)
        && !is_this_network
        && !is_benchmarking
        && !is_ietf_protocol
        && !is_reserved
}

fn classify_external_ip(
    external_ip: IpAddr,
    port: u16,
) -> (Option<SocketAddr>, &'static str, bool) {
    match external_ip {
        IpAddr::V4(v4) if is_globally_routable_ipv4(v4) => (
            Some(SocketAddr::new(IpAddr::V4(v4), port)),
            "UPnP IGD",
            true,
        ),
        IpAddr::V4(v4) if is_cgnat_ipv4(v4) => (
            None,
            "CGNAT / double NAT detected (UPnP WAN IP is carrier-grade NAT)",
            false,
        ),
        _ => (
            None,
            "CGNAT / double NAT detected (UPnP WAN IP is not publicly routable)",
            false,
        ),
    }
}

/// Best-effort fallback counterpart to `map_host_port` when no cached gateway
/// handle is available. Prefer `ActivePortMapping::unmap` on orderly room exits.
pub async fn unmap_host_port(port: u16) -> Result<()> {
    let gateway = search_gateway(SearchOptions::default())
        .await
        .context("no UPnP Internet Gateway Device answered cleanup discovery")?;
    gateway
        .remove_port(PortMappingProtocol::UDP, port)
        .await
        .context("router rejected removal of the UPnP UDP mapping")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_interface_probe_resolves_loopback_target_as_ipv4() {
        let local = local_ipv4_for_target("127.0.0.1:1900".parse().unwrap()).unwrap();
        assert_eq!(local, Ipv4Addr::LOCALHOST);
        assert!(local_ipv4_for_target("[::1]:1900".parse().unwrap()).is_err());
    }

    #[test]
    fn external_ip_validation_rejects_private_cgnat_loopback_and_unspecified_addresses() {
        for non_public in [
            "0.0.0.0",
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "169.254.1.1",
            "224.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "240.0.0.1",
        ] {
            let ip: IpAddr = non_public.parse().unwrap();
            let (address, method, reachable) = classify_external_ip(ip, 32145);
            assert!(
                address.is_none(),
                "{non_public} must not be treated as public"
            );
            assert!(
                !reachable,
                "{non_public} must not report public reachability"
            );
            assert!(
                method.contains("CGNAT") || method.contains("double NAT"),
                "{non_public} should report CGNAT/double-NAT status, got {method}"
            );
        }

        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
        ] {
            let ip: IpAddr = public.parse().unwrap();
            let (address, method, reachable) = classify_external_ip(ip, 32145);
            assert_eq!(address, Some(SocketAddr::new(ip, 32145)));
            assert_eq!(method, "UPnP IGD");
            assert!(reachable);
        }
    }
}
