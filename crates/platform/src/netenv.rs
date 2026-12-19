//! Pretends the cabinet sits on an ideal /24 LAN with a reachable router: the one that srs.exe
//! tells of (the state `network` of `srs`). It knows no address by itself.

use std::ffi::c_void;
use std::net::Ipv4Addr;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{
    SetLastError, ERROR_BUFFER_OVERFLOW, ERROR_INVALID_PARAMETER, ERROR_IO_PENDING,
    ERROR_NOT_SUPPORTED, ERROR_SUCCESS, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    IF_OPER_STATUS_OPERATIONAL, IF_TYPE_ETHERNET_CSMACD, IP_ADAPTER_ADDRESSES_LH,
    IP_ADAPTER_DHCP_ENABLED, IP_ADAPTER_DNS_SERVER_ADDRESS_XP, IP_ADAPTER_GATEWAY_ADDRESS_LH,
    IP_ADAPTER_INFO, IP_ADAPTER_IPV4_ENABLED, IP_ADAPTER_PREFIX_XP, IP_ADAPTER_UNICAST_ADDRESS_LH,
    IP_ADDR_STRING, IP_BUF_TOO_SMALL, MIB_IFTABLE, MIB_IF_TYPE_ETHERNET, MIB_IPFORWARDROW,
    MIB_IPROUTE_TYPE_INDIRECT,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{
    IpDadStatePreferred, IpPrefixOriginDhcp, IpSuffixOriginDhcp, AF_INET, SOCKADDR, SOCKADDR_IN,
    SOCKET, SOCKET_ADDRESS,
};
use windows_sys::Win32::System::Threading::SetEvent;

use winhook::dprintf;
use winhook::pe::{hook_table_apply, HookSymbol};
use winhook::procaddr::proc_addr_table_push;

#[derive(Clone, Copy)]
struct NetenvInfo {
    local_ip: Ipv4Addr,
    router_ip: Ipv4Addr,
    subnet: Ipv4Addr,
    /// Where packets to the virtual subnet's broadcast address really go.
    broadcast: Option<Ipv4Addr>,
    mac: [u8; 6],
}

static NETENV: OnceLock<NetenvInfo> = OnceLock::new();
static BROADCAST_LOGGED: AtomicBool = AtomicBool::new(false);
static mut NEXT_SENDTO: *const c_void = ptr::null();

const MTU: u32 = 4200;
const MIB_IPPROTO_NETMGMT: u32 = 3;

fn env() -> NetenvInfo {
    *NETENV.get().expect("set before the hooks are installed")
}

/// An address the way the socket API stores it.
fn net_addr(ip: Ipv4Addr) -> u32 {
    u32::from_ne_bytes(ip.octets())
}

fn sockaddr(ip: Ipv4Addr) -> SOCKADDR_IN {
    let mut sa: SOCKADDR_IN = unsafe { std::mem::zeroed() };
    sa.sin_family = AF_INET;
    sa.sin_addr.S_un.S_addr = net_addr(ip);
    sa
}

fn utf16<const N: usize>(text: &str) -> [u16; N] {
    let mut out = [0; N];
    for (dst, src) in out[..N - 1].iter_mut().zip(text.encode_utf16()) {
        *dst = src;
    }
    out
}

/// Writes `value` if the buffer is large enough, and always tells the required size.
unsafe fn put<T>(out: *mut T, size: *mut u32, value: impl FnOnce() -> T) -> u32 {
    if size.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    let available = std::mem::replace(&mut *size, std::mem::size_of::<T>() as u32);
    if out.is_null() || available < *size {
        return ERROR_BUFFER_OVERFLOW;
    }
    out.write_unaligned(value());
    ERROR_SUCCESS
}

unsafe extern "system" fn hook_get_adapters_info(out: *mut IP_ADAPTER_INFO, size: *mut u32) -> u32 {
    fn copy(dst: &mut [i8], text: &str) {
        let end = dst.len() - 1;
        for (dst, src) in dst[..end].iter_mut().zip(text.bytes()) {
            *dst = src as i8;
        }
    }
    put(out, size, || {
        let env = env();
        let address = |ip: Ipv4Addr| {
            let mut entry: IP_ADDR_STRING = std::mem::zeroed();
            copy(&mut entry.IpAddress.String, &ip.to_string());
            copy(&mut entry.IpMask.String, "255.255.255.0");
            entry
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_secs() as i64);

        let mut info: IP_ADAPTER_INFO = std::mem::zeroed();
        copy(&mut info.AdapterName, "Fake Ethernet");
        copy(&mut info.Description, "Adapter Description");
        info.AddressLength = env.mac.len() as u32;
        info.Address[..env.mac.len()].copy_from_slice(&env.mac);
        info.Index = 1;
        info.Type = MIB_IF_TYPE_ETHERNET;
        info.DhcpEnabled = 1;
        info.IpAddressList = address(env.local_ip);
        info.GatewayList = address(env.router_ip);
        info.DhcpServer = address(env.router_ip);
        info.LeaseObtained = now - 3600;
        info.LeaseExpires = now + 86400;
        info
    })
}

/// What `GetAdaptersAddresses` returns. Everything `head` points to follows it in the buffer.
#[repr(C)]
struct AdapterAddresses {
    head: IP_ADAPTER_ADDRESSES_LH,
    name: [u8; 64],
    dns_suffix: [u16; 64],
    description: [u16; 64],
    friendly_name: [u16; 64],
    prefix: IP_ADAPTER_PREFIX_XP,
    iface: IP_ADAPTER_UNICAST_ADDRESS_LH,
    router: IP_ADAPTER_GATEWAY_ADDRESS_LH,
    dns: IP_ADAPTER_DNS_SERVER_ADDRESS_XP,
    prefix_sa: SOCKADDR_IN,
    iface_sa: SOCKADDR_IN,
    router_sa: SOCKADDR_IN,
}

unsafe extern "system" fn hook_get_adapters_addresses(
    _family: u32,
    _flags: u32,
    reserved: *const c_void,
    out: *mut IP_ADAPTER_ADDRESSES_LH,
    size: *mut u32,
) -> u32 {
    if !reserved.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    let out = out as *mut AdapterAddresses;
    put(out, size, || {
        let env = env();
        let address = |sa: *mut SOCKADDR_IN| SOCKET_ADDRESS {
            lpSockaddr: sa as *mut SOCKADDR,
            iSockaddrLength: std::mem::size_of::<SOCKADDR_IN>() as i32,
        };

        let mut all: AdapterAddresses = std::mem::zeroed();
        let name = b"{00000000-0000-0000-0000-000000000000}";
        all.name[..name.len()].copy_from_slice(name);
        all.dns_suffix = utf16("local");
        all.description = utf16("Interface Description");
        all.friendly_name = utf16("Fake Ethernet");
        all.prefix_sa = sockaddr(env.subnet);
        all.iface_sa = sockaddr(env.local_ip);
        all.router_sa = sockaddr(env.router_ip);

        let head = &mut all.head;
        head.Anonymous1.Anonymous.Length = std::mem::size_of::<IP_ADAPTER_ADDRESSES_LH>() as u32;
        head.Anonymous1.Anonymous.IfIndex = 1;
        head.AdapterName = ptr::addr_of_mut!((*out).name).cast();
        head.DnsSuffix = ptr::addr_of_mut!((*out).dns_suffix).cast();
        head.Description = ptr::addr_of_mut!((*out).description).cast();
        head.FriendlyName = ptr::addr_of_mut!((*out).friendly_name).cast();
        head.FirstUnicastAddress = ptr::addr_of_mut!((*out).iface);
        head.FirstDnsServerAddress = ptr::addr_of_mut!((*out).dns);
        head.FirstPrefix = ptr::addr_of_mut!((*out).prefix);
        head.FirstGatewayAddress = ptr::addr_of_mut!((*out).router);
        head.PhysicalAddress[..env.mac.len()].copy_from_slice(&env.mac);
        head.PhysicalAddressLength = env.mac.len() as u32;
        head.Anonymous2.Flags = IP_ADAPTER_DHCP_ENABLED | IP_ADAPTER_IPV4_ENABLED;
        head.Mtu = MTU;
        head.IfType = IF_TYPE_ETHERNET_CSMACD;
        head.OperStatus = IfOperStatusUp;

        let iface = &mut all.iface;
        iface.Anonymous.Anonymous.Length =
            std::mem::size_of::<IP_ADAPTER_UNICAST_ADDRESS_LH>() as u32;
        iface.Address = address(ptr::addr_of_mut!((*out).iface_sa));
        iface.PrefixOrigin = IpPrefixOriginDhcp;
        iface.SuffixOrigin = IpSuffixOriginDhcp;
        iface.DadState = IpDadStatePreferred;
        iface.ValidLifetime = u32::MAX;
        iface.PreferredLifetime = u32::MAX;
        iface.LeaseLifetime = 86400;
        iface.OnLinkPrefixLength = 24;

        all.prefix.Anonymous.Anonymous.Length = std::mem::size_of::<IP_ADAPTER_PREFIX_XP>() as u32;
        all.prefix.Address = address(ptr::addr_of_mut!((*out).prefix_sa));
        all.prefix.PrefixLength = 24;

        all.router.Anonymous.Anonymous.Length =
            std::mem::size_of::<IP_ADAPTER_GATEWAY_ADDRESS_LH>() as u32;
        all.router.Address = address(ptr::addr_of_mut!((*out).router_sa));

        all.dns.Anonymous.Anonymous.Length =
            std::mem::size_of::<IP_ADAPTER_DNS_SERVER_ADDRESS_XP>() as u32;
        all.dns.Address = address(ptr::addr_of_mut!((*out).router_sa));
        all
    })
}

unsafe extern "system" fn hook_get_best_route(
    _src_ip: u32,
    _dest_ip: u32,
    route: *mut MIB_IPFORWARDROW,
) -> u32 {
    if route.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    ptr::write_bytes(route, 0, 1);
    (*route).dwForwardMask = u32::MAX;
    (*route).dwForwardNextHop = net_addr(env().router_ip);
    (*route).dwForwardIfIndex = 1;
    (*route).Anonymous1.dwForwardType = MIB_IPROUTE_TYPE_INDIRECT as u32;
    (*route).Anonymous2.dwForwardProto = MIB_IPPROTO_NETMGMT;
    ERROR_SUCCESS
}

unsafe extern "system" fn hook_get_if_table(
    out: *mut MIB_IFTABLE,
    size: *mut u32,
    _order: i32,
) -> u32 {
    put(out, size, || {
        let mac = env().mac;
        let mut table: MIB_IFTABLE = std::mem::zeroed();
        table.dwNumEntries = 1;
        let row = &mut table.table[0];
        row.wszName = utf16("Fake Ethernet");
        row.dwIndex = 1;
        row.dwType = IF_TYPE_ETHERNET_CSMACD;
        row.dwMtu = MTU;
        row.dwSpeed = 1_000_000_000;
        row.dwPhysAddrLen = mac.len() as u32;
        row.bPhysAddr[..mac.len()].copy_from_slice(&mac);
        row.dwAdminStatus = 1;
        row.dwOperStatus = IF_OPER_STATUS_OPERATIONAL;
        table
    })
}

#[repr(C)]
struct IcmpEchoReply {
    address: u32,
    status: u32,
    round_trip_time: u32,
    data_size: u16,
    /// Number of replies in the buffer.
    count: u16,
    data: *mut c_void,
    ttl: u8,
    tos: u8,
    flags: u8,
    options_size: u8,
    options_data: *mut u8,
}

unsafe extern "system" fn hook_icmp_send_echo2(
    icmp: HANDLE,
    event: HANDLE,
    apc: *const c_void,
    _apc_ctx: *const c_void,
    dest_addr: u32,
    _req_data: *const c_void,
    _req_size: u16,
    _req_opts: *const c_void,
    reply: *mut c_void,
    reply_size: u32,
    _timeout: u32,
) -> u32 {
    let error = if icmp.is_null() || icmp == INVALID_HANDLE_VALUE || reply.is_null() {
        ERROR_INVALID_PARAMETER
    } else if !apc.is_null() {
        ERROR_NOT_SUPPORTED
    } else if (reply_size as usize) < std::mem::size_of::<IcmpEchoReply>() {
        IP_BUF_TOO_SMALL
    } else {
        ERROR_SUCCESS
    };
    if error != ERROR_SUCCESS {
        SetLastError(error);
        return 0;
    }

    let dest = Ipv4Addr::from(dest_addr.to_ne_bytes());
    dprintf!("Netenv: Answering ping to {dest}\n");
    let mut pong: IcmpEchoReply = std::mem::zeroed();
    pong.address = dest_addr;
    pong.round_trip_time = 1;
    pong.count = 1;
    reply.cast::<IcmpEchoReply>().write_unaligned(pong);

    if !event.is_null() {
        // Asynchronous call: the event says that the reply is there.
        if SetEvent(event) != 0 {
            SetLastError(ERROR_IO_PENDING);
        }
        return 0;
    }
    SetLastError(ERROR_SUCCESS);
    1
}

unsafe extern "system" fn hook_sendto(
    socket: SOCKET,
    buf: *const u8,
    len: i32,
    flags: i32,
    to: *const SOCKADDR,
    to_len: i32,
) -> i32 {
    let next: unsafe extern "system" fn(SOCKET, *const u8, i32, i32, *const SOCKADDR, i32) -> i32 =
        std::mem::transmute(NEXT_SENDTO);
    let env = env();
    let sockaddr_len = std::mem::size_of::<SOCKADDR_IN>() as i32;
    let Some(broadcast) = env.broadcast else {
        return next(socket, buf, len, flags, to, to_len);
    };
    if to.is_null() || to_len < sockaddr_len || (*to).sa_family != AF_INET {
        return next(socket, buf, len, flags, to, to_len);
    }
    let mut dest = to.cast::<SOCKADDR_IN>().read_unaligned();
    let [a, b, c, _] = env.subnet.octets();
    let virtual_broadcast = Ipv4Addr::new(a, b, c, 255);
    if dest.sin_addr.S_un.S_addr != net_addr(virtual_broadcast) {
        return next(socket, buf, len, flags, to, to_len);
    }
    if !BROADCAST_LOGGED.swap(true, Ordering::Relaxed) {
        dprintf!("Netenv: Redirect broadcast {virtual_broadcast} -> {broadcast}\n");
    }
    dest.sin_addr.S_un.S_addr = net_addr(broadcast);
    next(socket, buf, len, flags, ptr::addr_of!(dest).cast(), sockaddr_len)
}

fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let bytes: Option<Vec<u8>> =
        text.split(':').map(|part| u8::from_str_radix(part, 16).ok()).collect();
    bytes?.try_into().ok()
}

