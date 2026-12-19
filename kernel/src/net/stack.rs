use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use smoltcp::iface::{
    Config, Interface, PollIngressSingleResult, PollResult, SocketHandle, SocketSet,
};
use smoltcp::socket::{dhcpv4, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv4Cidr, Ipv6Address, Ipv6Cidr};

use crate::drivers::net::AnyNic;
use crate::drivers::net::{NetworkReady, READY_WORDS};
use crate::drivers::net::e1000e_min::NET as E1000E_NET;
use crate::drivers::net::i8255x::NET as I8255X_NET;
use crate::drivers::net::rtl8139::NET as RTL_NET;
use crate::net::socket::{Socket, SocketState, SocketTable};
use crate::net::types::*;
use crate::sync::mutex::Mutex;
use crate::{print, println};

pub const IF_MODE_NONE: u32 = 0;
pub const IF_MODE_STATIC: u32 = 1;
pub const IF_MODE_DHCP: u32 = 2;

pub const IF_STATE_DOWN: u32 = 0;
pub const IF_STATE_CONFIGURING: u32 = 1;
pub const IF_STATE_UP: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IfConfigUser {
    pub mode: u32,
    pub state: u32,
    pub ip: u32,
    pub prefix: u32,
    pub gateway: u32,
    pub dns: u32,
    pub mac: [u8; 6],
    pub _pad: [u8; 2],
}

impl Default for IfConfigUser {
    fn default() -> Self {
        Self {
            mode: IF_MODE_NONE,
            state: IF_STATE_DOWN,
            ip: 0,
            prefix: 0,
            gateway: 0,
            dns: 0,
            mac: [0; 6],
            _pad: [0; 2],
        }
    }
}

fn new_tcp_socket() -> tcp::Socket<'static> {
    let rx = tcp::SocketBuffer::new(vec![0u8; 65536]);
    let tx = tcp::SocketBuffer::new(vec![0u8; 65536]);
    tcp::Socket::new(rx, tx)
}

pub struct NetStack {
    pub iface: Interface,
    pub device: AnyNic,
    pub sockets: SocketSet<'static>,
    /// наш socket_id → (smoltcp handle, is_tcp)
    pub handles: Vec<Option<(SocketHandle, bool)>>,
    dhcp_handle: Option<SocketHandle>,
    if_mode: u32,
    if_state: u32,
    if_ip: Ipv4Address,
    if_prefix: u8,
    if_gw: Option<Ipv4Address>,
    if_dns: Option<Ipv4Address>,
    mac: [u8; 6],
}

#[derive(Clone, Copy, Default)]
pub struct NetPollOutcome {
    pub ready: NetworkReady,
    pub more_work: bool,
    pub budget_exhausted: bool,
}

impl NetStack {
    pub fn new(mut device: AnyNic) -> Self {
        let mac = device.mac();
        let config = Config::new(EthernetAddress(mac).into());
        let mut iface = Interface::new(config, &mut device, Instant::from_millis(0));

        // Always expose an RFC 4291 link-local IPv6 address derived from the
        // NIC MAC. Global IPv6 can be added later without replacing it.
        let ll = Ipv6Address::from_octets([0xfe,0x80,0,0,0,0,0,0,mac[0]^2,mac[1],mac[2],0xff,0xfe,mac[3],mac[4],mac[5]]);
        iface.update_ip_addrs(|addrs| { let _ = addrs.push(IpCidr::Ipv6(Ipv6Cidr::new(ll,64))); });

        // address via ifconfig static | dhcp

        let sockets = SocketSet::new(vec![]);

        Self {
            iface,
            device,
            sockets,
            handles: Vec::new(),
            dhcp_handle: None,
            if_mode: IF_MODE_NONE,
            if_state: IF_STATE_DOWN,
            if_ip: Ipv4Address::UNSPECIFIED,
            if_prefix: 0,
            if_gw: None,
            if_dns: None,
            mac,
        }
    }

    fn clear_ipv4(&mut self) {
        self.iface.update_ip_addrs(|addrs| {
            addrs.retain(|a| matches!(a, IpCidr::Ipv6(_)));
        });
        self.iface.routes_mut().remove_default_ipv4_route();
        self.if_ip = Ipv4Address::UNSPECIFIED;
        self.if_prefix = 0;
        self.if_gw = None;
        self.if_dns = None;
        self.if_state = IF_STATE_DOWN;
    }

