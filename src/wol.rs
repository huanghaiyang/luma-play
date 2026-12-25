//! Wake-on-LAN (网络唤醒 / WoL): magic packet encoding, UDP sending and local adapter discovery.
//!
//! A magic packet is 6 bytes of `0xFF` followed by the target NIC MAC repeated 16 times
//! (102 bytes), optionally trailed by a 4- or 6-byte SecureOn password.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub const DEFAULT_WOL_PORT: u16 = 9;
pub const DEFAULT_WOL_BROADCAST: &str = "255.255.255.255";
pub const DEFAULT_WOL_REPEAT: u8 = 3;

static LAST_WAKE: Mutex<Option<Value>> = Mutex::new(None);

/// A local IPv4-capable network adapter usable as the source for a Wake-on-LAN packet.
#[derive(Debug, Clone)]
pub struct LocalAdapter {
    pub name: String,
    pub description: String,
    pub mac: String,
    pub ipv4: Vec<String>,
    /// Subnet-directed broadcast addresses derived from IP + netmask.
    pub broadcast: Vec<String>,
    pub gateway: Vec<String>,
}

impl LocalAdapter {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "mac": self.mac,
            "ipv4": self.ipv4,
            "broadcast": self.broadcast,
            "gateway": self.gateway,
        })
    }
}

/// Parses `AA:BB:CC:DD:EE:FF`, `AA-BB-CC-DD-EE-FF`, `AABB.CCDD.EEFF` or bare 12 hex digits.
pub fn parse_mac(input: &str) -> Result<[u8; 6], String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("请输入网卡 MAC 地址（例如 AA:BB:CC:DD:EE:FF）".to_string());
    }
    let hex: String = trimmed
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.' | '_' | ' '))
        .collect();
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("无效的 MAC 地址：{trimmed}（应为 12 位十六进制，例如 AA:BB:CC:DD:EE:FF）"));
    }
    let mut mac = [0u8; 6];
    for (i, slot) in mac.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("无效的 MAC 地址：{trimmed}"))?;
    }
    Ok(mac)
}

pub fn format_mac(mac: [u8; 6]) -> String {
    mac.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// Parses an optional SecureOn password (4 or 6 bytes, supplied as 8/12 hex digits).
pub fn parse_password(input: &str) -> Result<Option<Vec<u8>>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let hex: String = trimmed
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.' | ' '))
        .collect();
    if (hex.len() != 8 && hex.len() != 12) || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("SecureOn 密码需为 4 或 6 字节（8 或 12 位十六进制，例如 A1B2C3D4）".to_string());
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        let b = u8::from_str_radix(&hex[i..i + 2], 16)
            .map_err(|_| "SecureOn 密码包含无效的十六进制字符".to_string())?;
        out.push(b);
    }
    Ok(Some(out))
}

/// 6 × `0xFF` + 16 × MAC (+ optional 4/6-byte SecureOn password).
pub fn magic_packet(mac: [u8; 6], password: Option<&[u8]>) -> Vec<u8> {
    let pw_len = password.map(|p| p.len()).unwrap_or(0);
    let mut pkt = Vec::with_capacity(102 + pw_len);
    pkt.extend_from_slice(&[0xFF; 6]);
    for _ in 0..16 {
        pkt.extend_from_slice(&mac);
    }
    if let Some(pw) = password {
        pkt.extend_from_slice(pw);
    }
    pkt
}

pub fn parse_broadcast(input: Option<&str>) -> Result<Ipv4Addr, String> {
    match input.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(Ipv4Addr::BROADCAST),
        Some(s) => s
            .parse::<Ipv4Addr>()
            .map_err(|_| format!("无效的广播地址：{s}（应为 IPv4 地址，例如 192.168.1.255 或 255.255.255.255）")),
    }
}

pub fn parse_port(input: Option<u16>) -> Result<u16, String> {
    match input {
        None => Ok(DEFAULT_WOL_PORT),
        Some(0) => Err("端口必须在 1–65535 之间".to_string()),
        Some(p) => Ok(p),
    }
}

pub struct WakeReport {
    pub mac: String,
    pub broadcast: String,
    pub port: u16,
    pub packet_bytes: usize,
    pub packets_sent: u8,
    pub secure_on: bool,
}

impl WakeReport {
    pub fn to_json(&self) -> Value {
        json!({
            "ok": true,
            "mac": self.mac,
            "broadcast": self.broadcast,
            "port": self.port,
            "packet_bytes": self.packet_bytes,
            "packets_sent": self.packets_sent,
            "secure_on": self.secure_on,
        })
    }
}

