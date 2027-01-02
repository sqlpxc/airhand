//! The web service, not the browser, can reach this network. Only the operator
//! can add destinations. Never resolve names or pass a client string to a dialer.

use std::net::SocketAddr;

use airhand_link::lan::parse_address;
use anyhow::{Context, Result};

#[derive(Debug, Default)]
pub struct LanAllow(Vec<SocketAddr>);

impl LanAllow {
    pub fn parse(value: &str) -> Result<Self> {
        let mut targets = Vec::new();
        if !value.trim().is_empty() {
            for entry in value.split(',').map(str::trim) {
                // Configuration always names a port, even when it is the default.
                entry
                    .parse::<SocketAddr>()
                    .context("expected IP:port or [IPv6]:port")?;
                let addr = parse_address(entry)?;
                if !targets.contains(&addr) {
                    targets.push(addr);
                }
            }
        }
        Ok(Self(targets))
    }

    pub fn targets(&self) -> &[SocketAddr] {
        &self.0
    }

    pub fn allowed(&self, address: &str) -> Option<SocketAddr> {
        if self.0.is_empty() {
            return None;
        }
        let addr = parse_address(address).ok()?;
        self.0.contains(&addr).then_some(addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_by_default_and_matches_only_exact_endpoints() {
        for value in ["", "  "] {
            let allow = LanAllow::parse(value).unwrap();
            assert!(allow.targets().is_empty());
            assert_eq!(allow.allowed("192.168.1.2:4434"), None);
        }
        let allow = LanAllow::parse(
            "192.168.1.2:4434, 10.0.0.9:5000, [fd00::1]:4434, [fd00:0::1]:4434, 172.31.1.2:1234, 100.64.0.1:4434",
        )
        .unwrap();
        assert_eq!(allow.targets().len(), 5);
        for (input, expected) in [
            ("192.168.1.2", "192.168.1.2:4434"),
            ("10.0.0.9:5000", "10.0.0.9:5000"),
            ("[fd00:0::1]:4434", "[fd00::1]:4434"),
            ("172.31.1.2:1234", "172.31.1.2:1234"),
            ("100.64.0.1", "100.64.0.1:4434"),
        ] {
            assert_eq!(allow.allowed(input).unwrap().to_string(), expected);
        }
        for input in [
            "192.168.1.3:4434",
            "192.168.1.2:4435",
            "100.64.0.2:4434",
            "100.64.0.1:4435",
            "10.0.0.9",
            "[fd00::1]:5000",
            "[fd00::1%0]:4434",
            "localhost:4434",
            "host.lan:4434",
            "127.0.0.1:4434",
            "123456",
        ] {
            assert_eq!(allow.allowed(input), None, "{input}");
        }
    }

    #[test]
    fn rejects_the_whole_configuration_on_any_invalid_entry() {
        for entry in [
            "",
            "*",
            "192.168.1.0/24:4434",
            "10.0.0.1",
            "10.0.0.1:0",
            "10.0.0.1:65536",
            "host.lan:4434",
            "127.0.0.1:4434",
            "0.0.0.0:4434",
            "169.254.169.254:80",
            "100.63.255.255:4434",
            "100.128.0.0:4434",
            "100.64.0.0/10:4434",
            "172.15.0.1:4434",
            "172.32.0.1:4434",
            "192.0.2.1:4434",
            "224.0.0.1:4434",
            "[::1]:4434",
            "[::ffff:10.0.0.1]:4434",
            "[fe80::1]:4434",
            "[fc00::1%0]:4434",
            "[2001:db8::1]:4434",
        ] {
            assert!(
                LanAllow::parse(&format!("10.0.0.2:4434,{entry}")).is_err(),
                "{entry}"
            );
        }
    }
}
