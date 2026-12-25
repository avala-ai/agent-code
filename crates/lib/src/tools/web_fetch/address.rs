//! Which addresses WebFetch may connect to.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use crate::config::SecurityConfig;

/// Why a fetch was not made.
#[derive(Debug, Clone, thiserror::Error)]
pub(super) enum Refused {
    #[error("WebFetch only supports http and https URLs, not {0}")]
    Scheme(String),
    #[error(
        "{host} is at {address}, which is not a public address. To fetch from local servers, \
         set `web_fetch_allow_local = true` under [security]"
    )]
    Local { host: String, address: IpAddr },
    #[error("{host} is at {address}, which WebFetch never connects to")]
    Never { host: String, address: IpAddr },
}

/// Where an address leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Public,
    /// This machine.
    Loopback,
    /// A private or otherwise not globally routed network.
    Private,
    /// Everything else, such as link-local addresses, instance metadata
    /// services, multicast, documentation and reserved ranges: nothing a
    /// page is served from.
    Never,
}

/// Instance metadata services outside the link-local ranges.
const METADATA: [IpAddr; 3] = [
    IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)),
    IpAddr::V6(Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254)),
];

fn reach(address: IpAddr) -> Reach {
    if METADATA.contains(&address) {
        return Reach::Never;
    }
    match address {
        IpAddr::V4(v4) => reach_v4(v4),
        IpAddr::V6(v6) => reach_v6(v6),
    }
}

fn reach_v4(address: Ipv4Addr) -> Reach {
    let [a, b, c, _] = address.octets();
    match (a, b) {
        (127, _) => Reach::Loopback,
        // Connecting to the unspecified address reaches this machine.
        (0, _) if address.is_unspecified() => Reach::Loopback,
        (10, _) | (192, 168) | (172, 16..=31) | (100, 64..=127) | (198, 18..=19) => Reach::Private,
        (192, 0) if c == 0 => Reach::Private,
        (0, _) | (169, 254) | (224..=255, _) => Reach::Never,
        // Documentation ranges, and the retired 6to4 relay range.
        (192, 0) if c == 2 => Reach::Never,
        (198, 51) if c == 100 => Reach::Never,
        (203, 0) if c == 113 => Reach::Never,
        (192, 88) if c == 99 => Reach::Never,
        _ => Reach::Public,
    }
}

fn reach_v6(address: Ipv6Addr) -> Reach {
    if address.is_loopback() || address.is_unspecified() {
        return Reach::Loopback;
    }
    if let Some(v4) = embedded_v4(address) {
        return reach(IpAddr::V4(v4));
    }
    let segments = address.segments();
    match segments[0] {
        // Unique local, and the deprecated site-local range.
        0xfc00..=0xfdff | 0xfec0..=0xfeff => Reach::Private,
        // Locally assigned IPv4/IPv6 translation.
        0x64 if segments[1] == 0xff9b && segments[2] == 1 => Reach::Private,
        // Protocol assignments (2001::/23) and documentation.
        0x2001 if segments[1] < 0x200 || segments[1] == 0xdb8 => Reach::Never,
        0x3fff if segments[1] < 0x1000 => Reach::Never,
        // Global unicast is the only range that is routed publicly.
        0x2000..=0x3fff => Reach::Public,
        _ => Reach::Never,
    }
}

/// The IPv4 address a mapped, compatible, NAT64 or 6to4 address stands for.
fn embedded_v4(address: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = address.segments();
    let v4 = |high: u16, low: u16| Ipv4Addr::from((u32::from(high) << 16) | u32::from(low));
    match s {
        [0, 0, 0, 0, 0, 0 | 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
            Some(v4(high, low))
        }
        [0x2002, high, low, ..] => Some(v4(high, low)),
        _ => None,
    }
}

/// The addresses a fetch may use.
#[derive(Debug, Clone, Copy)]
pub(super) struct AddressRule {
    loopback: bool,
    private: bool,
}