    fn apply_ipv4(
        &mut self,
        cidr: Ipv4Cidr,
        gateway: Option<Ipv4Address>,
        dns: Option<Ipv4Address>,
    ) {
        if self.if_ip == cidr.address()
            && self.if_prefix == cidr.prefix_len()
            && self.if_gw == gateway
            && self.if_state == IF_STATE_UP
        {
            self.if_dns = dns;
            return;
        }
        self.iface.update_ip_addrs(|addrs| {
            addrs.retain(|a| matches!(a, IpCidr::Ipv6(_)));
            let _ = addrs.push(IpCidr::Ipv4(cidr));
        });
        self.iface.routes_mut().remove_default_ipv4_route();
        if let Some(gw) = gateway {
            let _ = self.iface.routes_mut().add_default_ipv4_route(gw);
        }
        self.if_ip = cidr.address();
        self.if_prefix = cidr.prefix_len();
        self.if_gw = gateway;
        self.if_dns = dns;
        self.if_state = IF_STATE_UP;
        log::debug!(
            "if up {}/{} gw={:?} dns={:?}",
            cidr.address(),
            cidr.prefix_len(),
            gateway,
            dns
        );
    }

    pub fn set_static(
        &mut self,
        ip: Ipv4Address,
        prefix: u8,
        gateway: Option<Ipv4Address>,
        dns: Option<Ipv4Address>,
    ) -> Result<(), &'static str> {
        if prefix > 32 {
            return Err("bad prefix");
        }
        if let Some(h) = self.dhcp_handle.take() {
            self.sockets.remove(h);
        }
        self.if_mode = IF_MODE_STATIC;
        let cidr = Ipv4Cidr::new(ip, prefix);
        self.apply_ipv4(cidr, gateway, dns);
        Ok(())
    }

    pub fn start_dhcp(&mut self) {
        self.clear_ipv4();
        self.if_mode = IF_MODE_DHCP;
        self.if_state = IF_STATE_CONFIGURING;
        if self.dhcp_handle.is_none() {
            let sock = dhcpv4::Socket::new();
            self.dhcp_handle = Some(self.sockets.add(sock));
        } else if let Some(h) = self.dhcp_handle {
            self.sockets.get_mut::<dhcpv4::Socket>(h).reset();
        }
        crate::println!(
            "net: DHCP start MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            self.mac[0],
            self.mac[1],
            self.mac[2],
            self.mac[3],
            self.mac[4],
            self.mac[5]
        );
    }

    fn process_dhcp(&mut self) {
        let Some(h) = self.dhcp_handle else {
            return;
        };
        let event = self.sockets.get_mut::<dhcpv4::Socket>(h).poll();
        let (addr, router, dns) = match event {
            Some(dhcpv4::Event::Configured(cfg)) => {
                crate::println!(
                    "DHCP Configured {} gw={:?} dns={:?}",
                    cfg.address,
                    cfg.router,
                    cfg.dns_servers.first()
                );
                (
                    Some(cfg.address),
                    cfg.router,
                    cfg.dns_servers.first().copied(),
                )
            }
            Some(dhcpv4::Event::Deconfigured) => {
                // First poll after Socket::new always emits this. Also lease-loss.
                // Do not strip a live IPv4 — TCP would die with
                // "source IP address no longer available".
                log::debug!(
                    "DHCP Deconfigured (keep ip={} state={})",
                    self.if_ip,
                    self.if_state
                );
                if self.if_state != IF_STATE_UP {
                    self.clear_ipv4();
                    if self.if_mode == IF_MODE_DHCP {
                        self.if_state = IF_STATE_CONFIGURING;
                    }
                }
                return;
            }
            None => return,
        };
        if let Some(addr) = addr {
            self.apply_ipv4(addr, router, dns);
            self.if_mode = IF_MODE_DHCP;
        }
    }

    pub fn snapshot(&self) -> IfConfigUser {
        IfConfigUser {
            mode: self.if_mode,
            state: self.if_state,
            ip: u32::from_be_bytes(self.if_ip.octets()),
            prefix: self.if_prefix as u32,
            gateway: self
                .if_gw
                .map(|g| u32::from_be_bytes(g.octets()))
                .unwrap_or(0),
            dns: self
                .if_dns
                .map(|d| u32::from_be_bytes(d.octets()))
                .unwrap_or(0),
            mac: self.mac,
            _pad: [0; 2],
        }
    }

    fn readiness(&self) -> NetworkReady {
        let mut ready = NetworkReady::default();
        let table = crate::net::SOCKET_TABLE.try_lock();
        for (index, mapping) in self.handles.iter().enumerate() {
            let Some((handle, is_tcp)) = mapping else {
                continue;
            };
            let socket_id = index + 1;
            if socket_id > READY_WORDS * 32 {
                break;
            }
            let word = (socket_id - 1) / 32;
            let bit = 1u32 << ((socket_id - 1) & 31);
            if *is_tcp {
                let socket = self.sockets.get::<tcp::Socket>(*handle);
                let listening = table
                    .as_ref()
                    .and_then(|table| table.get(socket_id))
                    .is_some_and(|meta| meta.state == SocketState::Listening);
                let read_ready = if listening {
                    matches!(socket.state(), tcp::State::Established | tcp::State::CloseWait)
                } else {
                    socket.can_recv() || !socket.may_recv()
                };
                if read_ready {
                    ready.read[word] |= bit;
                }
                if socket.can_send() || !socket.may_send() {
                    ready.write[word] |= bit;
                }
            } else {
                let socket = self.sockets.get::<udp::Socket>(*handle);
                if socket.can_recv() {
                    ready.read[word] |= bit;
                }
                if socket.can_send() {
                    ready.write[word] |= bit;
                }
            }
        }
        ready
    }

    /// Bounded ingress/egress processing for IRQ and dedicated-CPU bottom
    /// halves. The packet budget prevents one busy flow from monopolising a
    /// CPU or the NET_STACK lock.
    pub fn poll_budgeted(&mut self, timestamp_ms: i64, budget: usize) -> NetPollOutcome {
        // Socket close must not block a userspace runtime thread on NET_STACK.
        // Drain handles queued by close_descriptor() while we already own the
        // stack and before smoltcp polls the socket set.
        if let Some(mut pending) = PENDING_SOCKET_REMOVALS.try_lock() {
            while let Some(id) = pending.pop() {
                self.remove_handle(id);
            }
        }

        let ts = Instant::from_millis(timestamp_ms);
        self.iface.poll_maintenance(ts);
        let mut consumed = 0usize;
        while consumed < budget.max(1) {
            match self
                .iface
                .poll_ingress_single(ts, &mut self.device, &mut self.sockets)
            {
                PollIngressSingleResult::None => break,
                PollIngressSingleResult::PacketProcessed
                | PollIngressSingleResult::SocketStateChanged => {}
            }
            consumed += 1;
        }
        let budget_exhausted = consumed == budget.max(1);
        for _ in 0..2 {
            match self
                .iface
                .poll_egress(ts, &mut self.device, &mut self.sockets)
            {
                PollResult::None => break,
                PollResult::SocketStateChanged => {}
            }
        }
        self.process_dhcp();

        let delay_ms = self
            .iface
            .poll_delay(ts, &self.sockets)
            .map(|delay| delay.total_millis())
            .unwrap_or(1000)
            .clamp(1, 1000);
        crate::drivers::net::set_next_poll_ms(
            (timestamp_ms.max(0) as u64).saturating_add(delay_ms),
        );
        self.device.rearm_interrupts();

        NetPollOutcome {
            // Always sample readiness. A task may have blocked only because
            // NET_STACK was briefly owned by this worker, even if this pass
            // itself consumed no packet.
            ready: self.readiness(),
            more_work: budget_exhausted,
            budget_exhausted,
        }
    }

    /// Compatibility entry used by socket syscalls. It is now bounded too, so
    /// no syscall can hold NET_STACK and the giant lock for an unbounded burst.
    pub fn poll(&mut self, timestamp_ms: i64) {
        let _ = self.poll_budgeted(timestamp_ms, 64);
    }

    /// Создать smoltcp-сокет и вернуть (наш id, smoltcp handle)
    pub fn create_socket(
        &mut self,
        domain: u16,
        ty: u16,
        protocol: u8,
    ) -> Option<(usize, SocketHandle)> {
        if domain != AF_INET && domain != AF_INET6 {
            return None;
        }

        let handle = match ty {
            SOCK_STREAM => {
                // TCP
                self.sockets.add(new_tcp_socket())
            }
            SOCK_DGRAM => {
                // UDP
                let rx =
                    udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 32], vec![0u8; 65536]);
                let tx =
                    udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 32], vec![0u8; 65536]);
                let socket = udp::Socket::new(rx, tx);
                self.sockets.add(socket)
            }
            _ => return None,
        };

        let is_tcp = ty == SOCK_STREAM;

        // ищем свободный слот в handles или пушим
        let id = if let Some(idx) = self.handles.iter().position(|h| h.is_none()) {
            self.handles[idx] = Some((handle, is_tcp));
            idx + 1 // 0 = invalid
        } else {
            self.handles.push(Some((handle, is_tcp)));
            self.handles.len()
        };

        Some((id, handle))
    }

    pub fn get_handle(&self, id: usize) -> Option<(SocketHandle, bool)> {
        if id == 0 || id > self.handles.len() {
            return None;
        }
        self.handles[id - 1]
    }

    fn install_existing_handle(&mut self, handle: SocketHandle, is_tcp: bool) -> usize {
        if let Some(idx) = self.handles.iter().position(|h| h.is_none()) {
            self.handles[idx] = Some((handle, is_tcp));
            idx + 1
        } else {
            self.handles.push(Some((handle, is_tcp)));
            self.handles.len()
        }
    }

    /// Turn an established smoltcp listener socket into a connected socket and
    /// immediately replace the listener with a fresh socket listening on the
    /// same endpoint. The listener keeps its public socket id; the accepted
    /// connection gets a new public socket id.
    pub fn accept_tcp(&mut self, listener_id: usize) -> Option<(usize, IpEndpoint, IpEndpoint)> {
        let (accepted_handle, is_tcp) = self.get_handle(listener_id)?;
        if !is_tcp {
            return None;
        }

        let (listen_endpoint, local_endpoint, remote_endpoint) = {
            let socket = self.sockets.get::<tcp::Socket>(accepted_handle);
            if !matches!(
                socket.state(),
                tcp::State::Established | tcp::State::CloseWait
            ) {
                return None;
            }
            (
                socket.listen_endpoint(),
                socket.local_endpoint()?,
                socket.remote_endpoint()?,
            )
        };

        // smoltcp has no Berkeley-style accept queue: a listening TCP socket
        // itself becomes the established connection. Keep that established
        // socket as the accepted connection and install a fresh listener under
        // the original Felix socket id.
        let mut replacement = new_tcp_socket();
        replacement.listen(listen_endpoint).ok()?;
        let replacement_handle = self.sockets.add(replacement);
        self.handles[listener_id - 1] = Some((replacement_handle, true));

        let accepted_id = self.install_existing_handle(accepted_handle, true);
        Some((accepted_id, local_endpoint, remote_endpoint))
    }

    pub fn remove_handle(&mut self, id: usize) {
        if id > 0 && id <= self.handles.len() {
            if let Some((handle, _)) = self.handles[id - 1].take() {
                self.sockets.remove(handle);
            }
        }
    }
}

