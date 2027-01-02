//! Userspace WireGuard datapath for a single WARP exit.
//!
//! boringtun owns the WireGuard handshake and packet crypto, smoltcp runs a
//! TCP/IP stack over the decapsulated packets, and a local SOCKS5 proxy exposes
//! the exit to an ordinary HTTP client.

use anyhow::{anyhow, bail, Result};
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use parking_lot::Mutex;
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Checksum, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Context, Poll};
use std::thread::JoinHandle;
use std::time::Duration as StdDuration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

const MTU: usize = 1280;
const TCP_RX_BUFFER: usize = 512 * 1024;
const TCP_TX_BUFFER: usize = 256 * 1024;
const TIMER_INTERVAL: StdDuration = StdDuration::from_millis(100);
#[cfg(not(unix))]
const TICK: StdDuration = StdDuration::from_millis(2);

/// Cross-thread wakeup used to interrupt the tunnel's idle wait.
#[derive(Clone, Default)]
struct Notifier {
    #[cfg(unix)]
    wake: Option<Arc<WakeFd>>,
}

impl Notifier {
    fn new() -> Self {
        Self {
            #[cfg(unix)]
            wake: WakeFd::new(),
        }
    }

    fn notify(&self) {
        #[cfg(unix)]
        if let Some(wake) = &self.wake {
            wake.notify();
        }
    }

    #[cfg(unix)]
    fn drain(&self) {
        if let Some(wake) = &self.wake {
            wake.drain();
        }
    }
}

#[cfg(unix)]
struct WakeFd {
    fd: std::os::unix::io::RawFd,
}

#[cfg(unix)]
impl WakeFd {
    fn new() -> Option<Arc<Self>> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        Some(Arc::new(Self { fd }))
    }

    fn notify(&self) {
        let value: u64 = 1;
        unsafe {
            libc::write(
                self.fd,
                &value as *const u64 as *const libc::c_void,
                std::mem::size_of::<u64>(),
            );
        }
    }

    fn drain(&self) {
        let mut value: u64 = 0;
        unsafe {
            libc::read(
                self.fd,
                &mut value as *mut u64 as *mut libc::c_void,
                std::mem::size_of::<u64>(),
            );
        }
    }
}

#[cfg(unix)]
impl Drop for WakeFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

/// A TCP stream carried by the userspace WARP stack.
pub struct WarpStream {
    read_rx: UnboundedReceiver<Vec<u8>>,
    write_tx: UnboundedSender<Vec<u8>>,
    notifier: Notifier,
    pending: Vec<u8>,
    offset: usize,
}

impl WarpStream {
    fn new(
        read_rx: UnboundedReceiver<Vec<u8>>,
        write_tx: UnboundedSender<Vec<u8>>,
        notifier: Notifier,
    ) -> Self {
        Self {
            read_rx,
            write_tx,
            notifier,
            pending: Vec::new(),
            offset: 0,
        }
    }
}

impl Drop for WarpStream {
    fn drop(&mut self) {
        self.notifier.notify();
    }
}

