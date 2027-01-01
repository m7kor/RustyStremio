use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpeedTestDisclosure {
    endpoint: url::Url,
}

fn is_private_or_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_multicast()
                || octets[0] == 0
                || (octets[0] == 100 && (64..=127).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 0 && matches!(octets[2], 0 | 2))
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
                || (segments[0..6] == [0, 0, 0, 0, 0, 0xffff]
                    && is_private_or_loopback_ip(IpAddr::V4(std::net::Ipv4Addr::new(
                        (segments[6] >> 8) as u8,
                        segments[6] as u8,
                        (segments[7] >> 8) as u8,
                        segments[7] as u8,
                    ))))
                || (segments[0] == 0x0064
                    && segments[1] == 0xff9b
                    && segments[2..6] == [0, 0, 0, 0])
        }
    }
}

fn is_public_speed_test_host(host: &str) -> bool {
    let bare = host.trim_matches(['[', ']']);
    let lower = bare.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local") {
        return false;
    }
    match bare.parse::<IpAddr>() {
        Ok(ip) => !is_private_or_loopback_ip(ip),
        Err(_) => true,
    }
}

impl SpeedTestDisclosure {
    pub fn accept(endpoint: &str) -> Result<Self, NetworkToolError> {
        let endpoint = url::Url::parse(endpoint).map_err(|_| NetworkToolError::InvalidEndpoint)?;
        if endpoint.scheme() != "https"
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            return Err(NetworkToolError::InvalidEndpoint);
        }
        let host = endpoint
            .host_str()
            .ok_or(NetworkToolError::InvalidEndpoint)?;
        if !is_public_speed_test_host(host) {
            return Err(NetworkToolError::InvalidEndpoint);
        }
        Ok(Self { endpoint })
    }

    pub fn endpoint_host(&self) -> Option<&str> {
        self.endpoint.host_str()
    }
}

pub const RECOMMENDED_LIMIT_RATIO: f64 = 0.8;

#[derive(Clone, Debug, PartialEq)]
pub struct SpeedTestResult {
    pub bytes_received: u64,
    pub elapsed: Duration,
    pub bits_per_second: f64,
    /// Time to first response byte (request start through TLS handshake and
    /// response headers), in milliseconds.
    pub latency_ms: u64,
    pub endpoint_host: String,
}

impl SpeedTestResult {
    pub fn download_mbps(&self) -> f64 {
        self.bits_per_second / 1_000_000.0
    }

    /// Safe download-manager cap derived from measured throughput. Uses 80%
    /// headroom so playback and metadata traffic are not starved by a cap
    /// equal to the line rate.
    pub fn recommended_download_limit_bps(&self) -> u64 {
        recommended_download_limit_bps(self.bits_per_second)
    }
}

pub fn recommended_download_limit_bps(bits_per_second: f64) -> u64 {
    if !bits_per_second.is_finite() || bits_per_second <= 0.0 {
        return 0;
    }
    (bits_per_second * RECOMMENDED_LIMIT_RATIO / 8.0).round() as u64
}