/// Sends `repeat` copies (clamped to 1–10) of the magic packet over UDP.
pub fn send_wake(
    mac: [u8; 6],
    broadcast: Ipv4Addr,
    port: u16,
    password: Option<&[u8]>,
    repeat: u8,
) -> Result<WakeReport, String> {
    let packet = magic_packet(mac, password);
    // Bind on the default interface; broadcast flag covers 255.255.255.255, subnet-directed
    // broadcasts and unicast targets alike.
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("创建 UDP 套接字失败：{e}"))?;
    socket
        .set_broadcast(true)
        .map_err(|e| format!("启用 UDP 广播失败：{e}"))?;
    let target = SocketAddrV4::new(broadcast, port);
    let count = repeat.clamp(1, 10);
    for i in 0..count {
        socket
            .send_to(&packet, target)
            .map_err(|e| format!("发送魔术包到 {target} 失败：{e}"))?;
        if i + 1 < count {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    Ok(WakeReport {
        mac: format_mac(mac),
        broadcast: broadcast.to_string(),
        port,
        packet_bytes: packet.len(),
        packets_sent: count,
        secure_on: password.is_some(),
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Sends and remembers the last wake attempt for `GET /api/wol`.
pub fn wake_and_record(
    mac: [u8; 6],
    broadcast: Ipv4Addr,
    port: u16,
    password: Option<&[u8]>,
    repeat: u8,
) -> Result<WakeReport, String> {
    let report = send_wake(mac, broadcast, port, password, repeat)?;
    let mut last = json!(report.to_json());
    if let Some(obj) = last.as_object_mut() {
        obj.insert("at_ms".to_string(), json!(now_ms()));
    }
    if let Ok(mut guard) = LAST_WAKE.lock() {
        *guard = Some(last);
    }
    Ok(report)
}

pub fn last_wake_json() -> Value {
    LAST_WAKE
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or(Value::Null)
}

pub fn info_json() -> Value {
    let adapters: Vec<Value> = local_adapters().iter().map(LocalAdapter::to_json).collect();
    json!({
        "ok": true,
        "default_port": DEFAULT_WOL_PORT,
        "default_broadcast": DEFAULT_WOL_BROADCAST,
        "default_repeat": DEFAULT_WOL_REPEAT,
        "adapters": adapters,
        "last": last_wake_json(),
        "hint": "目标电脑需在 BIOS/UEFI 与网卡驱动中启用 Wake-on-LAN（魔术包唤醒），并与本机处于同一局域网（或路由器允许子网定向广播）。",
    })
}

/// CLI entry for `--wol`: parse, send, return a human-readable summary.
pub fn run_cli_wake(
    mac_input: &str,
    broadcast: Option<&str>,
    port: Option<u16>,
    password: Option<&str>,
) -> Result<String, String> {
    let mac = parse_mac(mac_input)?;
    let broadcast = parse_broadcast(broadcast)?;
    let port = parse_port(port)?;
    let pw = parse_password(password.unwrap_or(""))?;
    let report = wake_and_record(mac, broadcast, port, pw.as_deref(), DEFAULT_WOL_REPEAT)?;
    Ok(format!(
        "已发送网络唤醒魔术包：{} → {}:{}（{} 字节 × {} 包{}）",
        report.mac,
        report.broadcast,
        report.port,
        report.packet_bytes,
        report.packets_sent,
        if report.secure_on { "，含 SecureOn 密码" } else { "" }
    ))
}

pub fn format_adapter_list(adapters: &[LocalAdapter]) -> String {
    if adapters.is_empty() {
        return "未发现可用的 IPv4 网卡".to_string();
    }
    let mut out = String::new();
    for (i, a) in adapters.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&format!(
            "{}. {} ({})\n   MAC: {}\n   IPv4: {}\n   广播地址: {}\n   网关: {}",
            i + 1,
            a.name,
            a.description,
            a.mac,
            if a.ipv4.is_empty() { "-".to_string() } else { a.ipv4.join(", ") },
            if a.broadcast.is_empty() { "-".to_string() } else { a.broadcast.join(", ") },
            if a.gateway.is_empty() { "-".to_string() } else { a.gateway.join(", ") },
        ));
    }
    out
}

#[cfg(windows)]
fn cstr_i8(buf: &[i8]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Enumerates local IPv4 adapters via `GetAdaptersInfo` (iphlpapi).
#[cfg(windows)]
pub fn local_adapters() -> Vec<LocalAdapter> {
    use windows::Win32::NetworkManagement::IpHelper::{GetAdaptersInfo, IP_ADAPTER_INFO, IP_ADDR_STRING};

    let mut out = Vec::new();
    unsafe {
        let mut size: u32 = 0;
        let _ = GetAdaptersInfo(None, &mut size);
        if size == 0 {
            return out;
        }
        // Extra slack in case adapters appear between the two calls.
        size = size.saturating_add(2048);
        let mut buf = vec![0u8; size as usize];
        let ret = GetAdaptersInfo(Some(buf.as_mut_ptr() as *mut IP_ADAPTER_INFO), &mut size);
        if ret != 0 {
            return out;
        }
        let mut ptr = buf.as_ptr() as *const IP_ADAPTER_INFO;
        let mut guard = 0;
        while !ptr.is_null() && guard < 64 {
            guard += 1;
            let info = &*ptr;
            ptr = info.Next;
            let len = (info.AddressLength as usize).min(info.Address.len());
            if len != 6 {
                continue;
            }
            let mut mac = [0u8; 6];
            mac.copy_from_slice(&info.Address[..6]);
            if mac == [0u8; 6] {
                continue;
            }

            let mut ipv4 = Vec::new();
            let mut broadcast = Vec::new();
            let mut node: *const IP_ADDR_STRING = &info.IpAddressList;
            let mut hops = 0;
            while !node.is_null() && hops < 32 {
                hops += 1;
                let entry = &*node;
                node = entry.Next;
                let ip_s = cstr_i8(&entry.IpAddress.String);
                let mask_s = cstr_i8(&entry.IpMask.String);
                let (Ok(ip), Ok(mask)) = (ip_s.parse::<Ipv4Addr>(), mask_s.parse::<Ipv4Addr>()) else {
                    continue;
                };
                if ip.is_unspecified() || ip.is_loopback() {
                    continue;
                }
                let ip_text = ip.to_string();
                if !ipv4.contains(&ip_text) {
                    ipv4.push(ip_text);
                }
                let b = Ipv4Addr::from(u32::from(ip) | !u32::from(mask));
                let b_text = b.to_string();
                if !broadcast.contains(&b_text) {
                    broadcast.push(b_text);
                }
            }
            if ipv4.is_empty() {
                continue;
            }
            let mut gateway = Vec::new();
            let mut gw_node: *const IP_ADDR_STRING = &info.GatewayList;
            let mut gw_hops = 0;
            while !gw_node.is_null() && gw_hops < 8 {
                gw_hops += 1;
                let entry = &*gw_node;
                gw_node = entry.Next;
                let s = cstr_i8(&entry.IpAddress.String);
                if let Ok(ip) = s.parse::<Ipv4Addr>() {
                    if !ip.is_unspecified() && !gateway.contains(&ip.to_string()) {
                        gateway.push(ip.to_string());
                    }
                }
            }
            out.push(LocalAdapter {
                name: cstr_i8(&info.AdapterName),
                description: cstr_i8(&info.Description),
                mac: format_mac(mac),
                ipv4,
                broadcast,
                gateway,
            });
        }
    }
    out
}

#[cfg(not(windows))]
pub fn local_adapters() -> Vec<LocalAdapter> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_mac_formats_and_rejects_invalid() {
        let expected = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        for s in ["AA:BB:CC:DD:EE:FF", "aa-bb-cc-dd-ee-ff", "AABB.CCDD.EEFF", "aabbccddeeff", " AA:BB:CC:DD:EE:FF "] {
            assert_eq!(parse_mac(s).unwrap(), expected, "input {s}");
        }
        for bad in ["", "AA:BB:CC:DD:EE", "GG:BB:CC:DD:EE:FF", "AA:BB:CC:DD:EE:FF:00", "not-a-mac"] {
            assert!(parse_mac(bad).is_err(), "should reject {bad}");
        }
        assert_eq!(format_mac(expected), "AA:BB:CC:DD:EE:FF");
    }

    #[test]
    fn magic_packet_layout_matches_wol_spec() {
        let mac = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06];
        let pkt = magic_packet(mac, None);
        assert_eq!(pkt.len(), 102);
        assert!(pkt[..6].iter().all(|&b| b == 0xFF));
        for i in 0..16 {
            assert_eq!(&pkt[6 + i * 6..6 + i * 6 + 6], &mac);
        }
        let secure = magic_packet(mac, Some(&[0x11, 0x22, 0x33, 0x44]));
        assert_eq!(secure.len(), 106);
        assert_eq!(&secure[102..], &[0x11, 0x22, 0x33, 0x44]);
        let secure6 = parse_password("11:22:33:44:55:66").unwrap().unwrap();
        assert_eq!(secure6, vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        assert!(parse_password("").unwrap().is_none());
        assert!(parse_password("112233").is_err());
    }

    #[test]
    fn parses_broadcast_and_port_defaults() {
        assert_eq!(parse_broadcast(None).unwrap(), Ipv4Addr::BROADCAST);
        assert_eq!(parse_broadcast(Some(" 192.168.1.255 ")).unwrap(), Ipv4Addr::new(192, 168, 1, 255));
        assert!(parse_broadcast(Some("999.1.1.1")).is_err());
        assert_eq!(parse_port(None).unwrap(), 9);
        assert_eq!(parse_port(Some(7)).unwrap(), 7);
        assert!(parse_port(Some(0)).is_err());
    }

    #[test]
    fn sends_magic_packet_over_udp_loopback() {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mac = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
        let report = send_wake(mac, Ipv4Addr::LOCALHOST, port, None, 2).unwrap();
        assert_eq!(report.packets_sent, 2);
        assert_eq!(report.packet_bytes, 102);
        let mut buf = [0u8; 256];
        let mut got = 0;
        for _ in 0..2 {
            let (n, _) = listener.recv_from(&mut buf).expect("receive magic packet");
            if n == 102 {
                assert_eq!(&buf[..102], magic_packet(mac, None).as_slice());
                got += 1;
            }
        }
        assert_eq!(got, 2);
    }

    #[test]
    fn local_adapter_enumeration_does_not_panic() {
        let adapters = local_adapters();
        for a in &adapters {
            assert_eq!(parse_mac(&a.mac).unwrap().len(), 6);
        }
    }
}