impl AsyncRead for WarpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if self.offset < self.pending.len() {
                let available = &self.pending[self.offset..];
                let take = available.len().min(buf.remaining());
                buf.put_slice(&available[..take]);
                self.offset += take;
                if self.offset >= self.pending.len() {
                    self.pending.clear();
                    self.offset = 0;
                }
                return Poll::Ready(Ok(()));
            }
            match self.read_rx.poll_recv(cx) {
                Poll::Ready(Some(data)) => {
                    self.pending = data;
                    self.offset = 0;
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl AsyncWrite for WarpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        match self.write_tx.send(buf.to_vec()) {
            Ok(()) => {
                self.notifier.notify();
                Poll::Ready(Ok(buf.len()))
            }
            Err(_) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "WARP stream is closed",
            ))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

enum Command {
    Dial {
        address: SocketAddr,
        reply: tokio::sync::oneshot::Sender<Result<WarpStream>>,
    },
    SetEndpoint(SocketAddr),
    Shutdown,
}

struct Conn {
    handle: SocketHandle,
    read_tx: UnboundedSender<Vec<u8>>,
    write_rx: UnboundedReceiver<Vec<u8>>,
    write_pending: Vec<u8>,
    write_offset: usize,
    closing: bool,
}

/// Owns the tunnel thread and the local SOCKS5 listener.
pub struct Tunnel {
    commands: UnboundedSender<Command>,
    notifier: Notifier,
    alive: Arc<AtomicBool>,
    socks_addr: SocketAddr,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl Tunnel {
    pub async fn spawn(
        private_key: [u8; 32],
        peer_key: [u8; 32],
        local_v4: Option<Ipv4Addr>,
        local_v6: Option<Ipv6Addr>,
        source: Option<Ipv6Addr>,
        initial_peer: SocketAddr,
    ) -> Result<Arc<Self>> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|error| anyhow!("bind WARP SOCKS5 listener: {error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| anyhow!("configure WARP SOCKS5 listener: {error}"))?;
        let socks_addr = listener
            .local_addr()
            .map_err(|error| anyhow!("read WARP SOCKS5 address: {error}"))?;
        let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
        let alive = Arc::new(AtomicBool::new(true));
        let notifier = Notifier::new();
        let thread_notifier = notifier.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let alive_thread = alive.clone();
        let join = std::thread::Builder::new()
            .name("warp-tunnel".to_string())
            .spawn(move || {
                let result = run_tunnel(
                    private_key,
                    peer_key,
                    local_v4,
                    local_v6,
                    source,
                    initial_peer,
                    command_rx,
                    thread_notifier,
                    alive_thread,
                    &ready_tx,
                );
                if let Err(error) = result {
                    let _ = ready_tx.send(Err(error));
                }
            })
            .map_err(|error| anyhow!("start WARP tunnel thread: {error}"))?;
        let ready =
            tokio::task::spawn_blocking(move || ready_rx.recv_timeout(StdDuration::from_secs(5)))
                .await
                .map_err(|error| anyhow!("join WARP startup: {error}"))?;
        match ready {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                alive.store(false, Ordering::Relaxed);
                bail!("{error}");
            }
            Err(_) => {
                alive.store(false, Ordering::Relaxed);
                bail!("WARP tunnel did not start");
            }
        }
        let tunnel = Arc::new(Self {
            commands: command_tx,
            notifier,
            alive,
            socks_addr,
            join: Mutex::new(Some(join)),
        });
        let weak = Arc::downgrade(&tunnel);
        let runtime = tokio::net::TcpListener::from_std(listener)
            .map_err(|error| anyhow!("adopt WARP SOCKS5 listener: {error}"))?;
        tokio::spawn(async move {
            socks_accept_loop(runtime, weak).await;
        });
        Ok(tunnel)
    }

    pub fn socks_addr(&self) -> SocketAddr {
        self.socks_addr
    }

    pub fn socks_url(&self) -> String {
        format!("socks5h://{}", self.socks_addr)
    }

    pub fn set_endpoint(&self, address: SocketAddr) {
        if self.commands.send(Command::SetEndpoint(address)).is_ok() {
            self.notifier.notify();
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub async fn dial_str(&self, address: &str) -> Result<WarpStream> {
        let target: SocketAddr = address
            .parse()
            .map_err(|_| anyhow!("invalid WARP dial target {address:?}"))?;
        self.dial(target).await
    }

    pub async fn dial(&self, address: SocketAddr) -> Result<WarpStream> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.commands
            .send(Command::Dial {
                address,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("WARP tunnel is closed"))?;
        self.notifier.notify();
        reply_rx
            .await
            .map_err(|_| anyhow!("WARP tunnel dropped the dial request"))?
    }

    pub fn close(&self) {
        self.alive.store(false, Ordering::Relaxed);
        let _ = self.commands.send(Command::Shutdown);
        self.notifier.notify();
        if let Some(join) = self.join.lock().take() {
            let _ = join.join();
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        let _ = self.commands.send(Command::Shutdown);
        self.notifier.notify();
        if let Some(join) = self.join.get_mut().take() {
            let _ = join.join();
        }
    }
}

/// Directly dials through a userspace WARP tunnel without the loopback SOCKS hop.
pub struct TunnelDialer {
    tunnel: Arc<Tunnel>,
}

impl TunnelDialer {
    pub fn new(tunnel: Arc<Tunnel>) -> Self {
        Self { tunnel }
    }
}

#[async_trait::async_trait]
impl crate::httpx::Dialer for TunnelDialer {
    async fn dial(&self, address: &str) -> Result<crate::httpx::BoxStream> {
        let target = if let Ok(address) = address.parse::<SocketAddr>() {
            address
        } else {
            let mut resolved = tokio::net::lookup_host(address)
                .await
                .map_err(|error| anyhow!("resolve WARP dial target {address:?}: {error}"))?;
            resolved
                .next()
                .ok_or_else(|| anyhow!("resolve WARP dial target {address:?}: no addresses"))?
        };
        let stream = self.tunnel.dial(target).await?;
        Ok(Box::new(stream))
    }
}

struct UdpEndpoints {
    v4: Option<Rc<UdpSocket>>,
    v6: Option<Rc<UdpSocket>>,
}

impl UdpEndpoints {
    fn bind(source: Option<Ipv6Addr>) -> Result<Self> {
        let v4 = bind_udp((Ipv4Addr::UNSPECIFIED, 0).into());
        let v6 = match source {
            Some(address) => bind_udp((address, 0).into()),
            None => bind_udp((Ipv6Addr::UNSPECIFIED, 0).into()),
        };
        if v4.is_none() && v6.is_none() {
            bail!("could not open a UDP socket for WARP");
        }
        Ok(Self {
            v4: v4.map(Rc::new),
            v6: v6.map(Rc::new),
        })
    }

    fn socket_for(&self, peer: SocketAddr) -> Option<Rc<UdpSocket>> {
        if peer.is_ipv4() {
            self.v4.clone().or_else(|| self.v6.clone())
        } else {
            self.v6.clone().or_else(|| self.v4.clone())
        }
    }

    fn receive(&self, buffer: &mut [u8]) -> Option<(usize, SocketAddr)> {
        for socket in [self.v4.as_ref(), self.v6.as_ref()].into_iter().flatten() {
            match socket.recv_from(buffer) {
                Ok((size, address)) => return Some((size, address)),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => continue,
            }
        }
        None
    }
}

fn bind_udp(address: SocketAddr) -> Option<UdpSocket> {
    let socket = UdpSocket::bind(address).ok()?;
    socket.set_nonblocking(true).ok()?;
    tune_udp_socket(&socket);
    Some(socket)
}

#[cfg(unix)]
fn tune_udp_socket(socket: &UdpSocket) {
    use std::os::unix::io::AsRawFd;
    const BUFFER: libc::c_int = 4 * 1024 * 1024;
    let fd = socket.as_raw_fd();
    for option in [libc::SO_RCVBUF, libc::SO_SNDBUF] {
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                option,
                &BUFFER as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

#[cfg(not(unix))]
fn tune_udp_socket(_socket: &UdpSocket) {}

impl Notifier {
    fn wait(&self, udp: &UdpEndpoints, timeout: StdDuration) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let mut fds = [libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            }; 3];
            let mut count = 0usize;
            if let Some(wake) = &self.wake {
                fds[count] = libc::pollfd {
                    fd: wake.fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                count += 1;
            }
            for socket in [udp.v4.as_ref(), udp.v6.as_ref()].into_iter().flatten() {
                fds[count] = libc::pollfd {
                    fd: socket.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                count += 1;
            }
            if count == 0 {
                std::thread::sleep(timeout);
                return;
            }
            let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, millis) };
            if ready > 0 {
                self.drain();
            }
        }
        #[cfg(not(unix))]
        {
            let _ = udp;
            std::thread::sleep(TICK.min(timeout));
        }
    }
}

struct QueueRxToken {
    packet: Vec<u8>,
}

impl RxToken for QueueRxToken {
    fn consume<R, F>(mut self, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        f(&mut self.packet)
    }
}

struct WarpTxToken {
    tunn: Rc<RefCell<Tunn>>,
    udp: Option<Rc<UdpSocket>>,
    peer: SocketAddr,
}

impl TxToken for WarpTxToken {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let len = len.min(MTU);
        let mut packet = [0u8; MTU];
        let result = f(&mut packet[..len]);
        let mut output = [0u8; MTU + 256];
        let tunn_result = self
            .tunn
            .borrow_mut()
            .encapsulate(&packet[..len], &mut output);
        if let TunnResult::WriteToNetwork(datagram) = tunn_result {
            if let Some(udp) = self.udp.as_ref() {
                let _ = udp.send_to(datagram, self.peer);
            }
        }
        result
    }
}

struct WarpTunnelDevice {
    queue: VecDeque<Vec<u8>>,
    tunn: Rc<RefCell<Tunn>>,
    udp: UdpEndpoints,
    peer: SocketAddr,
}

impl WarpTunnelDevice {
    fn inject(&mut self, datagram: &[u8], source: SocketAddr) {
        let tunn = self.tunn.clone();
        let mut output = [0u8; MTU + 256];
        let mut borrow = tunn.borrow_mut();
        let result = borrow.decapsulate(Some(source.ip()), datagram, &mut output);
        match result {
            TunnResult::WriteToNetwork(packet) => self.send_datagram(packet),
            TunnResult::WriteToTunnelV4(packet, _) => self.queue.push_back(packet.to_vec()),
            TunnResult::WriteToTunnelV6(packet, _) => self.queue.push_back(packet.to_vec()),
            TunnResult::Done | TunnResult::Err(_) => {}
        }
        loop {
            let result = borrow.decapsulate(None, &[], &mut output);
            match result {
                TunnResult::WriteToNetwork(packet) => self.send_datagram(packet),
                TunnResult::WriteToTunnelV4(packet, _) => self.queue.push_back(packet.to_vec()),
                TunnResult::WriteToTunnelV6(packet, _) => self.queue.push_back(packet.to_vec()),
                TunnResult::Done | TunnResult::Err(_) => break,
            }
        }
    }

    fn update_timers(&mut self) {
        let tunn = self.tunn.clone();
        let mut output = [0u8; MTU + 256];
        let mut borrow = tunn.borrow_mut();
        loop {
            let result = borrow.update_timers(&mut output);
            match result {
                TunnResult::WriteToNetwork(packet) => self.send_datagram(packet),
                TunnResult::WriteToTunnelV4(packet, _) => self.queue.push_back(packet.to_vec()),
                TunnResult::WriteToTunnelV6(packet, _) => self.queue.push_back(packet.to_vec()),
                TunnResult::Done | TunnResult::Err(_) => break,
            }
        }
    }

    fn send_datagram(&self, datagram: &[u8]) {
        if let Some(udp) = self.udp.socket_for(self.peer) {
            let _ = udp.send_to(datagram, self.peer);
        }
    }

    fn set_peer(&mut self, peer: SocketAddr) {
        self.peer = peer;
    }
}

impl Device for WarpTunnelDevice {
    type RxToken<'a>
        = QueueRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = WarpTxToken
    where
        Self: 'a;

    fn receive(
        &mut self,
        _timestamp: SmolInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let packet = self.queue.pop_front()?;
        let udp = self.udp.socket_for(self.peer);
        Some((
            QueueRxToken { packet },
            WarpTxToken {
                tunn: self.tunn.clone(),
                udp,
                peer: self.peer,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        let udp = self.udp.socket_for(self.peer);
        Some(WarpTxToken {
            tunn: self.tunn.clone(),
            udp,
            peer: self.peer,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ip;
        capabilities.max_transmission_unit = MTU;
        capabilities.max_burst_size = None;
        capabilities.checksum.ipv4 = Checksum::Tx;
        capabilities.checksum.udp = Checksum::Tx;
        capabilities.checksum.tcp = Checksum::Tx;
        capabilities.checksum.icmpv4 = Checksum::Tx;
        capabilities.checksum.icmpv6 = Checksum::Tx;
        capabilities
    }
}

fn smol_now() -> SmolInstant {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    SmolInstant::from_millis(start.elapsed().as_millis() as i64)
}

struct StackState {
    interface: Interface,
    device: WarpTunnelDevice,
    sockets: SocketSet<'static>,
    next_id: u64,
    conns: HashMap<u64, Conn>,
    conn_ids: Vec<u64>,
    finished: Vec<u64>,
    read_buffer: Vec<u8>,
    dials: Vec<(SocketAddr, tokio::sync::oneshot::Sender<Result<WarpStream>>)>,
    notifier: Notifier,
}

#[allow(clippy::too_many_arguments)]
fn run_tunnel(
    private: [u8; 32],
    peer: [u8; 32],
    local_v4: Option<Ipv4Addr>,
    local_v6: Option<Ipv6Addr>,
    source: Option<Ipv6Addr>,
    initial_peer: SocketAddr,
    mut commands: UnboundedReceiver<Command>,
    notifier: Notifier,
    alive: Arc<AtomicBool>,
    ready: &std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    let tunn = Tunn::new(
        StaticSecret::from(private),
        PublicKey::from(peer),
        None,
        Some(25),
        0,
        None,
    )
    .map_err(|error| anyhow!("create WARP WireGuard tunnel: {error}"))?;
    let udp = UdpEndpoints::bind(source)?;
    let mut device = WarpTunnelDevice {
        queue: VecDeque::new(),
        tunn: Rc::new(RefCell::new(tunn)),
        udp,
        peer: initial_peer,
    };
    let mut config = IfaceConfig::new(HardwareAddress::Ip);
    config.random_seed = random_u64();
    let mut interface = Interface::new(config, &mut device, smol_now());
    interface.update_ip_addrs(|addresses| {
        if let Some(address) = local_v4 {
            let _ = addresses.push(IpCidr::new(IpAddress::Ipv4(address.into()), 32));
        }
        if let Some(address) = local_v6 {
            let _ = addresses.push(IpCidr::new(IpAddress::Ipv6(address.into()), 128));
        }
    });
    let mut state = StackState {
        interface,
        device,
        sockets: SocketSet::new(Vec::new()),
        next_id: 1,
        conns: HashMap::new(),
        conn_ids: Vec::new(),
        finished: Vec::new(),
        read_buffer: vec![0u8; 64 * 1024],
        dials: Vec::new(),
        notifier,
    };
    let mut buffer = vec![0u8; 65535];
    let mut last_tick = std::time::Instant::now();
    let _ = ready.send(Ok(()));
    while alive.load(Ordering::Relaxed) {
        loop {
            match commands.try_recv() {
                Ok(Command::Dial { address, reply }) => state.dials.push((address, reply)),
                Ok(Command::SetEndpoint(address)) => state.device.set_peer(address),
                Ok(Command::Shutdown) => return Ok(()),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        while let Some((size, source)) = state.device.udp.receive(&mut buffer) {
            state.device.inject(&buffer[..size], source);
        }
        if last_tick.elapsed() >= TIMER_INTERVAL {
            last_tick = std::time::Instant::now();
            state.device.update_timers();
        }
        service_dials(&mut state);
        let now = smol_now();
        state
            .interface
            .poll(now, &mut state.device, &mut state.sockets);
        service_conns(&mut state);
        state
            .interface
            .poll(now, &mut state.device, &mut state.sockets);
        let timeout = wait_timeout(&mut state);
        state.notifier.wait(&state.device.udp, timeout);
    }
    Ok(())
}

fn wait_timeout(state: &mut StackState) -> StdDuration {
    let now = smol_now();
    state
        .interface
        .poll_delay(now, &state.sockets)
        .map(|duration| StdDuration::from_micros(duration.total_micros()))
        .unwrap_or(TIMER_INTERVAL)
        .clamp(StdDuration::from_millis(1), TIMER_INTERVAL)
}

fn service_dials(state: &mut StackState) {
    let pending = std::mem::take(&mut state.dials);
    for (address, reply) in pending {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; TCP_RX_BUFFER]),
            tcp::SocketBuffer::new(vec![0u8; TCP_TX_BUFFER]),
        );
        socket.set_nagle_enabled(false);
        socket.set_ack_delay(None);
        let local_port = 20000 + (random_u16() % 40000);
        let result = socket.connect(
            state.interface.context(),
            smoltcp::wire::IpEndpoint::new(ip_address(address.ip()), address.port()),
            local_port,
        );
        if let Err(error) = result {
            let _ = reply.send(Err(anyhow!("connect WARP TCP socket: {error:?}")));
            continue;
        }
        let handle = state.sockets.add(socket);
        let (read_tx, read_rx) = tokio::sync::mpsc::unbounded_channel();
        let (write_tx, write_rx) = tokio::sync::mpsc::unbounded_channel();
        let id = state.next_id;
        state.next_id += 1;
        state.conns.insert(
            id,
            Conn {
                handle,
                read_tx,
                write_rx,
                write_pending: Vec::new(),
                write_offset: 0,
                closing: false,
            },
        );
        let _ = reply.send(Ok(WarpStream::new(
            read_rx,
            write_tx,
            state.notifier.clone(),
        )));
    }
}

fn service_conns(state: &mut StackState) {
    let StackState {
        sockets,
        conns,
        conn_ids,
        finished,
        read_buffer,
        ..
    } = state;
    conn_ids.clear();
    conn_ids.extend(conns.keys().copied());
    finished.clear();
    for &id in conn_ids.iter() {
        let Some(conn) = conns.get_mut(&id) else {
            continue;
        };
        let socket = sockets.get_mut::<tcp::Socket>(conn.handle);
        if socket.can_recv() {
            loop {
                if !socket.can_recv() {
                    break;
                }
                match socket.recv_slice(read_buffer.as_mut_slice()) {
                    Ok(0) => break,
                    Ok(size) => {
                        let chunk = read_buffer[..size].to_vec();
                        if conn.read_tx.send(chunk).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        if socket.may_send() {
            loop {
                if conn.write_offset < conn.write_pending.len() {
                    match socket.send_slice(&conn.write_pending[conn.write_offset..]) {
                        Ok(0) => break,
                        Ok(size) => {
                            conn.write_offset += size;
                            if conn.write_offset >= conn.write_pending.len() {
                                conn.write_pending.clear();
                                conn.write_offset = 0;
                            } else {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                } else if conn.closing {
                    break;
                } else {
                    match conn.write_rx.try_recv() {
                        Ok(chunk) => {
                            conn.write_pending = chunk;
                            conn.write_offset = 0;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            conn.closing = true;
                        }
                    }
                }
            }
            if conn.closing && conn.write_offset >= conn.write_pending.len() {
                socket.close();
            }
        }
        if !socket.is_open()
            && !matches!(
                socket.state(),
                tcp::State::SynSent | tcp::State::SynReceived
            )
        {
            finished.push(id);
        }
    }
    for &id in finished.iter() {
        if let Some(conn) = conns.remove(&id) {
            sockets.remove(conn.handle);
        }
    }
}

async fn socks_accept_loop(listener: tokio::net::TcpListener, tunnel: Weak<Tunnel>) {
    loop {
        let accepted = listener.accept().await;
        let Ok((stream, _)) = accepted else {
            break;
        };
        let Some(tunnel) = tunnel.upgrade() else {
            break;
        };
        tokio::spawn(async move {
            let _ = handle_socks(stream, tunnel).await;
        });
    }
}

async fn handle_socks(mut client: tokio::net::TcpStream, tunnel: Arc<Tunnel>) -> Result<()> {
    let _ = client.set_nodelay(true);
    let mut header = [0u8; 2];
    client.read_exact(&mut header).await?;
    if header[0] != 5 {
        bail!("unsupported SOCKS version");
    }
    let mut methods = vec![0u8; header[1] as usize];
    client.read_exact(&mut methods).await?;
    client.write_all(&[5, 0]).await?;
    let mut request = [0u8; 4];
    client.read_exact(&mut request).await?;
    if request[0] != 5 || request[1] != 1 {
        bail!("unsupported SOCKS command");
    }
    let address = match request[3] {
        1 => {
            let mut octets = [0u8; 4];
            client.read_exact(&mut octets).await?;
            IpAddr::V4(Ipv4Addr::from(octets))
        }
        3 => {
            let mut length = [0u8; 1];
            client.read_exact(&mut length).await?;
            let mut name = vec![0u8; length[0] as usize];
            client.read_exact(&mut name).await?;
            let name = String::from_utf8_lossy(&name).to_string();
            let mut port = [0u8; 2];
            client.read_exact(&mut port).await?;
            let port = u16::from_be_bytes(port);
            let mut resolved = tokio::net::lookup_host((name.as_str(), port)).await?;
            let address = resolved
                .next()
                .ok_or_else(|| anyhow!("resolve SOCKS5 target"))?;
            client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
            let mut remote = tunnel.dial(address).await?;
            let _ = tokio::io::copy_bidirectional_with_sizes(
                &mut client,
                &mut remote,
                64 * 1024,
                64 * 1024,
            )
            .await;
            return Ok(());
        }
        4 => {
            let mut octets = [0u8; 16];
            client.read_exact(&mut octets).await?;
            IpAddr::V6(Ipv6Addr::from(octets))
        }
        _ => bail!("unsupported SOCKS address type"),
    };
    let mut port = [0u8; 2];
    client.read_exact(&mut port).await?;
    let port = u16::from_be_bytes(port);
    let target = SocketAddr::new(address, port);
    let mut remote = tunnel.dial(target).await?;
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    let _ =
        tokio::io::copy_bidirectional_with_sizes(&mut client, &mut remote, 64 * 1024, 64 * 1024)
            .await;
    Ok(())
}

fn ip_address(value: IpAddr) -> IpAddress {
    match value {
        IpAddr::V4(address) => IpAddress::Ipv4(address.into()),
        IpAddr::V6(address) => IpAddress::Ipv6(address.into()),
    }
}

fn random_u16() -> u16 {
    use rand::Rng;
    rand::thread_rng().gen()
}

fn random_u64() -> u64 {
    use rand::Rng;
    rand::thread_rng().gen()
}

static PROBE_TLS: OnceLock<std::result::Result<Arc<rustls::ClientConfig>, String>> =
    OnceLock::new();

/// Reads the tunnel's public egress address from the Cloudflare trace endpoint.
pub async fn probe_trace(
    tunnel: &Tunnel,
    address: SocketAddr,
    server_name: &str,
) -> Result<IpAddr> {
    let stream = tunnel.dial(address).await?;
    let config = PROBE_TLS
        .get_or_init(|| {
            crate::httpx::bun::bun_tls_config()
                .map(Arc::new)
                .map_err(|error| error.to_string())
        })
        .clone()
        .map_err(|error| anyhow!("WARP probe TLS config: {error}"))?;
    let connector = tokio_rustls::TlsConnector::from(config);
    let server: rustls_pki_types::ServerName<'static> = server_name
        .to_string()
        .try_into()
        .map_err(|_| anyhow!("invalid WARP probe server name"))?;
    let mut tls = connector
        .connect(server, stream)
        .await
        .map_err(|error| anyhow!("WARP probe TLS handshake failed: {error}"))?;
    let host = address.ip().to_string();
    let host = if address.ip().is_ipv6() {
        format!("[{host}]")
    } else {
        host
    };
    let request = format!(
        "GET /cdn-cgi/trace HTTP/1.1\r\nHost: {host}\r\nUser-Agent: opencode2api\r\nAccept: text/plain\r\nConnection: close\r\n\r\n"
    );
    tls.write_all(request.as_bytes()).await?;
    tls.flush().await?;
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let size = tls.read(&mut chunk).await?;
        if size == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..size]);
        if trace_ready(&response) {
            return parse_trace(&response).map_err(|error| anyhow!("WARP probe: {error}"));
        }
        if response.len() > 128 * 1024 {
            break;
        }
    }
    parse_trace(&response).map_err(|error| anyhow!("WARP probe: {error}"))
}

fn trace_ready(response: &[u8]) -> bool {
    let text = String::from_utf8_lossy(response);
    let body = match text.find("\r\n\r\n") {
        Some(index) => &text[index + 4..],
        None => match text.find("\n\n") {
            Some(index) => &text[index + 2..],
            None => return false,
        },
    };
    let mut has_ip = false;
    let mut has_warp = false;
    for raw_line in body.split_inclusive('\n') {
        if !raw_line.ends_with('\n') {
            continue;
        }
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if let Some((key, _)) = line.split_once('=') {
            match key.trim() {
                "ip" => has_ip = true,
                "warp" => has_warp = true,
                _ => {}
            }
        }
    }
    has_ip && has_warp
}

pub fn parse_trace(response: &[u8]) -> Result<IpAddr> {
    let text = String::from_utf8_lossy(response);
    let body = match text.find("\r\n\r\n") {
        Some(index) => &text[index + 4..],
        None => match text.find("\n\n") {
            Some(index) => &text[index + 2..],
            None => text.as_ref(),
        },
    };
    let mut raw_ip = String::new();
    let mut warp_enabled = false;
    for line in body.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "ip" => raw_ip = value.trim().to_string(),
            "warp" => warp_enabled = value.trim() == "on",
            _ => {}
        }
    }
    if !warp_enabled {
        return Err(anyhow!("Cloudflare trace reports warp=off"));
    }
    let address: IpAddr = raw_ip
        .parse()
        .map_err(|_| anyhow!("invalid trace IP {raw_ip:?}"))?;
    let public = match address {
        IpAddr::V4(addr) => !(addr.is_private() || addr.is_loopback() || addr.is_link_local()),
        IpAddr::V6(addr) => {
            !(addr.is_loopback()
                || addr.is_unique_local()
                || addr.is_unicast_link_local()
                || addr.is_unspecified())
        }
    };
    if !public {
        return Err(anyhow!("trace returned non-public address {address}"));
    }
    Ok(address)
}
