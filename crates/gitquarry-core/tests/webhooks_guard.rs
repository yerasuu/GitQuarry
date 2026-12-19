//! Webhook destination guard, through `[webhooks]` as the config reads it and
//! a resolver that answers from a fixed list instead of DNS.

use gitquarry_core::webhooks::{AddressClass, DestinationError, DestinationPolicy, MAX_URL_LEN, Resolver};
use std::net::{IpAddr, SocketAddr};

struct Fixed(Vec<IpAddr>);

#[async_trait::async_trait]
impl Resolver for Fixed {
    async fn lookup(&self, _host: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok(self.0.clone())
    }
}

/// For literal-IP hosts, which must be checked without a lookup.
struct NoLookup;

#[async_trait::async_trait]
impl Resolver for NoLookup {
    async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
        panic!("looked up {host}");
    }
}

fn policy(toml: &str) -> DestinationPolicy {
    toml::from_str(toml).unwrap()
}

fn ips(list: &[&str]) -> Fixed {
    Fixed(list.iter().map(|ip| ip.parse().unwrap()).collect())
}

async fn resolve(policy: &DestinationPolicy, url: &str, answer: &[&str]) -> Result<Vec<SocketAddr>, DestinationError> {
    let destination = policy.validate_url(url).unwrap();
    policy.resolve(&destination, &ips(answer)).await
}

fn forbidden_class(result: Result<Vec<SocketAddr>, DestinationError>) -> AddressClass {
    match result {
        Err(DestinationError::Forbidden { class, .. }) => class,
        other => panic!("expected Forbidden, got {other:?}"),
    }
}

#[tokio::test]
async fn every_forbidden_class_is_refused_by_default() {
    let strict = DestinationPolicy::default();
    let cases = [
        ("0.0.0.0", AddressClass::Unspecified),
        ("::", AddressClass::Unspecified),
        ("127.0.0.53", AddressClass::Loopback),
        ("::1", AddressClass::Loopback),
        ("10.1.2.3", AddressClass::Private),
        ("172.31.255.1", AddressClass::Private),
        ("192.168.1.1", AddressClass::Private),
        ("fd12:3456::1", AddressClass::Private),
        ("100.64.0.1", AddressClass::SharedCgnat),
        ("169.254.1.1", AddressClass::LinkLocal),
        ("fe80::1", AddressClass::LinkLocal),
        ("224.0.0.1", AddressClass::Multicast),
        ("ff02::1", AddressClass::Multicast),
        ("255.255.255.255", AddressClass::Broadcast),
        ("203.0.113.9", AddressClass::Documentation),
        ("2001:db8::1", AddressClass::Documentation),
        ("198.19.0.1", AddressClass::Benchmarking),
        ("240.0.0.1", AddressClass::Reserved),
        ("169.254.169.254", AddressClass::Metadata),
        ("100.100.100.200", AddressClass::Metadata),
        ("192.0.0.192", AddressClass::Metadata),
        ("fd00:ec2::254", AddressClass::Metadata),
        // v6 forms that deliver to an embedded v4: mapped, compatible, NAT64,
        // 6to4, and a Teredo client (stored inverted) of 127.0.0.1.
        ("::ffff:127.0.0.1", AddressClass::Loopback),
        ("::ffff:169.254.169.254", AddressClass::Metadata),
        ("::10.0.0.1", AddressClass::Private),
        ("64:ff9b::a9fe:a9fe", AddressClass::Metadata),
        ("2002:c0a8:101::1", AddressClass::Private),
        ("2001:0:4136:e378:8000:63bf:80ff:fffe", AddressClass::Loopback),
    ];
    for (ip, class) in cases {
        let result = resolve(&strict, "https://hooks.example.com/x", &[ip]).await;
        assert_eq!(forbidden_class(result), class, "{ip}");
    }

    let public = ["93.184.216.34", "2606:4700::1111", "::ffff:8.8.8.8", "64:ff9b::808:808"];
    for ip in public {
        let addrs = resolve(&strict, "https://hooks.example.com:8443/x", &[ip])
            .await
            .unwrap();
        assert_eq!(addrs, [SocketAddr::new(ip.parse().unwrap(), 8443)], "{ip}");
    }
}

