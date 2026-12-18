//! LocalSend v2 discovery and transfers run on a dedicated event loop.
mod receive;
mod send;
mod transport;

use anyhow::{Context, Result};
use hyper::{Body, Response, service::service_fn};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    cell::RefCell,
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::{mpsc, oneshot, watch},
    time::timeout,
};
pub use transport::Peer;
use transport::{Device, IDLE, PORT, Transport};

#[derive(Clone, Debug, PartialEq)]
pub struct Transfer {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub pending: bool,
    pub progress: Option<f64>,
}

#[derive(Default)]
struct Display {
    transfer: Option<Transfer>,
    peers: Vec<Peer>,
    error: Option<String>,
    notify: Option<watch::Sender<u64>>,
}

impl Display {
    fn wake(&self) {
        if let Some(ref tx) = self.notify {
            tx.send_modify(|seq| *seq = seq.wrapping_add(1));
        }
    }
}

pub struct Client {
    display: Arc<Mutex<Display>>,
    commands: mpsc::UnboundedSender<Command>,
    worker: RefCell<Option<std::thread::JoinHandle<()>>>,
    notify_rx: RefCell<Option<watch::Receiver<u64>>>,
}
enum Command {
    Shutdown,
    Discover,
    Decide(String, bool),
    Send(Peer, Vec<PathBuf>),
}

