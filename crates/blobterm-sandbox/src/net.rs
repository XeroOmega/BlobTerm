//! Network for AI sessions: pasta (own netns, NAT) + an nftables "internet only" firewall.

use std::path::{Path, PathBuf};
use std::process::Command;

pub const PRIVATE_V4: [&str; 10] = [
    "0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "169.254.0.0/16", "172.16.0.0/12", "192.0.0.0/24", "192.168.0.0/16",
    "198.18.0.0/15", "224.0.0.0/4", "240.0.0.0/4",
];
pub const PRIVATE_V6: [&str; 4] = ["fc00::/7", "fe80::/10", "ff00::/8", "::ffff:0:0/96"];

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    std::env::split_paths(&path).chain([PathBuf::from("/usr/sbin"), PathBuf::from("/sbin")]).map(|d| d.join(name)).find(|p| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// `pasta` on PATH. Debug builds (tests) can override it with `$BLOBTERM_PASTA`.
pub fn pasta_path() -> Option<PathBuf> {
    let over = if cfg!(debug_assertions) { std::env::var_os("BLOBTERM_PASTA").filter(|v| !v.is_empty()) } else { None };
    match over {
        Some(p) => {
            let p = PathBuf::from(p);
            (unsafe { libc::access(std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok()?.as_ptr(), libc::X_OK) } == 0)
                .then_some(p)
        }
        None => which("pasta"),
    }
}

pub fn nft_path() -> Option<PathBuf> {
    which("nft")
}

pub fn isolated_network_available() -> bool {
    pasta_path().is_some() && nft_path().is_some()
}

/// Real upstream resolvers (the systemd-resolved stub 127.0.0.53 isn't reachable from a netns).
pub fn host_nameservers() -> Vec<String> {
    nameservers_from(&[Path::new("/run/systemd/resolve/resolv.conf"), Path::new("/etc/resolv.conf")])
}

pub fn nameservers_from(files: &[&Path]) -> Vec<String> {
    for f in files {
        let Ok(text) = std::fs::read_to_string(f) else { continue };
        let mut found: Vec<String> = Vec::new();
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            if parts.next() == Some("nameserver") {
                if let Some(ns) = parts.next() {
                    if !ns.starts_with("127.") && !ns.starts_with("::1") && ns.parse::<std::net::IpAddr>().is_ok() && !found.iter().any(|f| f == ns) {
                        found.push(ns.to_string());
                    }
                }
            }
        }
        if !found.is_empty() {
            found.truncate(3);
            return found;
        }
    }
    Vec::new()
}

fn ip(args: &[&str]) -> String {
    Command::new(which("ip").unwrap_or_else(|| "ip".into()))
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// This computer's own interface addresses (v4, v6), loopback excluded.
pub fn host_addresses() -> (Vec<String>, Vec<String>) {
    parse_addresses(&ip(&["-o", "addr", "show"]))
}

pub fn parse_addresses(out: &str) -> (Vec<String>, Vec<String>) {
    let (mut v4, mut v6) = (Vec::new(), Vec::new());
    for line in out.lines() {
        let mut words = line.split_whitespace();
        while let Some(w) = words.next() {
            if w == "inet" || w == "inet6" {
                if let Some(a) = words.next().and_then(|a| a.split('/').next()) {
                    if a.starts_with("127.") || a == "::1" || a.parse::<std::net::IpAddr>().is_err() {
                        continue;
                    }
                    if a.contains(':') { v6.push(a.to_string()) } else { v4.push(a.to_string()) }
                }
            }
        }
    }
    (v4, v6)
}

fn first_prefixes(text: &str, out: &mut Vec<String>, skip_fe80: bool) {
    for line in text.lines() {
        if let Some(first) = line.split_whitespace().next() {
            if first.contains('/') && !(skip_fe80 && first.starts_with("fe80")) && !out.iter().any(|o| o == first) {
                out.push(first.to_string());
            }
        }
    }
}

/// Directly connected networks (LANs, also ones using public ranges).
pub fn onlink_prefixes() -> (Vec<String>, Vec<String>) {
    let (mut v4, mut v6) = (Vec::new(), Vec::new());
    first_prefixes(&ip(&["-4", "-o", "route", "show", "scope", "link"]), &mut v4, false);
    first_prefixes(&ip(&["-6", "-o", "route", "show", "scope", "link"]), &mut v6, false);
    // global IPv6 prefixes are announced as normal (not link-scope) routes
    first_prefixes(&ip(&["-6", "-o", "route", "show", "proto", "kernel"]), &mut v6, true);
    (v4, v6)
}

/// nftables ruleset for the AI's private network namespace: internet only.
pub fn firewall_rules(nameservers: &[String], host_v4: &[String], host_v6: &[String]) -> String {
    let mut lines = vec![
        "table inet blobterm {".to_string(),
        " chain out {".into(),
        "  type filter hook output priority 0; policy accept;".into(),
        "  oifname \"lo\" accept;".into(),
    ];
    for ns in nameservers {
        let fam = if ns.contains(':') { "ip6" } else { "ip" };
        lines.push(format!("  {fam} daddr {ns} meta l4proto {{ tcp, udp }} th dport 53 accept;"));
    }
    // One rule per range: nft refuses overlapping intervals inside one set.
    let mut seen = Vec::new();
    for net in PRIVATE_V4.iter().map(|s| s.to_string()).chain(host_v4.iter().cloned()) {
        if !seen.contains(&net) {
            lines.push(format!("  ip daddr {net} reject;"));
            seen.push(net);
        }
    }
    for net in PRIVATE_V6.iter().map(|s| s.to_string()).chain(host_v6.iter().cloned()) {
        if !seen.contains(&net) {
            lines.push(format!("  ip6 daddr {net} reject;"));
            seen.push(net);
        }
    }
    lines.extend([" }".into(), "}".into(), String::new()]);
    lines.join("\n")
}

/// The firewall for this computer right now.
pub fn current_firewall(nameservers: &[String]) -> String {
    let (mut v4, mut v6) = host_addresses();
    let (p4, p6) = onlink_prefixes();
    v4.extend(p4);
    v6.extend(p6);
    firewall_rules(nameservers, &v4, &v6)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_and_parsing() {
        let (v4, v6) = parse_addresses(
            "1: lo    inet 127.0.0.1/8 scope host lo\n2: enp10s0    inet 192.168.0.20/24 brd 192.168.0.255\n\
             2: enp10s0    inet6 2001:db8::5/64 scope global\n3: virbr0    inet 192.168.122.1/24\n",
        );
        assert_eq!(v4, ["192.168.0.20", "192.168.122.1"]);
        assert_eq!(v6, ["2001:db8::5"]);
        let r = firewall_rules(&["192.168.0.254".into(), "2001:db8::53".into()], &["203.0.113.0/24".into(), "10.0.0.0/8".into()], &v6);
        assert!(r.contains("ip daddr 192.168.0.254 meta l4proto { tcp, udp } th dport 53 accept;"));
        assert!(r.contains("ip6 daddr 2001:db8::53 meta l4proto"));
        assert!(r.contains("ip daddr 203.0.113.0/24 reject;") && r.contains("ip6 daddr fe80::/10 reject;"));
        assert_eq!(r.matches("10.0.0.0/8").count(), 1);
        assert!(r.find("dport 53 accept").unwrap() < r.find("reject").unwrap());
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("r");
        std::fs::write(&f, "nameserver 127.0.0.53\nnameserver 192.168.0.254\nnameserver junk\nnameserver 192.168.0.254\n").unwrap();
        assert_eq!(nameservers_from(&[&f]), ["192.168.0.254"]);
    }
}
