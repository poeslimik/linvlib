//! Shared checks for user-supplied and proxied http(s) URLs.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::error::{AppError, AppResult};

pub fn optional_http_url(value: Option<&str>) -> AppResult<Option<String>> {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.len() > 2_000 {
        return Err(AppError::BadRequest("url is too long".into()));
    }
    let url = reqwest::Url::parse(raw)
        .map_err(|_| AppError::BadRequest("url must be http(s)".into()))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(AppError::BadRequest("url must be http(s)".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::BadRequest("url must not include credentials".into()));
    }
    let host = url
        .host_str()
        .ok_or_else(|| AppError::BadRequest("url must include a host".into()))?;
    if is_blocked_hostname(host) {
        return Err(AppError::BadRequest("url host is not allowed".into()));
    }
    Ok(Some(url.to_string()))
}

pub fn sanitize_manual_request(body: &mut crate::models::ManualSeriesRequest) -> AppResult<()> {
    body.cover_url = optional_http_url(body.cover_url.as_deref())?;
    body.source_url = optional_http_url(body.source_url.as_deref())?;
    for vol in &mut body.volumes {
        vol.cover_url = optional_http_url(vol.cover_url.as_deref())?;
    }
    Ok(())
}

pub fn is_blocked_hostname(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host == "metadata"
        || host == "metadata.google.internal"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".localdomain")
        || looks_like_obfuscated_ip(&host)
    {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return !is_public_ip(ip);
    }
    // Single-label names are resolved via internal search domains.
    !host.contains('.')
}

pub fn looks_like_obfuscated_ip(host: &str) -> bool {
    if !host.is_empty() && host.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() == 4 {
        return parts.iter().any(|part| {
            part.len() > 1
                && (part.starts_with("0x")
                    || part.starts_with("0X")
                    || (part.starts_with('0') && part.chars().all(|c| c.is_ascii_digit())))
        });
    }
    false
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    if v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || v4.is_multicast()
        || o[0] == 0
        || o[0] >= 240
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
    {
        return false;
    }
    true
}

fn is_public_ipv6(v6: Ipv6Addr) -> bool {
    if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
        return false;
    }
    if let Some(v4) = v6.to_ipv4() {
        return is_public_ipv4(v4);
    }
    let segs = v6.segments();
    let unique_local = (segs[0] & 0xfe00) == 0xfc00;
    let link_local = (segs[0] & 0xffc0) == 0xfe80;
    let documentation = segs[0] == 0x2001 && segs[1] == 0x0db8;
    let teredo = segs[0] == 0x2001 && segs[1] == 0;
    let discard = segs[0] == 0x0100;
    if unique_local || link_local || documentation || teredo || discard {
        return false;
    }
    // 6to4 embeds an IPv4 address.
    if segs[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            segs[1] as u8,
            (segs[2] >> 8) as u8,
            segs[2] as u8,
        );
        return is_public_ipv4(v4);
    }
    // NAT64 well-known prefix 64:ff9b::/96.
    if segs[0] == 0x0064
        && segs[1] == 0xff9b
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            segs[6] as u8,
            (segs[7] >> 8) as u8,
            segs[7] as u8,
        );
        return is_public_ipv4(v4);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_dangerous_urls() {
        for raw in [
            "javascript:alert(1)",
            "http://127.0.0.1/x",
            "http://169.254.169.254/latest/meta-data",
            "http://10.1.2.3/a",
            "http://localhost/a",
            "https://user:pass@example.com/a",
            "http://0177.0.0.1/",
            "http://2130706433/",
            "http://metadata.google.internal/",
        ] {
            assert!(
                optional_http_url(Some(raw)).is_err(),
                "expected reject: {raw}"
            );
        }
    }

    #[test]
    fn allows_public_https_url() {
        let url = optional_http_url(Some("https://image.yes24.com/goods/1")).unwrap();
        assert!(url.unwrap().starts_with("https://image.yes24.com/"));
    }

    #[test]
    fn blocks_mapped_loopback() {
        let ip: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert!(!is_public_ip(ip));
        let link: IpAddr = "169.254.169.254".parse().unwrap();
        assert!(!is_public_ip(link));
        let cgnat: IpAddr = "100.64.0.1".parse().unwrap();
        assert!(!is_public_ip(cgnat));
        let public: IpAddr = "8.8.8.8".parse().unwrap();
        assert!(is_public_ip(public));
    }
}
