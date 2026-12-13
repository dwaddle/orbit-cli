use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use regex::Regex;
use reqwest::Url;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};

pub struct DocFetcher;

impl DocFetcher {
    /// Validates that `url_str` is a safe external HTTP/HTTPS URL and does not target
    /// private networks (RFC 1918), loopback, link-local, or cloud metadata endpoints.
    pub fn validate_url_safe(url_str: &str) -> Result<Url> {
        Self::resolve_and_validate_url(url_str).map(|(url, _)| url)
    }

    fn resolve_and_validate_url(url_str: &str) -> Result<(Url, Vec<SocketAddr>)> {
        let parsed = Url::parse(url_str).map_err(|e| anyhow!("Invalid URL format: {}", e))?;

        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(anyhow!(
                "SSRF Guard: Unsupported URL scheme '{}'. Only HTTP/HTTPS allowed.",
                parsed.scheme()
            ));
        }

        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(anyhow!(
                "SSRF Guard: URLs containing embedded credentials are not allowed"
            ));
        }

        let raw_host = parsed
            .host_str()
            .ok_or_else(|| anyhow!("SSRF Guard: URL is missing a valid host"))?;
        let host = raw_host.trim_start_matches('[').trim_end_matches(']');
        let port = parsed.port_or_known_default().unwrap_or(80);

        let mut resolved_addrs = Vec::new();
        if let Ok(ip) = host.parse::<IpAddr>() {
            Self::check_ip_allowed(&ip)?;
            resolved_addrs.push(SocketAddr::new(ip, port));
        } else {
            let lower_host = host.to_ascii_lowercase();
            if lower_host == "localhost"
                || lower_host.ends_with(".localhost")
                || lower_host.ends_with(".local")
                || lower_host.ends_with(".internal")
            {
                return Err(anyhow!(
                    "SSRF Guard: Access to local domain '{}' is denied",
                    host
                ));
            }

            // Fail-closed DNS resolution: reject if DNS fails or yields zero addresses
            let addrs: Vec<SocketAddr> = (host, port)
                .to_socket_addrs()
                .map_err(|e| anyhow!("SSRF Guard: DNS resolution failed for '{}': {}", host, e))?
                .collect();
            if addrs.is_empty() {
                return Err(anyhow!(
                    "SSRF Guard: DNS resolution returned no addresses for '{}'",
                    host
                ));
            }
            for addr in &addrs {
                Self::check_ip_allowed(&addr.ip())?;
            }
            resolved_addrs = addrs;
        }

        Ok((parsed, resolved_addrs))
    }

    fn check_ip_allowed(ip: &IpAddr) -> Result<()> {
        if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
            return Err(anyhow!(
                "SSRF Guard: Loopback, multicast, or unspecified IP address '{}' is blocked",
                ip
            ));
        }

        match ip {
            IpAddr::V4(ipv4) => {
                let octets = ipv4.octets();
                let is_cgnat = octets[0] == 100 && (octets[1] & 0xc0) == 64;
                let is_this_network = octets[0] == 0;
                // RFC 2544 benchmarking (198.18.0.0/15) & RFC 1112 reserved Class E (240.0.0.0/4)
                let is_benchmark = octets[0] == 198 && (octets[1] & 0xfe) == 18;
                let is_reserved_e = octets[0] >= 240;
                if ipv4.is_private()
                    || ipv4.is_link_local()
                    || ipv4.is_broadcast()
                    || is_cgnat
                    || is_this_network
                    || is_benchmark
                    || is_reserved_e
                {
                    return Err(anyhow!(
                        "SSRF Guard: Private, CGNAT, reserved, or link-local IPv4 address '{}' is blocked",
                        ipv4
                    ));
                }
            }
            IpAddr::V6(ipv6) => {
                // Covers both IPv4-mapped (::ffff:0:0/96) and IPv4-compatible (::/96)
                if let Some(v4) = ipv6.to_ipv4() {
                    return Self::check_ip_allowed(&IpAddr::V4(v4));
                }
                let seg = ipv6.segments();
                // NAT64 well-known (64:ff9b::/96) & local-use (64:ff9b:1::/48, RFC 8215)
                if seg[0] == 0x0064 && seg[1] == 0xff9b {
                    if seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0 {
                        let embedded_v4 = std::net::Ipv4Addr::new(
                            (seg[6] >> 8) as u8,
                            (seg[6] & 0xff) as u8,
                            (seg[7] >> 8) as u8,
                            (seg[7] & 0xff) as u8,
                        );
                        return Self::check_ip_allowed(&IpAddr::V4(embedded_v4));
                    }
                    if seg[2] == 1 {
                        return Err(anyhow!(
                            "SSRF Guard: Local-use NAT64 IPv6 address '{}' is blocked",
                            ipv6
                        ));
                    }
                }
                // IPv4-translated SIIT (::ffff:0:0:0/96, RFC 2765)
                let is_ipv4_translated = seg[0] == 0
                    && seg[1] == 0
                    && seg[2] == 0
                    && seg[3] == 0
                    && seg[4] == 0xffff
                    && seg[5] == 0;
                // Discard-only (100::/64, RFC 6666), benchmarking (2001:2::/48), documentation (2001:db8::/32)
                let is_discard = seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0;
                let is_benchmark_v6 = seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0;
                let is_doc_v6 = seg[0] == 0x2001 && seg[1] == 0x0db8;
                // Block 6to4 (2002::/16), Teredo (2001:0000::/32), unique-local (fc00::/7),
                // link-local (fe80::/10), and deprecated site-local (fec0::/10)
                let is_6to4 = seg[0] == 0x2002;
                let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000;
                let is_ula = (seg[0] & 0xfe00) == 0xfc00;
                let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
                let is_site_local = (seg[0] & 0xffc0) == 0xfec0;
                if is_ipv4_translated
                    || is_discard
                    || is_benchmark_v6
                    || is_doc_v6
                    || is_6to4
                    || is_teredo
                    || is_ula
                    || is_link_local
                    || is_site_local
                {
                    return Err(anyhow!(
                        "SSRF Guard: Private, reserved, transition, or link-local IPv6 address '{}' is blocked",
                        ipv6
                    ));
                }
            }
        }

        Ok(())
    }

    pub async fn fetch_and_clean(url: &str) -> Result<String> {
        const MAX_REDIRECTS: usize = 5;
        let mut current_url = url.to_string();

        for hop in 0..=MAX_REDIRECTS {
            let url_for_dns = current_url.clone();
            let (validated, resolved_addrs) =
                tokio::task::spawn_blocking(move || Self::resolve_and_validate_url(&url_for_dns))
                    .await
                    .map_err(|e| anyhow!("SSRF Guard: DNS task failed: {}", e))??;

            let mut builder = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .user_agent("Orbit-Agent/0.2.0")
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none());

            // Pin resolved addresses for every hop to prevent TTL=0 DNS rebinding
            if let Some(host_str) = validated.host_str() {
                if !resolved_addrs.is_empty() {
                    builder = builder.resolve_to_addrs(host_str, &resolved_addrs);
                }
            }

            let client = builder.build()?;
            let response = client
                .get(validated.clone())
                .send()
                .await
                .map_err(|e| anyhow!("HTTP request failed: {}", e.without_url()))?;

            if response.status().is_redirection() {
                if hop == MAX_REDIRECTS {
                    return Err(anyhow!("Too many redirects (max {})", MAX_REDIRECTS));
                }
                let loc = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("Redirect response missing valid Location header"))?;
                let next_url = validated
                    .join(loc)
                    .map_err(|e| anyhow!("Invalid redirect Location URL: {}", e))?;
                current_url = next_url.to_string();
                continue;
            }

            if !response.status().is_success() {
                return Err(anyhow!(
                    "HTTP error {} fetching host: {}",
                    response.status(),
                    validated.host_str().unwrap_or("<unknown>")
                ));
            }

            const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
            let mut bytes = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| anyhow!("Stream read error: {}", e.without_url()))?;
                let remaining = MAX_BODY_BYTES.saturating_sub(bytes.len());
                if remaining == 0 {
                    break;
                }
                if chunk.len() > remaining {
                    bytes.extend_from_slice(&chunk[..remaining]);
                    break;
                }
                bytes.extend_from_slice(&chunk);
            }

            let body = String::from_utf8_lossy(&bytes);
            return Ok(Self::clean_html_to_markdown(&body));
        }

        Err(anyhow!("Too many redirects"))
    }

    pub fn clean_html_to_markdown(html: &str) -> String {
        // Strip scripts and styles
        let re_script = Regex::new(r"(?is)<script.*?</script>").unwrap();
        let cleaned = re_script.replace_all(html, "");

        let re_style = Regex::new(r"(?is)<style.*?</style>").unwrap();
        let cleaned = re_style.replace_all(&cleaned, "");

        // Convert common block elements to newlines
        let re_blocks = Regex::new(r"(?i)</?(p|div|h[1-6]|li|tr|br/?)>").unwrap();
        let cleaned = re_blocks.replace_all(&cleaned, "\n");

        // Strip remaining HTML tags
        let re_tags = Regex::new(r"<[^>]+>").unwrap();
        let cleaned = re_tags.replace_all(&cleaned, "");

        // Decode common entities
        let cleaned = cleaned
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&nbsp;", " ");

        // Collapse multiple blank lines
        let re_whitespace = Regex::new(r"\n\s*\n\s*\n").unwrap();
        let mut final_text = re_whitespace
            .replace_all(&cleaned, "\n\n")
            .trim()
            .to_string();

        const MAX_CHARS: usize = 12000;
        if final_text.len() > MAX_CHARS {
            let truncated = crate::security::truncate_utf8(&final_text, MAX_CHARS);
            final_text = format!(
                "{}\n\n... (truncated documentation, total {} bytes)",
                truncated,
                final_text.len()
            );
        }

        final_text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_html_to_markdown() {
        let html = r#"
            <html>
                <head><style>body { color: red; }</style></head>
                <body>
                    <h1>Rust API Reference</h1>
                    <script>console.log("bad");</script>
                    <p>Functions &amp; structs for Tokio.</p>
                </body>
            </html>
        "#;

        let cleaned = DocFetcher::clean_html_to_markdown(html);
        assert!(cleaned.contains("Rust API Reference"));
        assert!(cleaned.contains("Functions & structs for Tokio."));
        assert!(!cleaned.contains("color: red"));
        assert!(!cleaned.contains("console.log"));
    }

    #[test]
    fn test_validate_url_safe_blocks_ssrf() {
        // Loopback IPv4
        assert!(DocFetcher::validate_url_safe("http://127.0.0.1:8080/admin").is_err());
        assert!(DocFetcher::validate_url_safe("http://localhost/secret").is_err());
        assert!(DocFetcher::validate_url_safe("http://my.localhost/").is_err());

        // Private IPv4 ranges
        assert!(DocFetcher::validate_url_safe("http://10.0.0.1/internal").is_err());
        assert!(DocFetcher::validate_url_safe("http://192.168.1.1/router").is_err());
        assert!(DocFetcher::validate_url_safe("http://172.16.0.5/api").is_err());

        // AWS/GCP cloud metadata link-local
        assert!(DocFetcher::validate_url_safe("http://169.254.169.254/latest/meta-data").is_err());

        // Unsupported schemes
        assert!(DocFetcher::validate_url_safe("file:///etc/passwd").is_err());
        assert!(DocFetcher::validate_url_safe("gopher://127.0.0.1").is_err());

        // IPv6 loopback, mapped IPv4 metadata, unique-local, link-local
        assert!(DocFetcher::validate_url_safe("http://[::1]:8080/admin").is_err());
        assert!(DocFetcher::validate_url_safe("http://[::ffff:127.0.0.1]/").is_err());
        assert!(
            DocFetcher::validate_url_safe("http://[::ffff:169.254.169.254]/latest/meta-data")
                .is_err()
        );
        assert!(DocFetcher::validate_url_safe("http://[fc00::1]/").is_err());
        assert!(DocFetcher::validate_url_safe("http://[fe80::1]/").is_err());
        // IPv4-compatible IPv6, NAT64, 6to4, Teredo, site-local
        assert!(DocFetcher::validate_url_safe("http://[::169.254.169.254]/latest").is_err());
        assert!(DocFetcher::validate_url_safe("http://[64:ff9b::169.254.169.254]/").is_err());
        assert!(DocFetcher::validate_url_safe("http://[2002:c000:0204::1]/").is_err());
        assert!(DocFetcher::validate_url_safe("http://[2001:0::1]/").is_err());
        assert!(DocFetcher::validate_url_safe("http://[fec0::1]/").is_err());

        // CGNAT, 0.0.0.0/8, benchmarking (198.18/15), Class E (240/4), and extra IPv6 reserved ranges
        assert!(DocFetcher::validate_url_safe("http://100.64.0.1/").is_err());
        assert!(DocFetcher::validate_url_safe("http://0.0.0.1/").is_err());
        assert!(DocFetcher::validate_url_safe("http://198.18.0.1/").is_err());
        assert!(DocFetcher::validate_url_safe("http://240.0.0.1/").is_err());
        assert!(DocFetcher::validate_url_safe("http://[64:ff9b:1::127.0.0.1]/").is_err());
        assert!(DocFetcher::validate_url_safe("http://[::ffff:0:127.0.0.1]/").is_err());
        assert!(DocFetcher::validate_url_safe("http://[100::1]/").is_err());
        assert!(DocFetcher::validate_url_safe("http://[2001:db8::1]/").is_err());

        // Valid external public IP
        assert!(DocFetcher::validate_url_safe("https://1.1.1.1/").is_ok());
    }

    #[test]
    fn test_clean_html_multibyte_truncation_safe() {
        let html = format!("<p>{}⚠️⚠️⚠️</p>", "a".repeat(11999));
        let cleaned = DocFetcher::clean_html_to_markdown(&html);
        assert!(cleaned.contains("truncated documentation"));
    }
}
