//! Port of `src/event-webhook.mjs`: callback URL rules, Standard Webhooks signing,
//! DNS-pinned delivery and challenge verification.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2_10::Sha256;
use subtle::ConstantTimeEq;
use url::{Host, Url};

const MAX_BODY: usize = 262_144;
const MAX_RESPONSE: usize = 16_384;

/// What a delivery needs from a subscription row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookSubscription {
    pub id: String,
    pub callback_url: String,
    pub secret: String,
    /// Accepted for five minutes after `rotated_at` (ms). The event store never sets it.
    pub previous_secret: Option<String>,
    pub rotated_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookResponse {
    pub status: u16,
    pub body: String,
}

/// Sends one event or verification payload; injected so tests never reach the network.
pub type Post = Box<dyn FnMut(&WebhookSubscription, &Value) -> Result<WebhookResponse> + Send>;

const BLOCKED_V4: [(Ipv4Addr, u32); 14] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];
const BLOCKED_V6: [(Ipv6Addr, u32); 4] = [
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
];

fn in_v4(ip: Ipv4Addr, (net, bits): (Ipv4Addr, u32)) -> bool {
    let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
    u32::from(ip) & mask == u32::from(net) & mask
}

fn in_v6(ip: Ipv6Addr, (net, bits): (Ipv6Addr, u32)) -> bool {
    let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
    u128::from(ip) & mask == u128::from(net) & mask
}

/// `publicAddress(address)`: public IPv4, or global-unicast IPv6 outside reserved ranges.
pub fn public_address(address: &str) -> bool {
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => !BLOCKED_V4.iter().any(|net| in_v4(ip, *net)),
        Ok(IpAddr::V6(ip)) => {
            in_v6(ip, (Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 0), 3))
                && !BLOCKED_V6.iter().any(|net| in_v6(ip, *net))
        }
        Err(_) => false,
    }
}

/// `callbackURL(value)`: a public HTTPS hostname on port 443, returned as the WHATWG href.
pub fn callback_url(value: &str) -> Result<String> {
    let url = Url::parse(value).map_err(|_| anyhow!("Invalid URL"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some_and(|f| !f.is_empty())
        || url.port().is_some()
        || url.as_str().len() > 2048
    {
        bail!("Invalid callback URL");
    }
    match url.host() {
        Some(Host::Domain(host))
            if host.contains('.') && !host.ends_with(".localhost") && !host.ends_with(".local") =>
        {
            Ok(url.as_str().to_owned())
        }
        _ => bail!("Public callback hostname required"),
    }
}

fn base64_lenient() -> GeneralPurpose {
    GeneralPurpose::new(
        &STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::RequireNone),
    )
}

/// `signingKey(secret)`: `whsec_` plus canonical base64 of 24 to 64 bytes.
pub fn signing_key(secret: &str) -> Result<Vec<u8>> {
    let invalid = || anyhow!("Invalid signing secret");
    let encoded = secret.strip_prefix("whsec_").ok_or_else(invalid)?;
    let unpadded = encoded.trim_end_matches('=');
    if unpadded.is_empty()
        || encoded.len() - unpadded.len() > 2
        || !unpadded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return Err(invalid());
    }
    let key = base64_lenient().decode(unpadded).map_err(|_| invalid())?;
    let canonical = base64::engine::general_purpose::STANDARD_NO_PAD.encode(&key);
    if !(24..=64).contains(&key.len()) || canonical != unpadded {
        return Err(invalid());
    }
    Ok(key)
}

/// `signedHeaders(subscription, id, body, now)`.
pub fn signed_headers(
    subscription: &WebhookSubscription,
    id: &str,
    body: &str,
    now: i64,
) -> Result<Vec<(String, String)>> {
    let timestamp = now.div_euclid(1000).to_string();
    let mut secrets = vec![subscription.secret.as_str()];
    if let (Some(previous), Some(rotated)) =
        (&subscription.previous_secret, subscription.rotated_at)
        && now - rotated < 300_000
    {
        secrets.push(previous);
    }
    let signature = secrets
        .into_iter()
        .map(|secret| {
            let mut mac = Hmac::<Sha256>::new_from_slice(&signing_key(secret)?)
                .expect("HMAC accepts any key length");
            mac.update(format!("{id}.{timestamp}.{body}").as_bytes());
            Ok(format!(
                "v1,{}",
                base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
            ))
        })
        .collect::<Result<Vec<_>>>()?
        .join(" ");
    Ok(vec![
        ("Content-Type".into(), "application/json".into()),
        ("webhook-id".into(), id.into()),
        ("webhook-timestamp".into(), timestamp),
        ("webhook-signature".into(), signature),
        ("X-MCP-Subscription-Id".into(), subscription.id.clone()),
    ])
}

pub(crate) fn random_uuid() -> String {
    uuid::Builder::from_random_bytes(rand::random())
        .into_uuid()
        .to_string()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// System DNS, in resolver order.
pub fn system_resolve(host: &str) -> std::io::Result<Vec<IpAddr>> {
    Ok((host, 443)
        .to_socket_addrs()?
        .map(|addr| addr.ip())
        .collect())
}

/// `postWebhook(subscription, payload)` with the system resolver.
pub fn post_webhook(
    subscription: &WebhookSubscription,
    payload: &Value,
) -> Result<WebhookResponse> {
    post_webhook_with(subscription, payload, &system_resolve)
}

/// Resolves at every connection and pins that address; never follows a redirect or reuses a socket.
pub fn post_webhook_with(
    subscription: &WebhookSubscription,
    payload: &Value,
    resolve: &dyn Fn(&str) -> std::io::Result<Vec<IpAddr>>,
) -> Result<WebhookResponse> {
    let url = Url::parse(&callback_url(&subscription.callback_url)?)?;
    let body = serde_json::to_string(payload)?;
    if body.len() > MAX_BODY {
        bail!("Event payload too large");
    }
    let id = match payload.get("eventId") {
        Some(Value::String(id)) if !id.is_empty() => id.clone(),
        _ => format!("verification_{}", random_uuid()),
    };
    let headers = signed_headers(subscription, &id, &body, now_ms())?;
    let failed = || anyhow!("Callback connection failed");
    let host = url.host_str().ok_or_else(failed)?.to_owned();
    let addresses = resolve(&host).map_err(|_| failed())?;
    if addresses.is_empty() || addresses.iter().any(|ip| !public_address(&ip.to_string())) {
        return Err(failed());
    }
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .resolve(&host, SocketAddr::new(addresses[0], 443))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| failed())?;
    let mut request = client.post(url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let response = request.body(body).send().map_err(|_| failed())?;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    response
        .take(MAX_RESPONSE as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| failed())?;
    if bytes.len() > MAX_RESPONSE {
        bail!("Callback response too large");
    }
    Ok(WebhookResponse {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// `verifyCallback(subscription, post)`: the endpoint must echo a fresh challenge with a 2xx.
pub fn verify_callback(subscription: &WebhookSubscription, post: &mut Post) -> Result<()> {
    let challenge = random_uuid();
    let response = post(
        subscription,
        &json!({"type": "verification", "challenge": challenge}),
    )?;
    let returned = serde_json::from_str::<Value>(&response.body)
        .ok()
        .and_then(|body| {
            body.get("challenge")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let matches = returned.is_some_and(|r| {
        r.len() == challenge.len() && bool::from(r.as_bytes().ct_eq(challenge.as_bytes()))
    });
    if !(200..300).contains(&response.status) || !matches {
        bail!("Callback verification failed");
    }
    Ok(())
}
