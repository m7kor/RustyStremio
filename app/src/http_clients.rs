use std::sync::OnceLock;
use std::time::Duration;

fn build_client(
    connect_timeout: Duration,
    request_timeout: Option<Duration>,
    user_agent: Option<&'static str>,
) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .pool_idle_timeout(Duration::from_secs(60))
        .tcp_keepalive(Duration::from_secs(30));
    if let Some(timeout) = request_timeout {
        builder = builder.timeout(timeout);
    }
    if let Some(agent) = user_agent {
        builder = builder.user_agent(agent);
    }
    builder.build().unwrap_or_else(|error| {
        tracing::warn!(%error, "could not build configured HTTP client; falling back to defaults");
        reqwest::Client::new()
    })
}

/// Shared client for general external API requests (metadata, auth, Anime4K metadata, etc.).
pub fn api() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        build_client(
            Duration::from_secs(8),
            Some(Duration::from_secs(15)),
            Some("Stremio-Native/1"),
        )
    })
}

/// Shared client for loopback embedded streaming-server control requests.
pub fn local_fast() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        build_client(
            Duration::from_secs(5),
            Some(Duration::from_secs(15)),
            Some("Stremio-Native/1"),
        )
    })
}

/// Shared client for bounded diagnostic/speed-test/subtitle/checksum fetches.
pub fn extended() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        build_client(
            Duration::from_secs(10),
            Some(Duration::from_secs(30)),
            Some("Stremio-Native/1"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pooled_clients_are_reused_as_singletons() {
        assert!(std::ptr::eq(api(), api()));
        assert!(std::ptr::eq(local_fast(), local_fast()));
        assert!(std::ptr::eq(extended(), extended()));
    }
}