pub static NET_STACK: Mutex<Option<NetStack>> = Mutex::new(None);
static PENDING_SOCKET_REMOVALS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Queue smoltcp handle removal for the next NetStack::poll().
///
/// close(2) can run on a Tokio worker. Waiting on the global NET_STACK spinlock
/// there stalls the whole current-thread runtime, so close only publishes the
/// id here and returns. The network poller performs the actual SocketSet remove.
pub fn defer_remove_handle(id: usize) {
    if id == 0 {
        return;
    }
    let mut pending = PENDING_SOCKET_REMOVALS.lock();
    if !pending.iter().any(|queued| *queued == id) {
        pending.push(id);
    }
}

/// Инициализация (вызывать один раз из main после I8255x::init)
pub fn init() {
    let device = {
        let mut guard = I8255X_NET.lock();
        guard.take().expect("NIC not initialized")
    };
    bring_up(AnyNic::I8255x(device));
}

pub fn init_e1000e() {
    let device = {
        let mut guard = E1000E_NET.lock();
        guard.take().expect("82579LM not initialized")
    };
    bring_up(AnyNic::E1000e(device));
}

pub fn init_rtl8139() {
    let device = {
        let mut guard = RTL_NET.lock();
        guard.take().expect("RTL8139 not initialized")
    };
    bring_up(AnyNic::Rtl8139(device));
}

