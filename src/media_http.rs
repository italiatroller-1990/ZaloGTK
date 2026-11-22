//! Bounded HTTP access for media URLs supplied by messages and profile data.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    sync::OnceLock,
    time::Duration,
};

use reqwest::{header::LOCATION, redirect::Policy, Response, Url};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MAX_REDIRECTS: usize = 3;
const MAX_CONCURRENT_MEDIA_REQUESTS: usize = 8;

static MEDIA_REQUESTS: OnceLock<Arc<Semaphore>> = OnceLock::new();

pub async fn acquire() -> Result<OwnedSemaphorePermit, String> {
    MEDIA_REQUESTS
        .get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_MEDIA_REQUESTS)))
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "media request limit is closed".to_string())
}

/// Fetch a public HTTP(S) URL, pinning the request to a checked DNS result and
/// validating each redirect before following it.
pub async fn get(input: &str) -> Result<Response, String> {
    let mut url = Url::parse(input).map_err(|_| "invalid media URL".to_string())?;
    let initial_scheme = url.scheme().to_string();

    for redirect_count in 0..=MAX_REDIRECTS {
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("unsupported media URL".into());
        }
        if initial_scheme == "https" && url.scheme() != "https" {
            return Err("refusing an HTTPS downgrade redirect".into());
        }

        let host = url
            .host_str()
            .ok_or_else(|| "media URL has no host".to_string())?
            .to_string();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| "media URL has no port".to_string())?;
        let addresses: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, port)]
        } else {
            tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| "could not resolve media host".to_string())?
                .collect()
        };
        if addresses.is_empty() || addresses.iter().any(|addr| !is_public_ip(addr.ip())) {
            return Err("media URL resolves to a non-public address".into());
        }

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(Policy::none())
            .no_proxy()
            .resolve(&host, addresses[0])
            .build()
            .map_err(|error| error.without_url().to_string())?;
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;

        if response.status().is_redirection() {
            if redirect_count == MAX_REDIRECTS {
                return Err("too many media redirects".into());
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| "media redirect has no valid location".to_string())?;
            url = url
                .join(location)
                .map_err(|_| "invalid media redirect".to_string())?;
            continue;
        }

        return response
            .error_for_status()
            .map_err(|error| error.without_url().to_string());
    }

    Err("too many media redirects".into())
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_multicast()
        || a == 0
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let bytes = ip.octets();
    if bytes[..10].iter().all(|byte| *byte == 0) && bytes[10] == 0xff && bytes[11] == 0xff {
        return is_public_v4(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]));
    }
    // Accept global unicast (2000::/3), excluding documentation and transition
    // ranges that can tunnel to otherwise private IPv4 destinations.
    (bytes[0] & 0xe0 == 0x20)
        && !(bytes[0] == 0x20 && bytes[1] == 0x01 && bytes[2] == 0x0d && bytes[3] == 0xb8)
        && !(bytes[0] == 0x20 && bytes[1] == 0x01 && bytes[2] == 0 && bytes[3] == 0)
        && !(bytes[0] == 0x20 && bytes[1] == 0x02)
}