impl Client {
    pub fn start() -> Self {
        let (notify_tx, notify_rx) = watch::channel(0u64);
        let display = Arc::new(Mutex::new(Display {
            notify: Some(notify_tx),
            ..Display::default()
        }));
        let (commands, rx) = mpsc::unbounded_channel();
        let state = display.clone();
        let worker = std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(anyhow::Error::from)
                .and_then(|rt| tokio::task::LocalSet::new().block_on(&rt, run(state.clone(), rx)));
            if let Err(err) = result {
                eprintln!("ReIsland LocalSend: {err:#}");
                let mut guard = state.lock().unwrap();
                guard.error = Some(format!("LocalSend unavailable · {err}"));
                guard.wake();
            }
        });
        Self {
            display,
            commands,
            worker: RefCell::new(Some(worker)),
            notify_rx: RefCell::new(Some(notify_rx)),
        }
    }
    pub fn take_notifier(&self) -> Option<watch::Receiver<u64>> {
        self.notify_rx.borrow_mut().take()
    }
    pub fn shutdown(&self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(worker) = self.worker.borrow_mut().take() {
            let _ = worker.join();
        }
    }
    pub fn transfer(&self) -> Option<Transfer> {
        self.display.lock().unwrap().transfer.clone()
    }
    pub fn peers(&self) -> Vec<Peer> {
        self.display.lock().unwrap().peers.clone()
    }
    pub fn error(&self) -> Option<String> {
        self.display.lock().unwrap().error.take()
    }
    pub fn discover(&self) -> bool {
        self.commands.send(Command::Discover).is_ok()
    }
    pub fn decide(&self, id: String, accept: bool) {
        let _ = self.commands.send(Command::Decide(id, accept));
    }
    pub fn send(&self, peer: Peer, paths: Vec<PathBuf>) {
        let _ = self.commands.send(Command::Send(peer, paths));
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileInfo {
    id: String,
    file_name: String,
    size: u64,
    #[serde(default)]
    file_type: String,
    sha256: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Offer {
    info: Device,
    files: HashMap<String, FileInfo>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Grant {
    session_id: String,
    files: HashMap<String, String>,
}

struct Job {
    id: String,
    cancel: watch::Sender<bool>,
    decision: Option<oneshot::Sender<bool>>,
    incoming: Option<receive::Incoming>,
    total: u64,
    done: u64,
    touched: Instant,
}
struct Network {
    home: PathBuf,
    tls: Transport,
    display: Arc<Mutex<Display>>,
    peers: RefCell<HashMap<String, (Peer, Instant)>>,
    job: RefCell<Option<Job>>,
}
fn token() -> String {
    gtk::glib::uuid_string_random().to_string()
}

impl Network {
    fn begin(
        &self,
        title: String,
        detail: String,
        total: u64,
        decision: Option<oneshot::Sender<bool>>,
    ) -> (String, watch::Receiver<bool>) {
        let id = token();
        let (cancel, rx) = watch::channel(false);
        let mut guard = self.display.lock().unwrap();
        guard.transfer = Some(Transfer {
            id: id.clone(),
            title,
            detail,
            pending: decision.is_some(),
            progress: None,
        });
        guard.wake();
        drop(guard);
        self.job.replace(Some(Job {
            id: id.clone(),
            cancel,
            decision,
            incoming: None,
            total,
            done: 0,
            touched: Instant::now(),
        }));
        (id, rx)
    }
    fn finish(&self, id: &str, error: Option<String>) {
        if self.job.borrow().as_ref().is_some_and(|j| j.id == id) {
            self.job.borrow_mut().take();
            let mut display = self.display.lock().unwrap();
            display.transfer = None;
            display.error = error;
            display.wake();
        }
    }
    fn advance(&self, id: &str, bytes: u64) {
        let mut job = self.job.borrow_mut();
        if let Some(j) = job.as_mut().filter(|j| j.id == id) {
            j.done = j.done.saturating_add(bytes);
            j.touched = Instant::now();
            let mut guard = self.display.lock().unwrap();
            if let Some(t) = guard.transfer.as_mut() {
                t.progress = Some(if j.total == 0 {
                    0.0
                } else {
                    j.done as f64 / j.total as f64
                });
                guard.wake();
            }
        }
    }
    fn remember(&self, info: Device, ip: IpAddr) -> Option<Peer> {
        if info.fingerprint == self.tls.info.fingerprint
            || info.fingerprint.is_empty()
            || info.alias.trim().is_empty()
            || info.alias.len() > 512
            || info.fingerprint.len() > 256
            || info.port == 0
            || !matches!(info.protocol.as_str(), "http" | "https")
            || !info.version.starts_with("2.")
        {
            return None;
        }
        let peer = Peer {
            addr: SocketAddr::new(ip, info.port),
            info,
        };
        let mut peers = self.peers.borrow_mut();
        if peers.len() < 512 || peers.contains_key(&peer.info.fingerprint) {
            peers.insert(
                peer.info.fingerprint.clone(),
                (peer.clone(), Instant::now()),
            );
        }
        drop(peers);
        self.refresh_peers();
        Some(peer)
    }
    fn refresh_peers(&self) {
        let mut peers = self.peers.borrow_mut();
        peers.retain(|_, (_, seen)| seen.elapsed() < Duration::from_secs(135));
        let mut list: Vec<_> = peers.values().map(|(p, _)| p.clone()).collect();
        list.sort_by(|a, b| (&a.info.alias, a.addr).cmp(&(&b.info.alias, b.addr)));
        let mut guard = self.display.lock().unwrap();
        if guard.peers != list {
            guard.peers = list;
            guard.wake();
        }
    }
}

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);

/// Refresh memberships after sleep, Wi-Fi changes, or starting the island offline.
fn refresh_interfaces(socket: &UdpSocket, joined: &mut Vec<Ipv4Addr>) {
    use nix::{ifaddrs::getifaddrs, net::if_::InterfaceFlags};
    let Ok(all) = getifaddrs() else { return };
    let eligible = InterfaceFlags::IFF_UP | InterfaceFlags::IFF_MULTICAST;
    let current: Vec<_> = all
        .filter(|i| i.flags.contains(eligible))
        .filter_map(|i| i.address?.as_sockaddr_in().map(|a| a.ip()))
        .collect();
    joined.retain(|ip| {
        if current.contains(ip) {
            return true;
        }
        let _ = socket.leave_multicast_v4(GROUP, *ip);
        false
    });
    for ip in current {
        if !joined.contains(&ip) && socket.join_multicast_v4(GROUP, ip).is_ok() {
            joined.push(ip);
        }
    }
}

async fn announce(net: &Network, socket: &UdpSocket, interfaces: &[Ipv4Addr], request_reply: bool) {
    let mut msg = json!(net.tls.info);
    msg["announce"] = json!(request_reply);
    let bytes = msg.to_string();
    for ip in interfaces {
        if socket2::SockRef::from(socket)
            .set_multicast_if_v4(ip)
            .is_ok()
        {
            let _ = socket.send_to(bytes.as_bytes(), (GROUP, PORT)).await;
        }
    }
}

#[derive(Clone, Copy)]
struct LocalExecutor;
impl<F: std::future::Future<Output = ()> + 'static> hyper::rt::Executor<F> for LocalExecutor {
    fn execute(&self, future: F) {
        tokio::task::spawn_local(future);
    }
}

async fn serve_peer(net: Rc<Network>, stream: tokio::net::TcpStream, ip: IpAddr) {
    let Ok(Ok(stream)) = timeout(Duration::from_secs(8), net.tls.acceptor.accept(stream)).await
    else {
        return;
    };
    let service = service_fn(move |request| receive::handle(net.clone(), ip, request));
    let _ = hyper::server::conn::Http::new()
        .with_executor(LocalExecutor)
        .http1_only(true)
        .http1_header_read_timeout(Duration::from_secs(15))
        .serve_connection(stream, service)
        .await;
}

fn handle_announcement(
    net: &Rc<Network>,
    udp: &Rc<UdpSocket>,
    interfaces: &[Ipv4Addr],
    slots: &Arc<tokio::sync::Semaphore>,
    packet: &[u8],
    ip: IpAddr,
) {
    #[derive(Deserialize)]
    struct Announcement {
        #[serde(flatten)]
        device: Device,
        #[serde(default)]
        announce: bool,
    }
    let Ok(message) = serde_json::from_slice::<Announcement>(packet) else {
        return;
    };
    let Some(peer) = net.remember(message.device, ip) else {
        return;
    };
    if !message.announce {
        return;
    }
    let Ok(permit) = slots.clone().try_acquire_owned() else {
        return;
    };
    let (net, udp, interfaces) = (net.clone(), udp.clone(), interfaces.to_vec());
    tokio::task::spawn_local(async move {
        let _permit = permit;
        if !register(net.clone(), peer).await {
            announce(&net, &udp, &interfaces, false).await;
        }
    });
}

async fn register(net: Rc<Network>, peer: Peer) -> bool {
    let bytes = json!(net.tls.info).to_string();
    let size = bytes.len();
    timeout(
        Duration::from_secs(4),
        net.tls
            .post(&peer, "register", Body::from(bytes), size as u64, false),
    )
    .await
    .is_ok_and(|r| r.is_ok_and(|reply| reply.status().is_success()))
}

fn act(net: &Rc<Network>, cmd: Command) {
    match cmd {
        Command::Discover | Command::Shutdown => {
            unreachable!("Discovery is handled by the socket loop")
        }
        Command::Decide(id, accept) => {
            if let Some(job) = net.job.borrow_mut().as_mut().filter(|j| j.id == id) {
                if let Some(tx) = job.decision.take() {
                    let _ = tx.send(accept);
                } else if !accept {
                    job.cancel.send_replace(true);
                }
            }
            if !accept {
                net.finish(&id, None);
            }
        }
        Command::Send(peer, paths) => {
            if net.job.borrow().is_none() {
                let (id, rx) = net.begin(
                    format!("Sending to {}", peer.info.alias),
                    "Waiting for approval".into(),
                    0,
                    None,
                );
                tokio::task::spawn_local(send::upload(net.clone(), id, rx, peer, paths));
            } else {
                let mut guard = net.display.lock().unwrap();
                guard.error = Some("Another transfer is in progress".into());
                guard.wake();
            }
        }
    }
}

async fn run(
    display: Arc<Mutex<Display>>,
    mut commands: mpsc::UnboundedReceiver<Command>,
) -> Result<()> {
    // When the standalone app owns the default TCP port, advertise a distinct receiver.
    let tcp = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT)).await {
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).await?
        }
        res => res?,
    };
    let home = PathBuf::from(std::env::var_os("HOME").context("Missing home directory")?);
    let data_dir = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let tls = Transport::new(tcp.local_addr()?.port(), &data_dir.join("reisland"))?;
    let net = Rc::new(Network {
        home,
        tls,
        display,
        peers: RefCell::default(),
        job: RefCell::default(),
    });
    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    sock.set_reuse_address(true)?;
    if let Err(err) = sock.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into()) {
        if err.kind() != std::io::ErrorKind::AddrInUse {
            return Err(err.into());
        }
        // Peers can still answer our announcements via HTTPS registration.
        sock.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)).into())?;
    }
    let mut interfaces = Vec::new();
    sock.set_nonblocking(true)?;
    let udp = Rc::new(UdpSocket::from_std(sock.into())?);
    let registration_slots = Arc::new(tokio::sync::Semaphore::new(8));
    let mut buf = [0; 8192];
    let mut timer = tokio::time::interval(Duration::from_secs(45));
    let slots = Arc::new(tokio::sync::Semaphore::new(64));
    loop {
        tokio::select! {
            _=timer.tick()=>{
                net.refresh_peers();
                let expired=net.job.borrow().as_ref().filter(|j|j.touched.elapsed()>IDLE*2).map(|j|j.id.clone());
                if let Some(id)=expired { net.finish(&id,Some("Transfer timed out".into())); }
                refresh_interfaces(&udp,&mut interfaces);
                announce(&net,&udp,&interfaces,true).await;
            }
            packet=udp.recv_from(&mut buf)=>{
                let (n,addr)=packet?;
                handle_announcement(&net,&udp,&interfaces,&registration_slots,&buf[..n],addr.ip());
            }
            conn=tcp.accept()=>{
                let (stream,addr)=conn?;
                if let Ok(permit)=slots.clone().try_acquire_owned() {
                    let net=net.clone();
                    tokio::task::spawn_local(async move {
                        let _permit=permit;
                        serve_peer(net,stream,addr.ip()).await;
                    });
                }
            }
            cmd=commands.recv()=>match cmd {
                None | Some(Command::Shutdown)=>break,
                Some(Command::Discover)=>{refresh_interfaces(&udp,&mut interfaces); announce(&net,&udp,&interfaces,true).await;},
                Some(command)=>act(&net,command),
            }
        }
    }
    Ok(())
}

fn response(code: u16, body: impl Into<Body>) -> Response<Body> {
    Response::builder()
        .status(code)
        .header("content-type", "application/json")
        .body(body.into())
        .unwrap()
}

#[cfg(test)]
mod tests;
