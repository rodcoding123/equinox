use crate::config::EquinoxConfig;
use qrcode::QrCode;
use qrcode::render::svg;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, UdpSocket};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteStatus {
    pub enabled: bool,
    pub listening_all_interfaces: bool,
    pub port: u16,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pin: String,
    pub lan_ip: Option<String>,
    pub tailscale_ip: Option<String>,
    pub preferred_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pair_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub qr_svg: String,
    pub ombro_notifications: bool,
    pub hint_pt: String,
}

pub fn detect_lan_ip() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if !ip.is_loopback() && ip.is_ipv4() {
        Some(ip.to_string())
    } else {
        None
    }
}

pub fn detect_tailscale_ip() -> Option<String> {
    let out = Command::new("tailscale").args(["ip", "-4"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .map(str::trim)
        .find(|l| l.starts_with("100.") && l.parse::<IpAddr>().is_ok())
        .map(String::from)
}

pub fn render_qr_svg(data: &str) -> String {
    match QrCode::new(data.as_bytes()) {
        Ok(code) => {
            let raw = code
                .render::<svg::Color>()
                .min_dimensions(180, 180)
                .max_dimensions(220, 220)
                .quiet_zone(true)
                .dark_color(svg::Color("#111111"))
                .light_color(svg::Color("#ffffff"))
                .build();
            if let Some(idx) = raw.find("<svg") {
                raw[idx..].to_string()
            } else {
                String::new()
            }
        }
        Err(_) => String::new(),
    }
}

pub fn build_remote_status(cfg: &EquinoxConfig) -> RemoteStatus {
    let tailscale_ip = detect_tailscale_ip();
    let lan_ip = detect_lan_ip();
    let port = cfg.server.port;
    let host_for_mobile = tailscale_ip
        .clone()
        .or_else(|| lan_ip.clone())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let preferred_url = format!("http://{host_for_mobile}:{port}");
    let (pin, pair_url, qr_svg) = if cfg.remote.enabled {
        let p_url = format!("{preferred_url}/?remote=1&pin={}", cfg.remote.pin);
        let svg = render_qr_svg(&p_url);
        (cfg.remote.pin.clone(), p_url, svg)
    } else {
        (String::new(), String::new(), String::new())
    };
    let listening_all = cfg.server.host == "0.0.0.0" || cfg.server.host == "::";
    let hint_pt = if !cfg.remote.enabled {
        "Ative o Acesso Remoto para parear seu iPhone ou Android por QR Code na mesma rede Wi-Fi ou via Tailscale.".to_string()
    } else if !listening_all {
        "Acesso remoto ativado! Reinicie o Equinox (ou reabra) para escutar na rede local/Tailscale — o PIN e o QR já estão prontos.".to_string()
    } else if tailscale_ip.is_some() {
        "Pronto via Tailscale privado! Escaneie o QR Code no celular para acompanhar e aprovar suas IAs de qualquer lugar.".to_string()
    } else {
        "Pronto na sua rede Wi-Fi local! Escaneie o QR Code no celular e salve na tela inicial (PWA).".to_string()
    };

    RemoteStatus {
        enabled: cfg.remote.enabled,
        listening_all_interfaces: listening_all,
        port,
        pin,
        lan_ip,
        tailscale_ip,
        preferred_url,
        pair_url,
        qr_svg,
        ombro_notifications: cfg.remote.ombro_notifications,
        hint_pt,
    }
}

pub fn generate_fresh_pin_and_token() -> (String, String) {
    let u1 = uuid::Uuid::new_v4();
    let bytes = u1.into_bytes();
    let num = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) % 1_000_000;
    let pin = format!("{num:06}");
    let token = uuid::Uuid::new_v4().simple().to_string();
    (pin, token)
}

pub fn is_loopback_host(host: Option<&str>) -> bool {
    let Some(raw) = host.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let host_only = if let Some(rest) = raw.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return false;
        };
        if !after.is_empty() && !after.starts_with(':') {
            return false;
        }
        inside.to_ascii_lowercase()
    } else if raw.matches(':').count() == 1 {
        raw.split(':').next().unwrap_or("").to_ascii_lowercase()
    } else {
        raw.to_ascii_lowercase()
    };
    matches!(host_only.as_str(), "127.0.0.1" | "localhost" | "::1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_host_parser_is_fail_closed_and_handles_ipv6_strictly() {
        assert!(!is_loopback_host(None));
        assert!(!is_loopback_host(Some("")));
        assert!(!is_loopback_host(Some("[")));
        assert!(!is_loopback_host(Some(":7420")));
        assert!(!is_loopback_host(Some("evil.com")));
        assert!(!is_loopback_host(Some("127.0.0.1.evil.com")));
        assert!(!is_loopback_host(Some("[::1]evil.com")));
        assert!(is_loopback_host(Some("127.0.0.1")));
        assert!(is_loopback_host(Some("127.0.0.1:7420")));
        assert!(is_loopback_host(Some("localhost:5173")));
        assert!(is_loopback_host(Some("[::1]:7420")));
        assert!(is_loopback_host(Some("::1")));
    }

    #[test]
    fn remote_pin_and_qr_svg_generate_cleanly() {
        let (pin, tok) = generate_fresh_pin_and_token();
        assert_eq!(pin.len(), 6);
        assert!(pin.chars().all(|c| c.is_ascii_digit()));
        assert!(tok.len() >= 16);
        let svg = render_qr_svg("http://100.64.0.10:7420/?remote=1&pin=123456");
        assert!(svg.contains("<svg"));
        assert!(svg.contains("</svg>"));
        assert!(is_loopback_host(Some("127.0.0.1:7420")));
        assert!(is_loopback_host(Some("localhost:7420")));
        assert!(!is_loopback_host(Some("100.64.0.10:7420")));
    }
}
