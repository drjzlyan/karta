//! Which addresses agents may open: the public internet, never this machine,
//! the home network or the tailnet.
//!
//! One gap: a rented server behind its provider's address translation doesn't
//! know its own public address, so neither does this.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use anyhow::bail;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

/// What a client may connect to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reach {
    #[default]
    Public,
    /// For tests, whose servers run on this machine.
    Anything,
}

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_documentation()
        || (a == 100 && (64..128).contains(&b)) // shared by providers, and Tailscale
        || (a, b, c) == (192, 0, 0)
        || (a == 198 && (18..20).contains(&b)) // benchmarks
        || a >= 224) // multicast, reserved, broadcast
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let v4 = |hi: u16, lo: u16| public_v4(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)));
    match s {
        // An IPv4 address in disguise: compatible, mapped, NAT64, 6to4.
        [0, 0, 0, 0, 0, 0 | 0xffff, hi, lo] | [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => v4(hi, lo),
        [0x2002, hi, lo, ..] => v4(hi, lo),
        // Teredo hides one too, and nothing needs it. Then documentation.
        [0x2001, 0 | 0xdb8, ..] => false,
        // Only this range is handed out for the public internet.
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

/// An address of this machine, and the size of the network it is in.
struct Net {
    ip: IpAddr,
    prefix: u8,
}

/// Read each time, because laptops and leases move.
fn own_nets() -> Vec<Net> {
    match if_addrs::get_if_addrs() {
        Ok(found) => found
            .into_iter()
            .map(|i| match i.addr {
                if_addrs::IfAddr::V4(a) => Net { ip: a.ip.into(), prefix: a.prefixlen },
                if_addrs::IfAddr::V6(a) => Net { ip: a.ip.into(), prefix: a.prefixlen },
            })
            .collect(),
        Err(e) => {
            tracing::warn!("can't list this machine's addresses: {e}");
            vec![]
        }
    }
}

/// This machine under a public address, which may get past its firewall, or a
/// device in the same IPv6 network, as at home. The IPv4 neighbours of a rented
/// server are other people's, so those are fine.
fn is_near(ip: IpAddr, own: &[Net]) -> bool {
    let ip = ip.to_canonical();
    own.iter().any(|n| match (n.ip, ip) {
        (IpAddr::V6(own), IpAddr::V6(ip)) => {
            let host_bits = 128 - u32::from(n.prefix.min(128));
            (own.to_bits() ^ ip.to_bits()).checked_shr(host_bits).unwrap_or(0) == 0
        }
        (own, ip) => own == ip,
    })
}

fn allowed(ip: IpAddr, reach: Reach) -> bool {
    reach == Reach::Anything || (is_public(ip) && !is_near(ip, &own_nets()))
}

fn refused(host: &str) -> anyhow::Error {
    anyhow::anyhow!("{host} is a private address; agents can't open those")
}

/// Refuse a URL that names a private address directly. Names are checked when
/// they are looked up, by [`client`].
pub fn check(url: &Url, reach: Reach) -> anyhow::Result<()> {
    let ip: IpAddr = match url.host() {
        Some(Host::Ipv4(ip)) => ip.into(),
        Some(Host::Ipv6(ip)) => ip.into(),
        _ => return Ok(()),
    };
    if !allowed(ip, reach) {
        return Err(refused(&ip.to_string()));
    }
    Ok(())
}

/// The addresses of a name that may be used.
fn keep(found: Vec<SocketAddr>, reach: Reach) -> anyhow::Result<Vec<SocketAddr>> {
    let ok: Vec<_> = found.into_iter().filter(|a| allowed(a.ip(), reach)).collect();
    if ok.is_empty() {
        bail!("only private addresses");
    }
    Ok(ok)
}

struct Resolver(Reach);

impl Resolve for Resolver {
    fn resolve(&self, name: Name) -> Resolving {
        let reach = self.0;
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            let ok = keep(found, reach).map_err(|_| refused(name.as_str()))?;
            Ok(Box::new(ok.into_iter()) as Addrs)
        })
    }
}

