//! Only this account's programs may talk to a listener of ours on 127.0.0.1, which any account can reach.
//!
//! Linux lists every connection with the account that owns its socket. A stolen cookie, code or key is then no use to
//! another account. Elsewhere there's no such list, and everyone is let in.

use std::net::{IpAddr, SocketAddr};

/// Hands on the connections made by this account, and closes the others unanswered.
pub struct OwnOnly(pub tokio::net::TcpListener);

impl axum::serve::Listener for OwnOnly {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, from) = axum::serve::Listener::accept(&mut self.0).await;
            if stream.local_addr().is_ok_and(|to| ours(from, to)) {
                return (stream, from);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

#[cfg(not(target_os = "linux"))]
fn ours(_: SocketAddr, _: SocketAddr) -> bool {
    true
}

/// Whether the other end of the connection from `from` to `to` is this account's.
#[cfg(target_os = "linux")]
fn ours(from: SocketAddr, to: SocketAddr) -> bool {
    let lists = ["/proc/net/tcp", "/proc/net/tcp6"];
    if let Err(why) = std::fs::read(lists[0]) {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            eprintln!(
                "rally: can't read {} ({why}), so no one can be told from another account, and every browser is \
                 refused",
                lists[0]
            );
        });
        return false;
    }
    let me = rustix::process::geteuid().as_raw();
    // The list isn't read all at once, so a connection can be missed while others come and go.
    (0..3).any(|_| {
        lists
            .iter()
            .filter_map(|list| std::fs::read_to_string(list).ok())
            .find_map(|list| owner(&list, from, to))
            == Some(me)
    })
}

/// The account that owns the socket at `from` connected to `to`, in `/proc/net/tcp` or `/proc/net/tcp6`, where a
/// program may use an IPv6 socket for an IPv4 address.
fn owner(list: &str, from: SocketAddr, to: SocketAddr) -> Option<u32> {
    // Each four bytes of an address are one number, in this computer's own order.
    let shown = |at: SocketAddr, as_ipv6: bool| {
        let bytes = match at.ip() {
            IpAddr::V4(ip) if as_ipv6 => ip.to_ipv6_mapped().octets().to_vec(),
            IpAddr::V4(ip) => ip.octets().to_vec(),
            IpAddr::V6(ip) => ip.octets().to_vec(),
        };
        let ip: String = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| format!("{:08X}", u32::from_ne_bytes(*word)))
            .collect();
        format!("{ip}:{:04X}", at.port())
    };
    let wanted = [false, true].map(|as_ipv6| (shown(from, as_ipv6), shown(to, as_ipv6)));
    list.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (one, other, state) = (*fields.get(1)?, *fields.get(2)?, *fields.get(3)?);
        // 01 is an open connection. One that's closing is listed as root's.
        (state == "01" && wanted.iter().any(|(from, to)| from == one && to == other))
            .then(|| fields.get(7)?.parse().ok())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 11 1 0 100 0 0 10 0
   1: 0100007F:C001 0100007F:1F90 01 00000000:00000000 00:00000000 00000000  1001        0 12 1 0 20 4 30 10 -1
   2: 0100007F:1F90 0100007F:C001 01 00000000:00000000 00:00000000 00000000  1000        0 13 1 0 20 4 30 10 -1
   3: 0100007F:C002 0100007F:1F90 06 00000000:00000000 00:00000000 00000000     0        0 0 3 0
   4: 0000000000000000FFFF00000100007F:C003 0000000000000000FFFF00000100007F:1F90 01 00000000:00000000 00:00000000 00000000  1002        0 14 1 0 20 4 30 10 -1
";

    #[test]
    #[cfg(target_endian = "little")]
    fn a_connection_s_other_end_is_the_one_looked_up() {
        let at = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let of = |port| owner(LIST, at(port), at(8080));
        // Not our own end of it, which is listed too, as ours.
        assert_eq!(of(0xC001), Some(1001));
        assert_eq!(of(0xC002), None, "it's closing, and listed as root's");
        assert_eq!(of(0xC003), Some(1002), "an IPv6 socket");
        assert_eq!(of(0xC004), None);
        assert_eq!(owner(LIST, at(0xC001), at(8081)), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_account_s_connections_are_ours() {
        for (at, another) in [("127.0.0.1:0", [127, 0, 0, 2]), ("[::1]:0", [127, 0, 0, 1])] {
            // A computer can be without IPv6.
            let Ok(listener) = std::net::TcpListener::bind(at) else {
                assert!(at.contains("::1"));
                continue;
            };
            let to = listener.local_addr().unwrap();
            let client = std::net::TcpStream::connect(to).unwrap();
            let from = client.local_addr().unwrap();
            assert!(ours(from, to), "{at}");
            assert!(!ours(SocketAddr::from((another, from.port())), to), "{at}");
        }
    }
}