#[tokio::test]
async fn one_private_address_among_public_ones_refuses_the_destination() {
    let result = resolve(
        &DestinationPolicy::default(),
        "https://hooks.example.com/",
        &["93.184.216.34", "10.0.0.7", "2606:4700::1111"],
    )
    .await;
    match result {
        Err(DestinationError::Forbidden { address, class }) => {
            assert_eq!(address, "10.0.0.7".parse::<IpAddr>().unwrap());
            assert_eq!(class, AddressClass::Private);
        }
        other => panic!("expected Forbidden, got {other:?}"),
    }
    let empty = resolve(&DestinationPolicy::default(), "https://hooks.example.com/", &[]).await;
    assert!(matches!(empty, Err(DestinationError::NoAddresses)), "{empty:?}");
}

#[tokio::test]
async fn literal_ip_hosts_are_checked_without_a_lookup() {
    let strict = DestinationPolicy::default();
    for url in [
        "https://127.0.0.1/",
        "https://[::ffff:10.0.0.1]:8443/",
        "https://[fe80::1]/",
    ] {
        let destination = strict.validate_url(url).unwrap();
        let result = strict.resolve(&destination, &NoLookup).await;
        assert!(
            matches!(result, Err(DestinationError::Forbidden { .. })),
            "{url}: {result:?}"
        );
    }
    let destination = strict.validate_url("https://[2606:4700::1111]/hook").unwrap();
    assert_eq!(destination.host(), "2606:4700::1111");
    let addrs = strict.resolve(&destination, &NoLookup).await.unwrap();
    assert_eq!(addrs, ["[2606:4700::1111]:443".parse().unwrap()]);
}