fn next_hop(url: &Url, hops: usize, reach: Reach) -> anyhow::Result<()> {
    if hops > 10 {
        bail!("too many redirects");
    }
    check(url, reach)
}

/// A client that connects only to what `reach` allows, redirects included. It
/// connects to the very address that was checked. Run [`check`] on the first
/// URL: an address written in a URL is never looked up.
pub fn client(reach: Reach) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .dns_resolver(std::sync::Arc::new(Resolver(reach)))
        // A proxy would look names up itself.
        .no_proxy()
        .redirect(reqwest::redirect::Policy::custom(move |hop| {
            match next_hop(hop.url(), hop.previous().len(), reach) {
                Ok(()) => hop.follow(),
                Err(e) => hop.error(e),
            }
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_private_addresses() {
        for ip in [
            "127.0.0.1",
            "127.9.9.9",
            "0.0.0.0",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "192.0.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "::",
            "::1",
            "fe80::1",
            "fd7a:115c:a1e0::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::7f00:1",
            "64:ff9b::a00:1",
            "2002:7f00:1::",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "100.63.0.1", "100.128.0.1", "172.32.0.1", "2606:4700::1111", "::ffff:1.1.1.1"]
        {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn names_are_checked_after_lookup() {
        // `keep` is what the resolver applies to every lookup.
        let mixed = ["10.0.0.1:0", "1.1.1.1:0"].map(|a| a.parse().unwrap());
        assert_eq!(keep(mixed.into(), Reach::Public).unwrap(), vec!["1.1.1.1:0".parse().unwrap()]);
        assert!(keep(vec!["10.0.0.1:0".parse().unwrap()], Reach::Public).is_err());
        let e = client(Reach::Public).build().unwrap().get("http://localhost:1/").send().await.unwrap_err();
        let e = format!("{:#}", anyhow::Error::from(e));
        assert!(e.contains("localhost is a private address"), "{e}");
    }

    #[test]
    fn addresses_in_the_url_are_checked() {
        for u in ["http://127.0.0.1/", "http://[::1]/", "http://2130706433/", "http://0x7f.1/"] {
            assert!(check(&Url::parse(u).unwrap(), Reach::Public).is_err(), "{u}");
        }
        assert!(check(&Url::parse("https://example.com/").unwrap(), Reach::Public).is_ok());
    }

    #[test]
    fn this_machines_public_addresses_are_not_public() {
        let net = |ip: &str, prefix| Net { ip: ip.parse().unwrap(), prefix };
        // A rented server, and a home where every device has a global IPv6 address.
        let own = [net("203.1.2.3", 24), net("2a01:4f8:1:2::1", 64), net("2a02::5", 128)];
        let near = |ip: &str| is_near(ip.parse().unwrap(), &own);
        assert!(near("203.1.2.3") && near("::ffff:203.1.2.3"));
        assert!(near("2a01:4f8:1:2::1") && near("2a01:4f8:1:2:abcd::9") && near("2a02::5"));
        // The neighbours of a rented IPv4 address are strangers' websites.
        assert!(!near("203.1.2.4") && !near("2a01:4f8:1:3::1") && !near("2a02::6"));
        // The real list includes at least loopback.
        assert!(own_nets().iter().any(|n| n.ip.is_loopback()));
    }

    #[test]
    fn redirects_are_checked() {
        // A redirect to a literal address never reaches the resolver.
        assert!(next_hop(&Url::parse("http://192.168.1.1/").unwrap(), 1, Reach::Public).is_err());
        assert!(next_hop(&Url::parse("https://example.com/").unwrap(), 1, Reach::Public).is_ok());
        assert!(next_hop(&Url::parse("https://example.com/").unwrap(), 11, Reach::Public).is_err());
    }
}
