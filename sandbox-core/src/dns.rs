//! Minimal in-sandbox DNS forwarder.
//!
//! The host `/etc/resolv.conf` commonly points at a loopback stub resolver
//! (systemd-resolved's `127.0.0.53`). That address is unreachable from a fresh
//! network namespace, so name resolution inside the sandbox fails even though
//! slirp4netns provides a working resolver at `10.0.2.3`.
//!
//! When a bind mount over `/etc/resolv.conf` is denied (AppArmor, or the
//! `/dev/shm` fallback), the supervisor listens on those loopback addresses
//! inside the new netns and forwards queries to slirp's resolver. Non-loopback
//! nameservers are reachable directly through slirp and are left alone.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// Per-IO timeout so listener threads can observe the stop flag.
const IO_TIMEOUT: Duration = Duration::from_millis(500);

/// Extract every `nameserver <ip>` entry from a resolv.conf body.
pub fn parse_nameservers(text: &str) -> Vec<IpAddr> {
    let mut servers = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("nameserver") else {
            continue;
        };
        // `nameserver` must be a whole token (not e.g. `nameserverx`).
        if !rest.starts_with([' ', '\t']) {
            continue;
        }
        if let Some(token) = rest.split_whitespace().next()
            && let Ok(ip) = token.parse::<IpAddr>()
        {
            servers.push(ip);
        }
    }
    servers
}

/// The loopback (127.0.0.0/8) nameservers that are unreachable from the sandbox
/// and therefore need a local proxy.
pub fn loopback_nameservers(text: &str) -> Vec<Ipv4Addr> {
    parse_nameservers(text)
        .into_iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) if v4.is_loopback() => Some(v4),
            _ => None,
        })
        .collect()
}

/// Running proxy listeners. Dropping it signals the threads to stop and joins
/// them.
pub struct DnsProxy {
    stop: Arc<AtomicBool>,
    handles: Vec<thread::JoinHandle<()>>,
    bound: Vec<SocketAddr>,
}

impl DnsProxy {
    /// The UDP addresses actually bound (useful when a port of 0 was given).
    pub fn bound(&self) -> &[SocketAddr] {
        &self.bound
    }
}

impl Drop for DnsProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Bind UDP and TCP listeners on each address and forward to `upstream`.
///
/// A port of 0 in an entry binds an ephemeral port (used by tests); the actual
/// address is reported by [`DnsProxy::bound`]. Returns the first bind error.
pub fn spawn(listeners: &[SocketAddr], upstream: SocketAddr) -> io::Result<DnsProxy> {
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    let mut bound = Vec::new();

    for requested in listeners {
        let udp = UdpSocket::bind(*requested)?;
        udp.set_read_timeout(Some(IO_TIMEOUT))?;
        let local = udp.local_addr()?;
        bound.push(local);

        let udp_stop = stop.clone();
        handles.push(thread::spawn(move || udp_loop(udp, upstream, udp_stop)));

        // TCP on the same port as UDP (DNS over TCP uses the same number).
        let tcp = TcpListener::bind(local)?;
        tcp.set_nonblocking(true)?;
        let tcp_stop = stop.clone();
        handles.push(thread::spawn(move || tcp_loop(tcp, upstream, tcp_stop)));
    }

    Ok(DnsProxy {
        stop,
        handles,
        bound,
    })
}

fn udp_loop(socket: UdpSocket, upstream: SocketAddr, stop: Arc<AtomicBool>) {
    let mut query = [0u8; 4096];
    let mut answer = [0u8; 4096];
    while !stop.load(Ordering::SeqCst) {
        let (len, client) = match socket.recv_from(&mut query) {
            Ok(received) => received,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => break,
        };
        let Ok(upstream_socket) = UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if upstream_socket.connect(upstream).is_err() {
            continue;
        }
        let _ = upstream_socket.set_read_timeout(Some(IO_TIMEOUT));
        if upstream_socket.send(&query[..len]).is_err() {
            continue;
        }
        if let Ok(reply_len) = upstream_socket.recv(&mut answer) {
            let _ = socket.send_to(&answer[..reply_len], client);
        }
    }
}

