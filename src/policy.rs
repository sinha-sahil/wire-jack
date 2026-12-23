use std::error::Error as StdError;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{redirect, ClientBuilder, Proxy, Url};
use tokio::net::lookup_host;

use crate::error::{Result, WireJackError};
use crate::request::ApiRequest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub allow_private_networks: bool,
    pub egress_proxy: Option<String>,
    pub allow_proxy: bool,
    pub allow_insecure: bool,
    pub allow_local_files: bool,
    pub max_response_bytes: Option<u64>,
    pub max_timeout_ms: Option<u64>,
    pub max_redirects: u32,
    pub max_attempts: u32,
    pub max_retry_delay_ms: Option<u64>,
}

impl Policy {
    pub fn trusted() -> Self {
        Self {
            allow_private_networks: true,
            egress_proxy: None,
            allow_proxy: true,
            allow_insecure: true,
            allow_local_files: true,
            max_response_bytes: None,
            max_timeout_ms: None,
            max_redirects: u32::MAX,
            max_attempts: u32::MAX,
            max_retry_delay_ms: None,
        }
    }

    pub fn untrusted() -> Self {
        Self {
            allow_private_networks: false,
            egress_proxy: None,
            allow_proxy: false,
            allow_insecure: false,
            allow_local_files: false,
            max_response_bytes: Some(10 * 1024 * 1024),
            max_timeout_ms: Some(30_000),
            max_redirects: 5,
            max_attempts: 3,
            max_retry_delay_ms: Some(5_000),
        }
    }

    pub fn check(&self, req: &ApiRequest) -> Result<()> {
        if req.insecure == Some(true) && !self.allow_insecure {
            return Err(blocked("insecure TLS is not allowed"));
        }
        if req.proxy.is_some() && !self.allows_request_proxy() {
            return Err(blocked("a proxy is not allowed"));
        }
        if self.allow_private_networks {
            return Ok(());
        }
        let Ok(url) = Url::parse(&req.url) else {
            return Ok(());
        };
        check_destination(&url)
    }

    fn allows_request_proxy(&self) -> bool {
        self.allow_proxy && self.allow_private_networks && self.egress_proxy.is_none()
    }

    pub(crate) async fn check_proxied_name(&self, req: &ApiRequest) -> Result<()> {
        if self.allow_private_networks || self.egress_proxy.is_none() {
            return Ok(());
        }
        let url = Url::parse(&req.url).ok();
        let Some(host) = url.as_ref().and_then(Url::domain) else {
            return Ok(());
        };
        let Ok(mut found) = lookup_host((host, 0)).await else {
            return Ok(());
        };
        if found.any(|a| is_non_public(a.ip())) {
            return Err(resolves_inside(host));
        }
        Ok(())
    }

    pub(crate) fn route(&self, client: ClientBuilder) -> Result<ClientBuilder> {
        if let Some(proxy) = &self.egress_proxy {
            return Ok(client.no_proxy().proxy(Proxy::all(proxy)?));
        }
        if self.allow_private_networks {
            return Ok(client);
        }
        Ok(client.no_proxy().dns_resolver(Arc::new(PublicResolver)))
    }

    pub(crate) fn redirect_policy(&self, follow: bool, requested: Option<u32>) -> redirect::Policy {
        if !follow {
            return redirect::Policy::none();
        }
        let max = requested.unwrap_or(10).min(self.max_redirects) as usize;
        if self.allow_private_networks {
            return redirect::Policy::limited(max);
        }
        redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= max {
                return attempt.error(blocked(format!("more than {max} redirects")));
            }
            match check_destination(attempt.url()) {
                Ok(()) => attempt.follow(),
                Err(e) => attempt.error(e),
            }
        })
    }

    pub(crate) fn timeout_ms(&self, requested: Option<u64>) -> Option<u64> {
        match (requested, self.max_timeout_ms) {
            (Some(t), Some(max)) => Some(t.min(max)),
            (None, max) => max,
            (t, None) => t,
        }
    }
}

pub fn is_non_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_v4(v4),
        IpAddr::V6(v6) => is_non_public_v6(v6),
    }
}

fn is_non_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || a >= 240
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19))
}

fn is_non_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = embedded_v4(ip) {
        return is_non_public_v4(v4);
    }
    let s = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xffc0) == 0xfec0
        || (s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8))
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001)
}

fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = ip.segments();
    let pair = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
    match s {
        [0, 0, 0, 0, 0, 0 | 0xffff, hi, lo] => Some(pair(hi, lo)),
        [0x0064, 0xff9b, 0, 0, 0, 0, hi, lo] => Some(pair(hi, lo)),
        [0x2002, hi, lo, ..] => Some(pair(hi, lo)),
        _ => None,
    }
}

fn check_destination(url: &Url) -> Result<()> {
    let Some(host) = url.host_str() else {
        return Ok(());
    };
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    let Ok(ip) = literal.parse::<IpAddr>() else {
        return Ok(());
    };
    if is_non_public(ip) {
        return Err(blocked(format!("{ip} is not a public address")));
    }
    Ok(())
}

struct PublicResolver;

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let found = lookup_host((host.as_str(), 0)).await?;
            let public: Vec<SocketAddr> = found.filter(|a| !is_non_public(a.ip())).collect();
            if public.is_empty() {
                return Err(Box::new(resolves_inside(&host)) as Box<dyn StdError + Send + Sync>);
            }
            let addrs: Addrs = Box::new(public.into_iter());
            Ok(addrs)
        })
    }
}

fn resolves_inside(host: &str) -> WireJackError {
    blocked(format!("{host} resolves to a non-public address"))
}

pub(crate) fn blocked(reason: impl Into<String>) -> WireJackError {
    WireJackError::Blocked(reason.into())
}

pub(crate) fn blocked_reason(err: &(dyn StdError + 'static)) -> Option<String> {
    let mut current = Some(err);
    while let Some(e) = current {
        if let Some(WireJackError::Blocked(reason)) = e.downcast_ref::<WireJackError>() {
            return Some(reason.clone());
        }
        current = e.source();
    }
    None
}

#[cfg(test)]
mod tests {
    use reqwest::Client;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    async fn spawn_redirect(location: String) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut [0u8; 1024]).await;
            let reply =
                format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n");
            let _ = sock.write_all(reply.as_bytes()).await;
        });
        addr
    }

    async fn follow_redirect(location: &str) -> reqwest::Result<reqwest::Response> {
        let first_hop = spawn_redirect(location.to_string()).await;
        let policy = Policy::untrusted();
        let client = policy
            .route(Client::builder().redirect(policy.redirect_policy(true, None)))
            .unwrap()
            .build()
            .unwrap();
        client.get(format!("http://{first_hop}/")).send().await
    }

    #[tokio::test]
    async fn redirects_into_the_network_are_blocked() {
        for location in [
            "http://127.0.0.1:1/",
            "http://localhost:1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:10.0.0.1]/",
        ] {
            let refused = follow_redirect(location).await.unwrap_err();
            assert!(
                blocked_reason(&refused).is_some(),
                "{location} should be blocked, got {refused:?}"
            );
        }
    }
}
