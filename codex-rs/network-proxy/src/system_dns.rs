//! Use the OS resolver for macOS split DNS and to avoid explicit UDP port
//! binds that trigger Windows Firewall prompts during outbound lookups.

use rama_dns::DnsResolver;
use rama_net::address::Domain;
use std::io;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use tokio::net::lookup_host;

#[derive(Clone)]
pub(crate) struct SystemDnsResolver;

impl DnsResolver for SystemDnsResolver {
    type Error = io::Error;

    async fn ipv4_lookup(&self, domain: Domain) -> io::Result<Vec<Ipv4Addr>> {
        Ok(lookup_host((lookup_name(&domain), 0))
            .await?
            .filter_map(|addr| match addr.ip() {
                IpAddr::V4(ip) => Some(ip),
                IpAddr::V6(_) => None,
            })
            .collect())
    }

    async fn ipv6_lookup(&self, domain: Domain) -> io::Result<Vec<Ipv6Addr>> {
        Ok(lookup_host((lookup_name(&domain), 0))
            .await?
            .filter_map(|addr| match addr.ip() {
                IpAddr::V4(_) => None,
                IpAddr::V6(ip) => Some(ip),
            })
            .collect())
    }

    async fn txt_lookup(&self, _domain: Domain) -> io::Result<Vec<Vec<u8>>> {
        // TCP connectors only need address lookups. Do not silently fall back to
        // a resolver with different DNS routing for unsupported record types.
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the system address resolver does not support TXT lookups",
        ))
    }
}

#[cfg(windows)]
fn lookup_name(domain: &Domain) -> String {
    // Hickory queried absolute names. A Windows search suffix could turn an
    // allowed short name into a denied host after the proxy checked policy.
    format!("{}.", domain.as_str().trim_end_matches('.'))
}

#[cfg(target_os = "macos")]
fn lookup_name(domain: &Domain) -> &str {
    domain.as_str()
}

#[cfg(test)]
#[path = "system_dns_tests.rs"]
mod tests;