fn bring_up(device: AnyNic) {
    crate::net::init_logger();
    let stack = NetStack::new(device);
    *NET_STACK.lock() = Some(stack);
    log::debug!("stack up (no address — ifconfig static|dhcp)");
}

pub fn ifconfig_get() -> Option<IfConfigUser> {
    NET_STACK.lock().as_ref().map(|s| s.snapshot())
}

pub fn ifconfig_static(
    ip: Ipv4Address,
    prefix: u8,
    gw: Option<Ipv4Address>,
    dns: Option<Ipv4Address>,
) -> Result<(), &'static str> {
    match NET_STACK.lock().as_mut() {
        Some(s) => s.set_static(ip, prefix, gw, dns),
        None => Err("no nic"),
    }
}

pub fn ifconfig_dhcp() -> Result<(), &'static str> {
    match NET_STACK.lock().as_mut() {
        Some(s) => {
            s.start_dhcp();
            Ok(())
        }
        None => Err("no nic"),
    }
}

/// Удобный хелпер для поллинга
pub fn poll_stack(timestamp_ms: i64) {
    // Syscalls and the timer already hold or cannot take KERNEL_LOCK. Never
    // spin here: IF is often 0 and a blocking wait freezes this CPU's IRQs.
    if let Some(mut guard) = NET_STACK.try_lock() {
        if let Some(ref mut stack) = *guard {
            stack.poll(timestamp_ms);
        }
    }
}