/// The network that `lines` tell of, as the state `network` of `srs` has it: `local`, `router`
/// and `subnet` with an address each, `mac` with `01:02:03:04:05:06`, and `broadcast` with the
/// address that gets what the game sends to everyone, if anything does. `None` without lines.
#[allow(clippy::type_complexity)]
pub fn parse_lines<'a>(
    lines: impl IntoIterator<Item = &'a str>,
) -> Result<Option<(Ipv4Addr, Ipv4Addr, Ipv4Addr, Option<Ipv4Addr>, [u8; 6])>, String> {
    let (mut local, mut router, mut subnet, mut broadcast, mut mac) =
        (None, None, None, None, None);
    let mut any = false;
    for line in lines {
        any = true;
        let (what, value) = line.trim().split_once(' ').ok_or(format!("'{line}': no value"))?;
        let ip = || value.trim().parse().map_err(|_| format!("'{line}': not an address"));
        match what {
            "local" => local = Some(ip()?),
            "router" => router = Some(ip()?),
            "subnet" => subnet = Some(ip()?),
            "broadcast" => broadcast = Some(ip()?),
            "mac" => mac = Some(parse_mac(value.trim()).ok_or(format!("'{line}': not a MAC"))?),
            _ => return Err(format!("'{line}': not known")),
        }
    }
    if !any {
        return Ok(None);
    }
    let need = |what: &str| format!("no {what}");
    Ok(Some((
        local.ok_or_else(|| need("local"))?,
        router.ok_or_else(|| need("router"))?,
        subnet.ok_or_else(|| need("subnet"))?,
        broadcast,
        mac.ok_or_else(|| need("mac"))?,
    )))
}