/// Converts a user-supplied Mbps value to bytes per second, rejecting values
/// that are negative, non-finite, or too large to represent without saturating
/// the u64 conversion.
pub(crate) fn mbps_to_bytes_per_second(mbps: f64) -> Option<u64> {
    if !mbps.is_finite() || mbps < 0.0 {
        return None;
    }
    let bytes_per_second = mbps * 1_000_000.0 / 8.0;
    if !bytes_per_second.is_finite() || bytes_per_second >= u64::MAX as f64 {
        return None;
    }
    Some(bytes_per_second.round() as u64)
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum NetworkToolError {
    #[error("speed-test endpoint is invalid")]
    InvalidEndpoint,
    #[error("speed test is unavailable")]
    Unavailable,
    #[error("speed-test response is too large")]
    ResponseTooLarge,
}

pub async fn run_speed_test(
    disclosure: SpeedTestDisclosure,
) -> Result<SpeedTestResult, NetworkToolError> {
    const MAX_BYTES: u64 = 64 * 1024 * 1024;
    let client = crate::http_clients::extended();
    let endpoint_host = disclosure.endpoint_host().unwrap_or_default().to_owned();
    let started = Instant::now();
    let mut response = client
        .get(disclosure.endpoint)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .map_err(|_| NetworkToolError::Unavailable)?;
    let latency_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    if !response.status().is_success() {
        return Err(NetworkToolError::Unavailable);
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BYTES)
    {
        return Err(NetworkToolError::ResponseTooLarge);
    }
    let body_started = Instant::now();
    let mut bytes_received = 0_u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| NetworkToolError::Unavailable)?
    {
        bytes_received = bytes_received.saturating_add(chunk.len() as u64);
        if bytes_received > MAX_BYTES {
            return Err(NetworkToolError::ResponseTooLarge);
        }
    }
    if bytes_received == 0 {
        return Err(NetworkToolError::Unavailable);
    }
    let elapsed = body_started.elapsed().max(Duration::from_millis(1));
    Ok(SpeedTestResult {
        bytes_received,
        elapsed,
        bits_per_second: bytes_received as f64 * 8.0 / elapsed.as_secs_f64(),
        latency_ms,
        endpoint_host,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disclosure_rejects_non_tls_public_endpoints() {
        assert_eq!(
            SpeedTestDisclosure::accept("http://example.com/file"),
            Err(NetworkToolError::InvalidEndpoint)
        );
        assert!(SpeedTestDisclosure::accept("https://example.com/file").is_ok());
    }

    #[test]
    fn disclosure_rejects_local_and_private_endpoints() {
        for endpoint in [
            "https://localhost/file",
            "https://api.localhost/file",
            "https://127.0.0.1/file",
            "https://[::1]/file",
            "https://10.0.0.5/file",
            "https://172.16.0.1/file",
            "https://192.168.1.20/file",
            "https://169.254.169.254/latest/meta-data",
            "https://[fd00::1]/file",
            "https://[fe80::1]/file",
            "https://[::ffff:127.0.0.1]/file",
            "https://user:pass@example.com/file",
        ] {
            assert_eq!(
                SpeedTestDisclosure::accept(endpoint),
                Err(NetworkToolError::InvalidEndpoint),
                "{endpoint} must be rejected"
            );
        }
        assert!(SpeedTestDisclosure::accept("https://8.8.8.8/file").is_ok());
        assert!(SpeedTestDisclosure::accept("https://speed.cloudflare.com/file").is_ok());
    }

    #[test]
    fn mbps_conversion_rejects_invalid_and_saturating_values() {
        assert_eq!(mbps_to_bytes_per_second(0.0), Some(0));
        assert_eq!(mbps_to_bytes_per_second(8.0), Some(1_000_000));
        assert_eq!(mbps_to_bytes_per_second(100.0), Some(12_500_000));
        assert_eq!(mbps_to_bytes_per_second(-1.0), None);
        assert_eq!(mbps_to_bytes_per_second(f64::NAN), None);
        assert_eq!(mbps_to_bytes_per_second(f64::INFINITY), None);
        assert_eq!(mbps_to_bytes_per_second(1e30), None);
    }

    #[test]
    fn recommended_limit_uses_eighty_percent_headroom() {
        // 100 Mbps measured -> 80 Mbps cap -> 10,000,000 bytes/s.
        assert_eq!(recommended_download_limit_bps(100_000_000.0), 10_000_000);
        assert_eq!(recommended_download_limit_bps(0.0), 0);
        assert_eq!(recommended_download_limit_bps(-1.0), 0);
        assert_eq!(recommended_download_limit_bps(f64::NAN), 0);
        assert_eq!(recommended_download_limit_bps(f64::INFINITY), 0);
    }
}