impl AddressRule {
    pub(super) fn from_settings(security: &SecurityConfig) -> Self {
        Self {
            loopback: security.web_fetch_allow_local,
            private: security.web_fetch_allow_local,
        }
    }

    /// Whether requests may go through the system proxy.
    pub(super) fn allows_proxy(self) -> bool {
        self.loopback && self.private
    }

    fn check(self, host: &str, address: IpAddr) -> Result<(), Refused> {
        let host = host.to_string();
        match reach(address) {
            Reach::Public => Ok(()),
            Reach::Loopback if self.loopback => Ok(()),
            Reach::Private if self.private => Ok(()),
            Reach::Loopback | Reach::Private => Err(Refused::Local { host, address }),
            Reach::Never => Err(Refused::Never { host, address }),
        }
    }

    /// Check what can be decided from the URL alone: the scheme, and an
    /// address given in place of a name.
    pub(super) fn check_url(self, url: &reqwest::Url) -> Result<(), Refused> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Refused::Scheme(url.scheme().to_string()));
        }
        let host = url.host_str().unwrap_or_default();
        match host.trim_matches(['[', ']']).parse() {
            Ok(address) => self.check(host, address),
            Err(_) => Ok(()),
        }
    }
}

/// A resolver that fails when a name leads anywhere the rule refuses.
pub(super) struct CheckedResolver {
    rule: AddressRule,
    inner: Arc<dyn Resolve>,
}

impl CheckedResolver {
    pub(super) fn new(rule: AddressRule, inner: Arc<dyn Resolve>) -> Self {
        Self { rule, inner }
    }
}

