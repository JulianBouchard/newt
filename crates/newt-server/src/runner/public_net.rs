//! An HTTP client for URLs that people outside the app may have written. It
//! reaches public addresses only, so nobody can point newt at a service
//! inside its own network.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;

const MAX_REDIRECTS: usize = 5;

#[derive(Debug, thiserror::Error)]
#[error("it is not at a public address")]
pub(super) struct NotPublic;

/// A client that connects to public addresses only. A URL that names an
/// address itself never reaches the resolver: check it with [`names_public`].
#[expect(
    clippy::expect_used,
    reason = "it fails only where reqwest::Client::new panics too: no TLS on this machine"
)]
pub(super) fn client() -> reqwest::Client {
    let redirects = Policy::custom(|attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if names_public(attempt.url()) {
            attempt.follow()
        } else {
            attempt.error(NotPublic)
        }
    });
    reqwest::Client::builder()
        .redirect(redirects)
        .dns_resolver(Arc::new(PublicOnly))
        .build()
        .expect("a client with TLS")
}

/// False for a URL whose host is an address that is not public.
pub(super) fn names_public(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    host.trim_matches(['[', ']'])
        .parse()
        .map_or(true, is_public)
}

#[derive(Debug)]
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| is_public(address.ip()))
                .collect();
            if found.is_empty() {
                return Err(NotPublic.into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => is_public_v6(address),
    }
}

const fn is_public_v4(address: Ipv4Addr) -> bool {
    let [first, second, third, _] = address.octets();
    let this_network = first == 0;
    let carrier_nat = first == 100 && second & 0xc0 == 64;
    let protocol_assignments = first == 192 && second == 0 && third == 0;
    let benchmarks = first == 198 && second & 0xfe == 18;
    let reserved = first >= 240;
    !(address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_multicast()
        || address.is_documentation()
        || this_network
        || carrier_nat
        || protocol_assignments
        || benchmarks
        || reserved)
}

/// Public IPv6 addresses are all in `2000::/3`; the ones that carry an IPv4
/// address are as public as that one.
fn is_public_v6(address: Ipv6Addr) -> bool {
    if let Some(v4) = address.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    match address.segments() {
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] | [0x2002, high, low, ..] => {
            let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
            is_public_v4(Ipv4Addr::new(a, b, c, d))
        }
        [0x2001, second, ..] if second < 0x200 || second == 0xdb8 => false,
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use super::*;

    fn public(url: &str) -> bool {
        names_public(&url.parse().unwrap())
    }

    #[test]
    fn an_address_inside_a_network_is_not_public() {
        for host in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "2130706433",
            "0x7f.1",
            "[::1]",
            "[::]",
            "[fc00::1]",
            "[fe80::1]",
            "[::ffff:10.0.0.1]",
            "[64:ff9b::a9fe:a9fe]",
            "[2002:7f00:1::]",
            "[2001::1]",
        ] {
            assert!(!public(&format!("http://{host}/a.png")), "{host}");
        }
        for host in [
            "example.com",
            "8.8.8.8",
            "100.128.0.1",
            "[2606:4700::1111]",
            "[64:ff9b::808:808]",
        ] {
            assert!(public(&format!("https://{host}/a.png")), "{host}");
        }
    }

    #[tokio::test]
    async fn a_name_that_resolves_inside_the_network_is_refused() {
        let error = client()
            .get("http://localhost:1/a.png")
            .send()
            .await
            .unwrap_err();
        assert!(format!("{error:?}").contains("NotPublic"), "{error:?}");
    }
}
