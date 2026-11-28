//! Accepts host-originated connections. External clients take the PF path.
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(20);
const FLOW_IDLE: Duration = Duration::from_secs(30);
const MAX_FLOWS: usize = 128;

pub(super) struct Relay {
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

enum Bound {
    Tcp(TcpListener, SocketAddr),
    Udp(UdpSocket, SocketAddr),
}

impl Relay {
    pub(super) fn start(
        bindings: &[(SocketAddr, bool, SocketAddr)],
        local: &[(String, IpAddr)],
    ) -> Result<Self> {
        let mut bound = Vec::new();
        for &(host, udp, target) in bindings {
            let socket = if udp {
                let socket = UdpSocket::bind(host).with_context(|| format!("bind UDP {host}"))?;
                socket.set_nonblocking(true)?;
                enable_udp_interface(&socket, host.is_ipv4())?;
                Bound::Udp(socket, target)
            } else {
                let socket = TcpListener::bind(host).with_context(|| format!("bind TCP {host}"))?;
                socket.set_nonblocking(true)?;
                Bound::Tcp(socket, target)
            };
            bound.push(socket);
        }
        let local = Arc::new(local.iter().map(|(_, ip)| *ip).collect::<HashSet<_>>());
        let mut relay = Self {
            stop: Arc::new(AtomicBool::new(false)),
            workers: Vec::new(),
        };
        for socket in bound {
            let stop = Arc::clone(&relay.stop);
            let local = Arc::clone(&local);
            relay
                .workers
                .push(thread::Builder::new().name("shert-relay".into()).spawn(
                    move || match socket {
                        Bound::Tcp(listener, target) => tcp(listener, target, local, stop),
                        Bound::Udp(socket, target) => udp(socket, target, &local, &stop),
                    },
                )?);
        }
        Ok(relay)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn tcp(
    listener: TcpListener,
    target: SocketAddr,
    local: Arc<HashSet<IpAddr>>,
    stop: Arc<AtomicBool>,
) {
    let active = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::<JoinHandle<()>>::new();
    while !stop.load(Ordering::Relaxed) {
        let mut index = 0;
        while index < workers.len() {
            if workers[index].is_finished() {
                let _ = workers.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
        match listener.accept() {
            Ok((stream, peer))
                if local.contains(&peer.ip()) && active.load(Ordering::Relaxed) < MAX_FLOWS =>
            {
                let stop = Arc::clone(&stop);
                let active_flow = Arc::clone(&active);
                active.fetch_add(1, Ordering::Relaxed);
                match thread::Builder::new().spawn(move || {
                    let _ = tcp_flow(stream, target, &stop);
                    active_flow.fetch_sub(1, Ordering::Relaxed);
                }) {
                    Ok(worker) => workers.push(worker),
                    Err(_) => {
                        active.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
            Ok(_) => {}
            Err(error) if retry(&error) => thread::sleep(POLL),
            Err(_) => break,
        }
    }
    // Close admission before waiting for flows to finish.
    drop(listener);
    for worker in workers {
        let _ = worker.join();
    }
}

fn tcp_flow(client: TcpStream, target: SocketAddr, stop: &AtomicBool) -> io::Result<()> {
    let server = TcpStream::connect_timeout(&target, Duration::from_secs(2))?;
    for stream in [&client, &server] {
        stream.set_read_timeout(Some(Duration::from_millis(200)))?;
        stream.set_write_timeout(Some(Duration::from_millis(200)))?;
    }
    thread::scope(|scope| {
        let upstream = scope.spawn(|| transfer(&client, &server, stop));
        let downstream = transfer(&server, &client, stop);
        let _ = upstream.join();
        downstream
    })
}

fn transfer(
    mut source: &TcpStream,
    mut destination: &TcpStream,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut bytes = [0; 16 * 1024];
    let result = (|| {
        while !stop.load(Ordering::Relaxed) {
            match source.read(&mut bytes) {
                Ok(0) => break,
                Ok(count) => {
                    let mut left = &bytes[..count];
                    while !left.is_empty() && !stop.load(Ordering::Relaxed) {
                        match destination.write(left) {
                            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                            Ok(written) => left = &left[written..],
                            Err(error) if retry(&error) => {}
                            Err(error) => return Err(error),
                        }
                    }
                }
                Err(error) if retry(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    })();
    let _ = destination.shutdown(Shutdown::Write);
    result
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

struct Flow {
    socket: UdpSocket,
    last: Instant,
}

fn udp(socket: UdpSocket, target: SocketAddr, local: &HashSet<IpAddr>, stop: &AtomicBool) {
    let mut buffer = [0; 65535];
    let mut flows = HashMap::<SocketAddr, Flow>::new();
    let wildcard = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    while !stop.load(Ordering::Relaxed) {
        for _ in 0..MAX_FLOWS {
            match local_datagram(&socket, &mut buffer) {
                Ok((length, peer)) if local.contains(&peer.ip()) => {
                    if !flows.contains_key(&peer) && flows.len() < MAX_FLOWS {
                        let created = (|| {
                            let socket = UdpSocket::bind(wildcard)?;
                            socket.set_nonblocking(true)?;
                            socket.connect(target)?;
                            Ok::<_, io::Error>(Flow {
                                socket,
                                last: Instant::now(),
                            })
                        })();
                        if let Ok(flow) = created {
                            flows.insert(peer, flow);
                        }
                    }
                    if let Some(flow) = flows.get_mut(&peer) {
                        let _ = flow.socket.send(&buffer[..length]);
                        flow.last = Instant::now();
                    }
                }
                Ok(_) => {}
                Err(error) if retry(&error) => break,
                Err(_) => return,
            }
        }
        flows.retain(|_, flow| flow.last.elapsed() < FLOW_IDLE);
        for (peer, flow) in &mut flows {
            for _ in 0..8 {
                let Ok(length) = flow.socket.recv(&mut buffer) else {
                    break;
                };
                let _ = socket.send_to(&buffer[..length], peer);
                flow.last = Instant::now();
            }
        }
        thread::sleep(POLL);
    }
}

#[cfg(not(target_os = "freebsd"))]
fn enable_udp_interface(_: &UdpSocket, _: bool) -> io::Result<()> {
    Ok(())
}

#[cfg(not(target_os = "freebsd"))]
fn local_datagram(socket: &UdpSocket, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    socket.recv_from(buffer)
}

#[cfg(target_os = "freebsd")]
fn enable_udp_interface(socket: &UdpSocket, v4: bool) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let (level, name) = if v4 {
        (libc::IPPROTO_IP, libc::IP_RECVIF)
    } else {
        (libc::IPPROTO_IPV6, libc::IPV6_RECVPKTINFO)
    };
    let enabled: libc::c_int = 1;
    // The live socket and the option's integer storage remain valid for the call.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            name,
            (&raw const enabled).cast(),
            std::mem::size_of_val(&enabled) as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "freebsd")]
fn local_datagram(socket: &UdpSocket, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    use std::mem::{size_of, zeroed};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV6};
    use std::os::fd::AsRawFd;

    // All storage is aligned for its ABI type and lives for the complete call.
    // The initialized control length and source length bound reads afterward.
    unsafe {
        let loopback = libc::if_nametoindex(c"lo0".as_ptr());
        let mut source: libc::sockaddr_storage = zeroed();
        let mut control = [0_usize; 16];
        let mut payload = libc::iovec {
            iov_base: buffer.as_mut_ptr().cast(),
            iov_len: buffer.len(),
        };
        let mut msg: libc::msghdr = zeroed();
        msg.msg_name = (&raw mut source).cast();
        msg.msg_namelen = size_of::<libc::sockaddr_storage>() as _;
        msg.msg_iov = &mut payload;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of::<[usize; 16]>() as _;
        let size = libc::recvmsg(socket.as_raw_fd(), &raw mut msg, 0);
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        if msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let mut on_loopback = false;
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            let header = &*cmsg;
            if header.cmsg_level == libc::IPPROTO_IP
                && header.cmsg_type == libc::IP_RECVIF
                && header.cmsg_len >= libc::CMSG_LEN(4)
            {
                // sockaddr_dl starts with two u8 fields and the native u16 index.
                let index = libc::CMSG_DATA(cmsg).add(2).cast::<u16>().read_unaligned();
                on_loopback = u32::from(index) == loopback;
            } else if header.cmsg_level == libc::IPPROTO_IPV6
                && header.cmsg_type == libc::IPV6_PKTINFO
                && header.cmsg_len >= libc::CMSG_LEN(size_of::<libc::in6_pktinfo>() as _)
            {
                let info = libc::CMSG_DATA(cmsg)
                    .cast::<libc::in6_pktinfo>()
                    .read_unaligned();
                on_loopback = info.ipi6_ifindex == loopback;
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
        if !on_loopback || loopback == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let addr = match i32::from(source.ss_family) {
            libc::AF_INET if msg.msg_namelen as usize >= size_of::<libc::sockaddr_in>() => {
                let sin = (&raw const source)
                    .cast::<libc::sockaddr_in>()
                    .read_unaligned();
                SocketAddr::new(
                    Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes()).into(),
                    u16::from_be(sin.sin_port),
                )
            }
            libc::AF_INET6 if msg.msg_namelen as usize >= size_of::<libc::sockaddr_in6>() => {
                let sin = (&raw const source)
                    .cast::<libc::sockaddr_in6>()
                    .read_unaligned();
                SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::from(sin.sin6_addr.s6_addr),
                    u16::from_be(sin.sin6_port),
                    0,
                    sin.sin6_scope_id,
                ))
            }
            _ => return Err(io::ErrorKind::WouldBlock.into()),
        };
        Ok((size as usize, addr))
    }
}
