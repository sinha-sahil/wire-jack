use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::net::TcpListener;
use wire_jack::{
    execute, execute_with, is_non_public, ApiRequest, ApiResponse, Policy, WireJackError,
};

mod common;

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn get(url: String) -> ApiRequest {
    ApiRequest {
        url,
        ..Default::default()
    }
}

fn local_ok() -> Policy {
    Policy {
        allow_private_networks: true,
        ..Policy::untrusted()
    }
}

fn assert_blocked(result: wire_jack::Result<ApiResponse>) {
    match result {
        Err(WireJackError::Blocked(_)) => {}
        other => panic!("expected Blocked, got {other:?}"),
    }
}

async fn spawn_tripwire() -> (SocketAddr, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hit = Arc::new(AtomicBool::new(false));
    let flag = hit.clone();
    tokio::spawn(async move {
        if listener.accept().await.is_ok() {
            flag.store(true, Ordering::SeqCst);
        }
    });
    (addr, hit)
}

async fn assert_untouched(hit: &AtomicBool) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!hit.load(Ordering::SeqCst), "a connection was opened");
}

#[test]
fn non_public_ipv4_ranges_are_flagged() {
    for s in [
        "0.0.0.0",
        "10.1.2.3",
        "100.64.0.1",
        "100.100.100.200",
        "127.0.0.1",
        "169.254.169.254",
        "169.254.170.2",
        "172.16.0.1",
        "192.0.0.192",
        "192.0.2.1",
        "192.168.1.1",
        "198.18.0.1",
        "224.0.0.1",
        "240.0.0.1",
        "255.255.255.255",
    ] {
        assert!(is_non_public(ip(s)), "{s} should be non-public");
    }
}

#[test]
fn public_ipv4_passes() {
    for s in ["1.1.1.1", "8.8.8.8", "93.184.216.34", "100.128.0.1"] {
        assert!(!is_non_public(ip(s)), "{s} should be public");
    }
}

#[test]
fn non_public_ipv6_and_embedded_ipv4_are_flagged() {
    for s in [
        "::",
        "::1",
        "fe80::1",
        "fc00::1",
        "fd12:3456::1",
        "fec0::1",
        "ff02::1",
        "2001:db8::1",
        "2001::1",
        "100::1",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b:1::1",
        "2002:a9fe:a9fe::1",
    ] {
        assert!(is_non_public(ip(s)), "{s} should be non-public");
    }
}

#[test]
fn public_ipv6_passes() {
    for s in [
        "2606:4700:4700::1111",
        "2001:4860:4860::8888",
        "::ffff:8.8.8.8",
    ] {
        assert!(!is_non_public(ip(s)), "{s} should be public");
    }
}

#[test]
fn check_rejects_metadata_and_private_literals() {
    let policy = Policy::untrusted();
    for url in [
        "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
        "http://[fd00:ec2::254]/latest/meta-data/",
        "http://100.100.100.200/latest/meta-data/",
        "http://[::ffff:a9fe:a9fe]/",
    ] {
        assert!(
            matches!(
                policy.check(&get(url.to_string())),
                Err(WireJackError::Blocked(_))
            ),
            "{url} should be blocked"
        );
    }
    assert!(policy.check(&get("https://example.com/".into())).is_ok());
}

#[test]
fn trusted_check_allows_everything() {
    let mut req = get("http://169.254.169.254/".into());
    req.proxy = Some("http://127.0.0.1:8080".into());
    req.insecure = Some(true);
    assert!(Policy::trusted().check(&req).is_ok());
}

#[tokio::test]
async fn untrusted_blocks_loopback_without_connecting() {
    let (addr, hit) = spawn_tripwire().await;
    assert_blocked(execute_with(&get(format!("http://{addr}/")), &Policy::untrusted()).await);
    assert_untouched(&hit).await;
}

#[tokio::test]
async fn untrusted_blocks_encoded_loopback_literals() {
    let (addr, hit) = spawn_tripwire().await;
    let port = addr.port();
    for host in [
        "2130706433",
        "0x7f000001",
        "0177.0.0.1",
        "[::ffff:127.0.0.1]",
    ] {
        let req = get(format!("http://{host}:{port}/"));
        assert_blocked(execute_with(&req, &Policy::untrusted()).await);
    }
    assert_untouched(&hit).await;
}

