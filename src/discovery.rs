use crate::protocol::{
    BeaconPacket, DISCOVERY_PORT, MULTICAST_ADDR, decode_beacon, encode_beacon, encode_probe,
    is_probe,
};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    pub session_id: u64,
    pub ip: Ipv4Addr,
    pub port: u16,
    pub hostname: String,
    pub width: u16,
    pub height: u16,
    pub last_seen: Instant,
}

pub struct DiscoveryService {
    stop: Arc<AtomicBool>,
    sharing: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    probe_now: Arc<AtomicBool>,
    peers: Arc<Mutex<Vec<PeerInfo>>>,
    handle: Option<JoinHandle<()>>,
}

impl DiscoveryService {
    pub fn start<F>(
        session_id: u64,
        tcp_port: u16,
        hostname: String,
        screen_size: (u16, u16),
        on_change: F,
    ) -> Self
    where
        F: Fn() + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let sharing = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let probe_now = Arc::new(AtomicBool::new(true));
        let peers: Arc<Mutex<Vec<PeerInfo>>> = Arc::new(Mutex::new(Vec::new()));

        let stop_t = Arc::clone(&stop);
        let sharing_t = Arc::clone(&sharing);
        let paused_t = Arc::clone(&paused);
        let probe_t = Arc::clone(&probe_now);
        let peers_t = Arc::clone(&peers);

        let handle = thread::Builder::new()
            .name("lan-discovery".into())
            .spawn(move || {
                let Some(sock) = bind_discovery_socket() else {
                    return;
                };
                let beacon = BeaconPacket {
                    session_id,
                    tcp_port,
                    width: screen_size.0,
                    height: screen_size.1,
                    hostname,
                };
                let beacon_bytes = encode_beacon(&beacon);
                let probe_bytes = encode_probe();
                let bcast_addr = SocketAddrV4::new(Ipv4Addr::BROADCAST, DISCOVERY_PORT);
                let mcast_addr = SocketAddrV4::new(MULTICAST_ADDR, DISCOVERY_PORT);

                let mut buf = [0u8; 512];
                let mut last_beacon = Instant::now() - Duration::from_secs(5);
                let mut last_prune = Instant::now();

                while !stop_t.load(Ordering::Relaxed) {
                    if !sharing_t.load(Ordering::Relaxed) && paused_t.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                    if probe_t.swap(false, Ordering::Relaxed) {
                        let _ = sock.send_to(&probe_bytes, bcast_addr);
                        let _ = sock.send_to(&probe_bytes, mcast_addr);
                    }

                    if sharing_t.load(Ordering::Relaxed)
                        && last_beacon.elapsed() >= Duration::from_secs(1)
                    {
                        let _ = sock.send_to(&beacon_bytes, bcast_addr);
                        let _ = sock.send_to(&beacon_bytes, mcast_addr);
                        last_beacon = Instant::now();
                    }

                    match sock.recv_from(&mut buf) {
                        Ok((n, SocketAddr::V4(from))) => {
                            let data = &buf[..n];
                            if is_probe(data) {
                                if sharing_t.load(Ordering::Relaxed) {
                                    let _ = sock.send_to(&beacon_bytes, from);
                                }
                            } else if let Some(pkt) = decode_beacon(data)
                                && pkt.session_id != session_id
                            {
                                let changed = upsert_peer(&peers_t, *from.ip(), pkt);
                                if changed {
                                    on_change();
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(_) => {}
                    }

                    if last_prune.elapsed() >= Duration::from_secs(1) {
                        last_prune = Instant::now();
                        if prune_stale_peers(&peers_t) {
                            on_change();
                        }
                    }
                }
            })
            .ok();

        Self {
            stop,
            sharing,
            paused,
            probe_now,
            peers,
            handle,
        }
    }

    pub fn set_sharing(&self, enabled: bool) {
        self.sharing.store(enabled, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        if !paused {
            self.probe_now.store(true, Ordering::Relaxed);
        }
    }

    pub fn trigger_probe(&self) {
        self.probe_now.store(true, Ordering::Relaxed);
    }

    pub fn peers_snapshot(&self) -> Vec<PeerInfo> {
        self.peers.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for DiscoveryService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn bind_discovery_socket() -> Option<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    let _ = sock.set_reuse_address(true);
    #[cfg(unix)]
    let _ = sock.set_reuse_port(true);
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));

    let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT);
    if sock.bind(&bind_addr.into()).is_err() {
        // Fallback: ephemeral UDP port so viewer discovery still works if another instance bound 49777.
        let fallback = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0);
        sock.bind(&fallback.into()).ok()?;
    }

    let _ = sock.join_multicast_v4(&MULTICAST_ADDR, &Ipv4Addr::UNSPECIFIED);
    Some(sock.into())
}

fn upsert_peer(peers: &Arc<Mutex<Vec<PeerInfo>>>, ip: Ipv4Addr, pkt: BeaconPacket) -> bool {
    let Ok(mut list) = peers.lock() else {
        return false;
    };
    let now = Instant::now();
    if let Some(existing) = list.iter_mut().find(|p| p.session_id == pkt.session_id) {
        let changed = existing.ip != ip
            || existing.port != pkt.tcp_port
            || existing.hostname != pkt.hostname
            || existing.width != pkt.width
            || existing.height != pkt.height;
        existing.ip = ip;
        existing.port = pkt.tcp_port;
        existing.hostname = pkt.hostname;
        existing.width = pkt.width;
        existing.height = pkt.height;
        existing.last_seen = now;
        return changed;
    }

    list.push(PeerInfo {
        session_id: pkt.session_id,
        ip,
        port: pkt.tcp_port,
        hostname: pkt.hostname,
        width: pkt.width,
        height: pkt.height,
        last_seen: now,
    });
    true
}

fn prune_stale_peers(peers: &Arc<Mutex<Vec<PeerInfo>>>) -> bool {
    let Ok(mut list) = peers.lock() else {
        return false;
    };
    let before = list.len();
    list.retain(|p| p.last_seen.elapsed() < Duration::from_secs(4));
    list.len() != before
}
