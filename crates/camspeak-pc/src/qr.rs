//! Local LAN IPv4 discovery and crisp inline SVG QR code pairing generator.

use qrcode::QrCode;
use qrcode::render::svg;
use std::net::IpAddr;

/// Returns routable private LAN IPv4 addresses sorted with primary default-route IP first.
pub fn discover_lan_ipv4s() -> Vec<String> {
    let mut ips = Vec::new();
    if let Ok(primary) = local_ip_address::local_ip() {
        if let IpAddr::V4(v4) = primary {
            if !v4.is_loopback() && !v4.is_link_local() {
                ips.push(v4.to_string());
            }
        }
    }
    if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
        for (name, ip) in ifaces {
            if let IpAddr::V4(v4) = ip {
                if v4.is_loopback() || v4.is_link_local() {
                    continue;
                }
                // Deprioritize virtual WSL / Hyper-V / Docker adapters when a real Wi-Fi/Ethernet IP exists.
                let lower = name.to_lowercase();
                if lower.contains("vethernet") || lower.contains("wsl") || lower.contains("docker") {
                    continue;
                }
                let s = v4.to_string();
                if !ips.contains(&s) {
                    ips.push(s);
                }
            }
        }
    }
    if ips.is_empty() {
        ips.push("127.0.0.1".to_string());
    }
    ips
}

/// Builds the CamSpeak QR pairing URI scanned by the Android app.
pub fn build_pairing_uri(host_ip: &str, port: u16, pin: &str, host_name: &str) -> String {
    let safe_name: String = host_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == ' ')
        .take(32)
        .collect();
    format!(
        "camspeak://pair?host={}&port={}&pin={}&name={}",
        host_ip,
        port,
        pin,
        safe_name.replace(' ', "%20")
    )
}

/// Renders a crisp minimal SVG QR code string for embedding in the PC pairing panel.
pub fn generate_pairing_qr_svg(host_ip: &str, port: u16, pin: &str, host_name: &str) -> String {
    let uri = build_pairing_uri(host_ip, port, pin, host_name);
    match QrCode::new(uri.as_bytes()) {
        Ok(code) => code
            .render::<svg::Color>()
            .min_dimensions(180, 180)
            .quiet_zone(true)
            .dark_color(svg::Color("#11161B"))
            .light_color(svg::Color("#FFFFFF"))
            .build(),
        Err(_) => "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 180 180'></svg>".to_string(),
    }
}