fn tcp_loop(listener: TcpListener, upstream: SocketAddr, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                thread::spawn(move || {
                    let _ = forward_tcp(stream, upstream);
                });
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
}

/// Forward a single length-prefixed DNS message (RFC 1035 TCP framing).
fn forward_tcp(mut client: TcpStream, upstream: SocketAddr) -> io::Result<()> {
    client.set_read_timeout(Some(IO_TIMEOUT))?;
    let mut len = [0u8; 2];
    client.read_exact(&mut len)?;
    let mut message = vec![0u8; u16::from_be_bytes(len) as usize];
    client.read_exact(&mut message)?;

    let mut server = TcpStream::connect_timeout(&upstream, IO_TIMEOUT)?;
    server.set_read_timeout(Some(IO_TIMEOUT))?;
    server.write_all(&len)?;
    server.write_all(&message)?;

    let mut reply_len = [0u8; 2];
    server.read_exact(&mut reply_len)?;
    let mut reply = vec![0u8; u16::from_be_bytes(reply_len) as usize];
    server.read_exact(&mut reply)?;
    client.write_all(&reply_len)?;
    client.write_all(&reply)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST_STUB: &str =
        "# systemd-resolved\nnameserver 127.0.0.53\nsearch lan\noptions edns0\n";

    #[test]
    fn parses_nameservers_and_filters_loopback() {
        let text =
            "nameserver 127.0.0.53\nnameserver 8.8.8.8\nnameserver ::1\nnameserver 127.0.0.1\n";
        assert_eq!(parse_nameservers(text).len(), 4);
        assert_eq!(
            loopback_nameservers(text),
            vec![Ipv4Addr::new(127, 0, 0, 53), Ipv4Addr::new(127, 0, 0, 1)]
        );
        assert_eq!(
            loopback_nameservers("nameserver 9.9.9.9\n"),
            Vec::<Ipv4Addr>::new()
        );
        // `nameserverx` is not a nameserver directive.
        assert!(parse_nameservers("nameserverx 1.2.3.4\n").is_empty());
        assert_eq!(
            loopback_nameservers(HOST_STUB),
            vec![Ipv4Addr::new(127, 0, 0, 53)]
        );
    }

    #[test]
    fn forwards_udp_queries_to_upstream() {
        let upstream = UdpSocket::bind("127.0.0.1:0").expect("bind upstream");
        let upstream_addr = upstream.local_addr().unwrap();
        let server = thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (len, peer) = upstream.recv_from(&mut buf).expect("recv query");
            assert_eq!(&buf[..len], b"query");
            upstream.send_to(b"answer", peer).expect("send answer");
        });

        let proxy = spawn(&["127.0.0.1:0".parse().unwrap()], upstream_addr).expect("spawn proxy");
        let listen = proxy.bound()[0];

        let client = UdpSocket::bind("127.0.0.1:0").expect("bind client");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.send_to(b"query", listen).expect("send to proxy");
        let mut reply = [0u8; 512];
        let (len, _) = client.recv_from(&mut reply).expect("recv reply");
        assert_eq!(&reply[..len], b"answer");

        server.join().unwrap();
        drop(proxy);
    }

    #[test]
    fn forwards_tcp_queries_to_upstream() {
        let upstream = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
        let upstream_addr = upstream.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = upstream.accept().expect("accept");
            let mut len = [0u8; 2];
            conn.read_exact(&mut len).unwrap();
            let mut msg = vec![0u8; u16::from_be_bytes(len) as usize];
            conn.read_exact(&mut msg).unwrap();
            assert_eq!(msg, b"query");
            conn.write_all(&[0, 6]).unwrap();
            conn.write_all(b"answer").unwrap();
        });

        let proxy = spawn(&["127.0.0.1:0".parse().unwrap()], upstream_addr).expect("spawn proxy");
        let listen = proxy.bound()[0];

        let mut client = TcpStream::connect(listen).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.write_all(&[0, 5]).unwrap();
        client.write_all(b"query").unwrap();
        let mut len = [0u8; 2];
        client.read_exact(&mut len).unwrap();
        let mut reply = vec![0u8; u16::from_be_bytes(len) as usize];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(reply, b"answer");

        server.join().unwrap();
        drop(proxy);
    }
}