#[tokio::test]
async fn untrusted_blocks_names_resolving_to_loopback() {
    let (addr, hit) = spawn_tripwire().await;
    let req = get(format!("http://localhost:{}/", addr.port()));
    assert_blocked(execute_with(&req, &Policy::untrusted()).await);
    assert_untouched(&hit).await;
}

#[tokio::test]
async fn untrusted_blocks_proxy_and_insecure() {
    let mut proxied = get("https://example.com/".into());
    proxied.proxy = Some("http://127.0.0.1:8080".into());
    assert_blocked(execute_with(&proxied, &Policy::untrusted()).await);

    let mut insecure = get("https://example.com/".into());
    insecure.insecure = Some(true);
    assert_blocked(execute_with(&insecure, &Policy::untrusted()).await);
}

#[tokio::test]
async fn proxy_is_blocked_whenever_private_networks_are() {
    let policy = Policy {
        allow_proxy: true,
        ..Policy::untrusted()
    };
    let mut req = get("https://example.com/".into());
    req.proxy = Some("http://203.0.113.10:3128".into());
    assert_blocked(execute_with(&req, &policy).await);
}

fn behind(proxy: SocketAddr) -> Policy {
    Policy {
        egress_proxy: Some(format!("http://{proxy}")),
        ..Policy::untrusted()
    }
}

#[tokio::test]
async fn egress_proxy_carries_the_request_and_resolves_the_name() {
    let proxy = common::spawn_echo().await;
    let req = get("http://shop.invalid/orders".into());
    let resp = execute_with(&req, &behind(proxy)).await.unwrap();
    assert_eq!(
        resp.body_json.unwrap()["path"],
        json!("http://shop.invalid/orders")
    );
}

#[tokio::test]
async fn egress_proxy_never_sees_a_private_destination() {
    let (proxy, hit) = spawn_tripwire().await;
    for url in [
        "http://127.0.0.1/",
        "http://169.254.169.254/latest/meta-data/",
        "http://localhost/",
    ] {
        assert_blocked(execute_with(&get(url.into()), &behind(proxy)).await);
    }
    assert_untouched(&hit).await;
}

#[tokio::test]
async fn egress_proxy_cannot_be_replaced_by_the_request() {
    let (addr, hit) = spawn_tripwire().await;
    let policy = Policy {
        egress_proxy: Some("http://127.0.0.1:1".into()),
        ..Policy::trusted()
    };
    let mut req = get("http://shop.invalid/".into());
    req.proxy = Some(format!("http://{addr}"));
    assert_blocked(execute_with(&req, &policy).await);
    assert_untouched(&hit).await;
}

#[tokio::test]
async fn untrusted_blocks_local_file_parts_before_sending() {
    let (addr, hit) = spawn_tripwire().await;
    let req = ApiRequest {
        url: format!("http://{addr}/upload"),
        method: "POST".into(),
        headers: BTreeMap::from([("Content-Type".into(), "multipart/form-data".into())]),
        body: Some(json!({ "f": { "$file": "/etc/hosts" } })),
        ..Default::default()
    };
    assert_blocked(execute_with(&req, &local_ok()).await);
    assert_untouched(&hit).await;
}

#[tokio::test]
async fn response_larger_than_cap_is_blocked() {
    let addr = common::spawn_echo().await;
    let policy = Policy {
        max_response_bytes: Some(16),
        ..local_ok()
    };
    assert_blocked(execute_with(&get(format!("http://{addr}/echo")), &policy).await);
}

#[tokio::test]
async fn response_within_cap_is_returned() {
    let addr = common::spawn_echo().await;
    let resp = execute_with(&get(format!("http://{addr}/text")), &local_ok())
        .await
        .unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body_text.as_deref(), Some("hello world"));
}

#[tokio::test]
async fn default_execute_is_unchanged() {
    let addr = common::spawn_echo().await;
    let resp = execute(&get(format!("http://{addr}/text"))).await.unwrap();
    assert_eq!(resp.status, 200);
}
