//! Test support (cfg(test)): a loopback port that refuses connections.

use std::net::{Ipv4Addr, TcpListener};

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
/// Neither happens below the range; the port is free (a bind succeeds)
/// when it is picked.
pub(crate) fn refused_port() -> u16 {
    let low = ephemeral_low();
    (1024..low)
        .rev()
        .find(|&port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok())
        .unwrap_or_else(|| panic!("no free port below the ephemeral range (from {low})"))
}

#[cfg(test)]
mod tests {
    /// The port is below the ephemeral range and refuses a connection.
    #[test]
    fn the_refused_port_refuses() {
        let port = super::refused_port();
        assert!(port < super::ephemeral_low());
        let error = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
    }
}