#[tokio::test]
async fn allow_cidrs_permits_its_ranges_and_nothing_else() {
    let lab = policy(r#"allow_cidrs = ["10.20.0.0/16", "fd00:1::/32"]"#);
    for ip in ["10.20.5.5", "::ffff:10.20.5.5", "fd00:1:2::3"] {
        assert!(resolve(&lab, "https://hooks.lab/", &[ip]).await.is_ok(), "{ip}");
    }
    for ip in ["10.21.0.1", "192.168.1.1", "127.0.0.1", "fd00:2::1"] {
        forbidden_class(resolve(&lab, "https://hooks.lab/", &[ip]).await);
    }
}

#[tokio::test]
async fn allow_hosts_permits_only_the_names_it_lists() {
    let lab = policy(r#"allow_hosts = ["ci.internal"]"#);
    assert!(resolve(&lab, "https://ci.internal/hook", &["10.0.0.5"]).await.is_ok());
    assert!(resolve(&lab, "https://CI.Internal:9000/hook", &["::1"]).await.is_ok());
    forbidden_class(resolve(&lab, "https://other.internal/hook", &["10.0.0.5"]).await);
    forbidden_class(resolve(&lab, "https://ci.internal.evil.com/hook", &["10.0.0.5"]).await);
    // A trusted name still never reaches a metadata endpoint.
    let metadata = resolve(&lab, "https://ci.internal/hook", &["169.254.169.254"]).await;
    assert_eq!(forbidden_class(metadata), AddressClass::Metadata);
}

#[tokio::test]
async fn metadata_needs_its_exact_address_in_allow_cidrs() {
    let broad = policy(r#"allow_cidrs = ["169.254.0.0/16", "100.64.0.0/10", "fd00::/8"]"#);
    for ip in [
        "169.254.169.254",
        "100.100.100.200",
        "fd00:ec2::254",
        "::ffff:169.254.169.254",
    ] {
        let result = resolve(&broad, "https://hooks.example.com/", &[ip]).await;
        assert_eq!(forbidden_class(result), AddressClass::Metadata, "{ip}");
    }
    assert!(
        resolve(&broad, "https://hooks.example.com/", &["169.254.1.1"])
            .await
            .is_ok()
    );

    let exact = policy(r#"allow_cidrs = ["169.254.169.254/32"]"#);
    assert!(
        resolve(&exact, "https://hooks.example.com/", &["169.254.169.254"])
            .await
            .is_ok()
    );
    forbidden_class(resolve(&exact, "https://hooks.example.com/", &["100.100.100.200"]).await);
}

#[tokio::test]
async fn allow_http_changes_the_scheme_rule_only() {
    let strict = DestinationPolicy::default();
    assert!(matches!(
        strict.validate_url("http://hooks.example.com/"),
        Err(DestinationError::HttpNotAllowed)
    ));
    let http = policy("allow_http = true");
    let destination = http.validate_url("HTTP://hooks.example.com/x").unwrap();
    assert_eq!(destination.port(), 80);
    forbidden_class(resolve(&http, "http://hooks.example.com/", &["10.0.0.1"]).await);
    for url in [
        "ftp://hooks.example.com/",
        "hooks.example.com/x",
        "//hooks.example.com/",
    ] {
        assert!(
            matches!(http.validate_url(url), Err(DestinationError::UnsupportedScheme)),
            "{url}"
        );
    }
}

#[test]
fn a_valid_url_keeps_its_text_and_reports_host_and_port() {
    let url = "https://Hooks.Example.com:8443/p/a_th?x=1&y=%20";
    let destination = DestinationPolicy::default().validate_url(url).unwrap();
    assert_eq!(destination.url(), url);
    assert_eq!(destination.host(), "hooks.example.com");
    assert_eq!(destination.port(), 8443);
}

#[test]
fn malformed_urls_are_refused() {
    let strict = DestinationPolicy::default();
    let long = format!("https://hooks.example.com/{}", "a".repeat(MAX_URL_LEN));
    let cases = [
        ("https://user:pass@hooks.example.com/", DestinationError::Credentials),
        ("https://token@hooks.example.com/", DestinationError::Credentials),
        ("https:///path", DestinationError::MissingHost),
        ("https://:443/", DestinationError::MissingHost),
        ("https://hooks.example.com:0/", DestinationError::InvalidPort),
        ("https://hooks.example.com:65536/", DestinationError::InvalidPort),
        ("https://hooks.example.com:/", DestinationError::InvalidPort),
        ("https://hooks.example.com:+443/", DestinationError::InvalidPort),
        (long.as_str(), DestinationError::TooLong),
        ("https://hooks.example.com/\n", DestinationError::InvalidCharacter),
        ("https://hooks.example.com/a b", DestinationError::InvalidCharacter),
        ("https://hööks.example.com/", DestinationError::InvalidCharacter),
        (
            "https://hooks.example.com\\@10.0.0.1/",
            DestinationError::InvalidCharacter,
        ),
        ("https://hooks.example.com/#frag", DestinationError::Fragment),
        ("https://127.1/", DestinationError::OddIpLiteral),
        ("https://0x7f000001/", DestinationError::OddIpLiteral),
        ("https://2130706433/", DestinationError::OddIpLiteral),
        ("https://017.0.0.1/", DestinationError::OddIpLiteral),
        ("https://127.0.0.1./", DestinationError::OddIpLiteral),
        ("https://::1/", DestinationError::InvalidHost),
        ("https://[::1%25eth0]/", DestinationError::InvalidHost),
        ("https://-bad-.example.com/", DestinationError::InvalidHost),
    ];
    for (url, expected) in cases {
        match strict.validate_url(url) {
            Err(e) => assert_eq!(
                std::mem::discriminant(&e),
                std::mem::discriminant(&expected),
                "{url}: {e:?}"
            ),
            Ok(parsed) => panic!("{url} accepted as {parsed:?}"),
        }
    }
}

#[test]
fn nonsense_in_the_webhooks_table_is_refused_at_load() {
    for (toml, needle) in [
        (r#"allow_cidrs = ["10.0.0.1/8"]"#, "host bits"),
        (r#"allow_cidrs = ["10.0.0.0/33"]"#, "prefix length"),
        (r#"allow_cidrs = ["10.0.0.0/08"]"#, "prefix length"),
        (r#"allow_cidrs = ["0.0.0.0/0"]"#, "prefix length"),
        (r#"allow_cidrs = ["private"]"#, "not an address"),
        (r#"allow_cidrs = ["010.0.0.0/8"]"#, "not an address"),
        (r#"allow_hosts = ["10.0.0.1"]"#, "allow_cidrs"),
        (r#"allow_hosts = ["https://ci.internal"]"#, "not a host name"),
        ("allow_htp = true", "unknown field"),
    ] {
        let error = toml::from_str::<DestinationPolicy>(toml).unwrap_err().to_string();
        assert!(error.contains(needle), "{toml}: {error}");
    }

    let lab = policy("allow_http = true\nallow_hosts = [\"CI.internal\"]\nallow_cidrs = [\"10.0.0.0/8\", \"::1\"]");
    assert_eq!(
        lab.to_string(),
        "http allowed; allow_hosts: ci.internal; allow_cidrs: 10.0.0.0/8, ::1/128"
    );
    assert_eq!(
        DestinationPolicy::default().to_string(),
        "https only; allow_hosts: none; allow_cidrs: none"
    );
}
