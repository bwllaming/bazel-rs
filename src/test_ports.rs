//! Test support (cfg(test)): a loopback port that refuses connections.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, TcpStream};
use std::sync::OnceLock;

/// The first port of the system's ephemeral range: what a port-0 bind and
/// connect(2)'s source port take. Linux: `/proc/sys/net/ipv4/
/// ip_local_port_range`; macOS: `sysctl net.inet.ip.portrange.first`;
/// otherwise IANA's dynamic range (49152-65535).
fn ephemeral_low() -> u16 {
    #[cfg(target_os = "linux")]
    if let Some(low) = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|range| range.split_whitespace().next()?.parse().ok())
    {
        return low;
    }
    #[cfg(target_os = "macos")]
    if let Some(low) = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "net.inet.ip.portrange.first"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok()?.trim().parse().ok())
    {
        return low;
    }
    49152
}

/// A loopback port nothing listens on, below the ephemeral range: a
/// connection to it is refused (ECONNREFUSED). In the ephemeral range (the
/// old recipes: a port-0 listener's port, freed, or a connected socket's
/// local port) another test's port-0 server could take it, or the
/// connection's own source port could be it — a TCP self-connect on
/// loopback, which "succeeds" (the CI flake `HTTP connection failed`).
/// Neither happens below the range. Found by connecting (a refused
/// connection, the very outcome wanted) rather than by binding: a probe
/// listener, however brief, could accept another test's connection to
/// the port and reset it — the flake again. Found once per test binary
/// and shared by its tests.
pub(crate) fn refused_port() -> u16 {
    static PORT: OnceLock<u16> = OnceLock::new();
    *PORT.get_or_init(|| {
        let low = ephemeral_low();
        (1024..low)
            .rev()
            .find(|&port| {
                TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                    .is_err_and(|error| error.kind() == ErrorKind::ConnectionRefused)
            })
            .unwrap_or_else(|| panic!("no refusing port below the ephemeral range (from {low})"))
    })
}

#[cfg(test)]
mod tests {
    /// The port is below the ephemeral range and refuses a connection;
    /// every test of the binary gets the same one.
    #[test]
    fn the_refused_port_refuses() {
        let port = super::refused_port();
        assert_eq!(super::refused_port(), port);
        assert!(port < super::ephemeral_low());
        let error = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
    }
}