/// Makes the game see the network that `lines` tell of ([`parse_lines`]), if there are any.
pub fn install_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Result<(), String> {
    if let Some((local, router, subnet, broadcast, mac)) = parse_lines(lines)? {
        install(local, router, subnet, broadcast, mac);
    }
    Ok(())
}

/// Makes the game see this network in place of that of the PC. Once: the first one stays.
fn install(
    local_ip: Ipv4Addr,
    router_ip: Ipv4Addr,
    subnet: Ipv4Addr,
    broadcast: Option<Ipv4Addr>,
    mac: [u8; 6],
) {
    if NETENV.set(NetenvInfo { local_ip, router_ip, subnet, broadcast, mac }).is_err() {
        return;
    }
    dprintf!("Netenv: Virtual LAN {local_ip}/24 (gw {router_ip})\n");

    let iphlp_syms = [
        HookSymbol::new("GetAdaptersAddresses", hook_get_adapters_addresses as *const c_void, None),
        HookSymbol::new("GetAdaptersInfo", hook_get_adapters_info as *const c_void, None),
        HookSymbol::new("GetBestRoute", hook_get_best_route as *const c_void, None),
        HookSymbol::new("GetIfTable", hook_get_if_table as *const c_void, None),
        HookSymbol::new("IcmpSendEcho2", hook_icmp_send_echo2 as *const c_void, None),
    ];
    unsafe {
        NEXT_SENDTO = windows_sys::Win32::Networking::WinSock::sendto as *const c_void;
        let ws2_syms = [HookSymbol::with_ordinal("sendto", 20, hook_sendto as *const c_void, None)];
        hook_table_apply(ptr::null_mut(), "iphlpapi.dll", &iphlp_syms);
        hook_table_apply(ptr::null_mut(), "ws2_32.dll", &ws2_syms);
        proc_addr_table_push(ptr::null_mut(), "ws2_32.dll", &ws2_syms);
    }
}