impl Resolve for CheckedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let rule = self.rule;
        let host = name.as_str().to_string();
        let lookup = self.inner.resolve(name);
        Box::pin(async move {
            let addresses: Vec<SocketAddr> = lookup.await?.collect();
            for address in &addresses {
                rule.check(&host, address.ip())?;
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

/// The operating system's resolver.
pub(super) fn system_resolver() -> Arc<dyn Resolve> {
    struct System;
    impl Resolve for System {
        fn resolve(&self, name: Name) -> Resolving {
            Box::pin(async move {
                // Port 0 is replaced by the port of the URL.
                let addresses: Vec<SocketAddr> =
                    tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
                Ok(Box::new(addresses.into_iter()) as Addrs)
            })
        }
    }
    Arc::new(System)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ToolError;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PUBLIC_ONLY: AddressRule = AddressRule {
        loopback: false,
        private: false,
    };
    /// The default rule, except that the test server can be reached.
    const TEST_SERVER: AddressRule = AddressRule {
        loopback: true,
        private: false,
    };
    const LOCAL: AddressRule = AddressRule {
        loopback: true,
        private: true,
    };

    /// Answers from a table and records every lookup. A name listed with
    /// several answers gives them one after the other.
    struct FakeResolver {
        answers: Mutex<HashMap<String, Vec<Vec<IpAddr>>>>,
        lookups: Mutex<Vec<String>>,
    }

    impl FakeResolver {
        fn new(answers: &[(&str, &[&[&str]])]) -> Arc<Self> {
            let parse = |a: &&[&str]| a.iter().map(|ip| ip.parse().unwrap()).collect();
            Arc::new(Self {
                answers: Mutex::new(
                    answers
                        .iter()
                        .map(|(name, a)| (name.to_string(), a.iter().map(parse).collect()))
                        .collect(),
                ),
                lookups: Mutex::default(),
            })
        }
    }

    impl Resolve for FakeResolver {
        fn resolve(&self, name: Name) -> Resolving {
            let name = name.as_str().to_string();
            let answer = match self.answers.lock().unwrap().get_mut(&name) {
                Some(answers) if !answers.is_empty() => answers.remove(0),
                _ => Vec::new(),
            };
            self.lookups.lock().unwrap().push(name);
            Box::pin(async move {
                Ok(Box::new(answer.into_iter().map(|ip| SocketAddr::new(ip, 0))) as Addrs)
            })
        }
    }

    /// A loopback server that redirects `/` to `location` and answers
    /// everything else with "done".
    async fn redirecting_server(location: String) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let location = location.replace("PORT", &port.to_string());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0u8; 2048];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let head = if request[..read].starts_with(b"GET / ") {
                    format!("302 Found\r\nLocation: {location}")
                } else {
                    "200 OK".to_string()
                };
                let _ = stream
                    .write_all(
                        format!(
                            "HTTP/1.1 {head}\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone"
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        port
    }

    async fn fetch(
        rule: AddressRule,
        resolver: Arc<FakeResolver>,
        url: &str,
    ) -> Result<String, ToolError> {
        super::super::client(rule, resolver)
            .unwrap()
            .get(url)
            .send()
            .await
            .map_err(super::super::fetch_error)?
            .text()
            .await
            .map_err(super::super::fetch_error)
    }

    fn assert_refused(result: Result<String, ToolError>, what: &str) {
        assert!(
            matches!(result, Err(ToolError::PermissionDenied(_))),
            "{what}: {result:?}"
        );
    }

    #[test]
    fn addresses_are_classified() {
        for (expected, addresses) in [
            (
                Reach::Public,
                &[
                    "1.1.1.1",
                    "100.63.255.255",
                    "172.32.0.1",
                    "192.1.0.1",
                    "2606:4700::1111",
                    "::ffff:1.1.1.1",
                    "64:ff9b::101:101",
                ][..],
            ),
            (
                Reach::Loopback,
                &[
                    "127.0.0.1",
                    "127.9.9.9",
                    "0.0.0.0",
                    "::1",
                    "::",
                    "::ffff:127.0.0.1",
                ],
            ),
            (
                Reach::Private,
                &[
                    "10.0.0.1",
                    "172.16.0.1",
                    "172.31.255.255",
                    "192.168.1.1",
                    "100.64.0.1",
                    "198.18.0.1",
                    "fc00::1",
                    "fd12::1",
                    "::ffff:10.0.0.1",
                    "::10.0.0.1",
                    "64:ff9b::a00:1",
                    "64:ff9b:1::1",
                    "2002:a00:1::1",
                ],
            ),
            (
                Reach::Never,
                &[
                    "169.254.169.254",
                    "::ffff:169.254.169.254",
                    "64:ff9b::a9fe:a9fe",
                    "fe80::1",
                    "fd00:ec2::254",
                    "fd20:ce::254",
                    "100.100.100.200",
                    "::ffff:100.100.100.200",
                    "224.0.0.1",
                    "255.255.255.255",
                    "0.1.2.3",
                    "ff02::1",
                ],
            ),
        ] {
            for address in addresses {
                assert_eq!(reach(address.parse().unwrap()), expected, "{address}");
            }
        }
    }

    /// One row per range, with its first and last address where the
    /// boundary matters.
    #[test]
    fn only_global_unicast_is_public() {
        for (range, address, expected) in [
            ("ordinary IPv4", "8.8.8.8", Reach::Public),
            ("ordinary IPv6", "2606:4700::1111", Reach::Public),
            ("ordinary IPv6", "2a00:1450:4001::1", Reach::Public),
            ("192.0.2.0/24", "192.0.2.1", Reach::Never),
            ("198.51.100.0/24", "198.51.100.1", Reach::Never),
            ("203.0.113.0/24", "203.0.113.1", Reach::Never),
            ("192.88.99.0/24", "192.88.99.1", Reach::Never),
            ("beside 192.0.2.0/24", "192.0.3.1", Reach::Public),
            ("beside 198.51.100.0/24", "198.51.101.1", Reach::Public),
            ("beside 203.0.113.0/24", "203.0.114.1", Reach::Public),
            ("beside 192.88.99.0/24", "192.88.100.1", Reach::Public),
            ("2001::/23, first", "2001::1", Reach::Never),
            ("2001::/23, last", "2001:1ff:ffff::1", Reach::Never),
            ("after 2001::/23", "2001:200::1", Reach::Public),
            ("2001:db8::/32", "2001:db8::1", Reach::Never),
            ("after 2001:db8::/32", "2001:db9::1", Reach::Public),
            ("3fff::/20, first", "3fff::1", Reach::Never),
            ("3fff::/20, last", "3fff:fff::1", Reach::Never),
            ("after 3fff::/20", "3fff:1000::1", Reach::Public),
            ("before 2000::/3", "1fff::1", Reach::Never),
            ("2000::/3, first", "2000::1", Reach::Public),
            ("after 2000::/3", "4000::1", Reach::Never),
            ("100::/64", "100::1", Reach::Never),
            ("5f00::/16", "5f00::1", Reach::Never),
            ("mapped documentation", "::ffff:192.0.2.1", Reach::Never),
        ] {
            assert_eq!(
                reach(address.parse().unwrap()),
                expected,
                "{range}: {address}"
            );
        }
    }

    #[tokio::test]
    async fn names_that_lead_to_local_addresses_are_refused() {
        for address in [
            "127.0.0.1",
            "10.0.0.1",
            "::1",
            "169.254.169.254",
            "fd00:ec2::254",
        ] {
            let resolver = FakeResolver::new(&[("site.test", &[&[address]])]);
            let result = fetch(PUBLIC_ONLY, resolver, "https://site.test/").await;
            assert_refused(result, address);
        }
    }

    #[tokio::test]
    async fn one_local_answer_is_enough_to_refuse() {
        let resolver = FakeResolver::new(&[("site.test", &[&["1.1.1.1", "10.0.0.1"]])]);
        assert_refused(
            fetch(PUBLIC_ONLY, resolver, "https://site.test/").await,
            "mixed answers",
        );
    }

    #[tokio::test]
    async fn redirects_are_checked() {
        for location in [
            "http://10.0.0.1/",
            "http://[::ffff:10.0.0.1]/",
            "http://169.254.169.254/",
            "http://inner.test/",
            "ftp://start.test/",
        ] {
            let port = redirecting_server(location.to_string()).await;
            let resolver = FakeResolver::new(&[
                ("start.test", &[&["127.0.0.1"]]),
                ("inner.test", &[&["10.0.0.1"]]),
            ]);
            let result = fetch(TEST_SERVER, resolver, &format!("http://start.test:{port}/")).await;
            assert_refused(result, location);
        }
    }

    /// The second connection to a name is checked like the first, whatever
    /// the first answer was.
    #[tokio::test]
    async fn a_name_that_changes_its_answer_is_checked_again() {
        let port = redirecting_server("http://start.test:PORT/next".into()).await;
        let resolver = FakeResolver::new(&[("start.test", &[&["127.0.0.1"], &["10.0.0.1"]])]);
        let result = fetch(TEST_SERVER, resolver, &format!("http://start.test:{port}/")).await;
        assert_refused(result, "second lookup");
    }

    #[tokio::test]
    async fn each_connection_uses_the_one_lookup_that_was_checked() {
        let port = redirecting_server("http://other.test:PORT/next".into()).await;
        let resolver = FakeResolver::new(&[
            ("start.test", &[&["127.0.0.1"]]),
            ("other.test", &[&["127.0.0.1"]]),
        ]);
        let body = fetch(
            TEST_SERVER,
            resolver.clone(),
            &format!("http://start.test:{port}/"),
        )
        .await
        .unwrap();
        assert_eq!(body, "done");
        assert_eq!(
            *resolver.lookups.lock().unwrap(),
            ["start.test", "other.test"]
        );
    }

    #[test]
    fn allowing_local_servers_does_not_allow_metadata_addresses() {
        let check = |rule: AddressRule, url: &str| rule.check_url(&url.parse().unwrap());
        for url in [
            "http://127.0.0.1:3000/",
            "http://192.168.1.10/",
            "http://[::1]/",
        ] {
            assert!(check(LOCAL, url).is_ok(), "{url}");
            assert!(matches!(
                check(PUBLIC_ONLY, url),
                Err(Refused::Local { .. })
            ));
        }
        assert!(matches!(
            check(LOCAL, "http://169.254.169.254/"),
            Err(Refused::Never { .. })
        ));
    }
}
