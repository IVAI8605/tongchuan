//! v0.2 局域网发现：UDP 组播 + 定向广播 + 本机回环，三条腿都不依赖 mDNS/avahi。
//! mDNS 需要额外依赖和 5353 端口，留到 v0.3；手机与 NAS 上「能不能被发现」先用最朴素的办法解决。

use crate::manifest::DeviceInfo;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const DISCOVERY_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);
/// 默认传输/发现端口。v1.4.5 从 53318 换成 28718：避开 NAS 上老版本常驻进程与常见服务占用的
/// 热门端口段；桌面、手机、NAS 三端默认值保持一致，发现报文里带实际端口，历史配置不受影响。
pub const DISCOVERY_PORT: u16 = 28718;
/// v1.4.4 及更早版本的默认发现/传输端口。0.20 协议要与旧客户端互通，
/// 新版本必须同时听、同时发这个端口，否则同网段新旧版本互相发现不了。
pub const LEGACY_DISCOVERY_PORT: u16 = 53318;
/// 默认管理页端口（传输端口 +1），只在本机/局域网访问。
pub const DEFAULT_MANAGE_PORT: u16 = 28719;
const DISCOVERY_PORTS: [u16; 2] = [DISCOVERY_PORT, LEGACY_DISCOVERY_PORT];

/// 发现/回执类 socket 的绑定地址。
///
/// 正式运行必须绑 `0.0.0.0`，否则局域网内其它设备发现不到本机。
/// 测试进程只绑回环：Windows 防火墙对「新程序 + 通配地址监听」会弹一次授权框，
/// 而 cargo 测试可执行文件在 `target/*/deps` 下带哈希文件名，重建一次换一个名字，
/// 每轮门禁都会重新弹框并在系统里堆一条 tc_core-<hash> 规则。
/// 测试不需要局域网可达，收敛到回环能根治这个问题；`TC_BIND_LOOPBACK=1`
/// 供本机手工跑 CLI/守护进程时主动使用（例如不想让防火墙放行开发版时）。
fn bind_ip() -> Ipv4Addr {
    if cfg!(test) || runs_from_cargo_deps() || env_flag("TC_BIND_LOOPBACK") {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    }
}

/// cargo 的测试/示例可执行文件都落在 `.../deps/<名字>-<哈希>.exe`。
/// 集成测试链接的是正常编译的库，`cfg!(test)` 在库里为 false，所以还要看进程路径。
fn runs_from_cargo_deps() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .and_then(|dir| dir.file_name())
                .map(|n| n == "deps")
        })
        .unwrap_or(false)
}

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Announcement {
    pub device: DeviceInfo,
    /// 证书指纹，收到后用于 TLS 指纹固定
    pub fingerprint: String,
    /// TCP 传输端口（不是本 UDP 端口）
    pub port: u16,
    pub version: String,
    pub ts: i64,
    /// v0.13.3：这条是「回执」而不是广播。收到回执的一方不再回执，避免两台设备无限乒乓。
    /// 旧版本没有这个字段，反序列化时按 false 处理。
    #[serde(default)]
    pub reply: bool,
}

#[derive(Debug, Clone)]
pub struct Peer {
    pub addr: String,
    pub fingerprint: String,
    pub name: String,
    pub platform: String,
    /// 这条公告是不是对端发来的回执（回执不再回执，见 reply_to）
    pub reply: bool,
}

pub fn encode(a: &Announcement) -> io::Result<Vec<u8>> {
    serde_json::to_vec(a).map_err(|e| io::Error::other(e.to_string()))
}

pub fn decode(bytes: &[u8]) -> io::Result<Announcement> {
    serde_json::from_slice(bytes).map_err(|e| io::Error::other(e.to_string()))
}

/// 发 3 个包：组播、广播、本机回环。
/// 回环那条专门给「同一台机器跑两个进程」的验证场景用，正式部署时它只是多一个无害副本。
/// 新端口之外再向 53318 发一份，让还没升级的 0.20.x 旧客户端也能发现本机。
pub fn announce(a: &Announcement) -> io::Result<()> {
    announce_ports(a, &DISCOVERY_PORTS)
}

/// 向多个端口各发一份；第一个端口是主端口，它的错误作为整体结果返回，
/// 后续兼容端口失败不拖累主端口（例如旧端口被别的程序占着）。
fn announce_ports(a: &Announcement, ports: &[u16]) -> io::Result<()> {
    let mut primary = Ok(());
    for (index, port) in ports.iter().copied().enumerate() {
        let result = announce_to(a, port);
        if index == 0 {
            primary = result;
        }
    }
    primary
}

/// 指定端口发送公告：正式路径会发新端口和旧端口各一份，测试用独立端口验证「两个监听共存」，
/// 免得受本机正在跑的旧版守护进程影响。
fn announce_to(a: &Announcement, port: u16) -> io::Result<()> {
    let payload = encode(a)?;
    // 绑回环时组播/广播那两条会发送失败，被下面的 `let _` 忽略；
    // 回环那条仍能送达，测试与同机两进程验证都靠它。
    let sock = UdpSocket::bind((bind_ip(), 0))?;
    sock.set_broadcast(true)?;
    sock.set_multicast_loop_v4(true)?;
    let _ = sock.send_to(&payload, (DISCOVERY_GROUP, port));
    let _ = sock.send_to(&payload, (Ipv4Addr::BROADCAST, port));
    let _ = sock.send_to(&payload, (Ipv4Addr::LOCALHOST, port));
    Ok(())
}

pub fn announcement_for(
    device: DeviceInfo,
    fingerprint: String,
    port: u16,
    version: &str,
) -> Announcement {
    Announcement {
        device,
        fingerprint,
        port,
        version: version.into(),
        ts: crate::queue::now_secs(),
        reply: false,
    }
}

/// 以「端口可复用」的方式绑定 IPv4 UDP。标准库没有暴露 SO_REUSEADDR / SO_REUSEPORT，
/// 所以这里用最小 FFI 自己建 socket、先设选项再 bind。
/// 目标很明确：同一台机器上可以同时有多个发现监听（守护进程 + CLI + 测试）。
#[cfg(windows)]
fn bind_shared(port: u16) -> io::Result<UdpSocket> {
    mod win {
        use std::io;
        use std::net::{Ipv4Addr, UdpSocket};
        use std::os::windows::io::FromRawSocket;

        const AF_INET: i32 = 2;
        const SOCK_DGRAM: i32 = 2;
        const IPPROTO_UDP: i32 = 17;
        const SOL_SOCKET: i32 = 0xffff;
        const SO_REUSEADDR: i32 = 0x0004;
        /// Windows 的 INVALID_SOCKET 是 usize::MAX
        const INVALID_SOCKET: usize = usize::MAX;

        #[repr(C)]
        struct SockAddrIn {
            family: u16,
            port: u16,
            addr: u32,
            zero: [u8; 8],
        }

        #[link(name = "ws2_32")]
        extern "system" {
            fn socket(af: i32, ty: i32, proto: i32) -> usize;
            fn setsockopt(s: usize, level: i32, name: i32, val: *const u8, len: i32) -> i32;
            fn bind(s: usize, name: *const u8, len: i32) -> i32;
            fn closesocket(s: usize) -> i32;
        }

        pub fn open(ip: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
            unsafe {
                let s = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
                if s == INVALID_SOCKET {
                    return Err(io::Error::last_os_error());
                }
                let on: i32 = 1;
                let rc = setsockopt(
                    s,
                    SOL_SOCKET,
                    SO_REUSEADDR,
                    &on as *const i32 as *const u8,
                    std::mem::size_of::<i32>() as i32,
                );
                if rc != 0 {
                    let e = io::Error::last_os_error();
                    closesocket(s);
                    return Err(e);
                }
                let sa = SockAddrIn {
                    family: AF_INET as u16,
                    port: port.to_be(),
                    // SockAddrIn 的地址字段要的是网络字节序，`from_ne_bytes` 保证
                    // 内存里的字节顺序与 octets 一致（回环 = 7F 00 00 01）。
                    addr: u32::from_ne_bytes(ip.octets()),
                    zero: [0; 8],
                };
                let rc = bind(
                    s,
                    &sa as *const SockAddrIn as *const u8,
                    std::mem::size_of::<SockAddrIn>() as i32,
                );
                if rc != 0 {
                    let e = io::Error::last_os_error();
                    closesocket(s);
                    return Err(e);
                }
                Ok(UdpSocket::from_raw_socket(s as u64))
            }
        }
    }
    // 先用标准库建一个临时 socket，保证 Winsock 已初始化：
    // 没初始化时直接调 ws2_32 的 socket 会拿到 WSANOTINITIALISED。
    let _ = UdpSocket::bind(("127.0.0.1", 0));
    win::open(bind_ip(), port)
}

#[cfg(unix)]
fn bind_shared(port: u16) -> io::Result<UdpSocket> {
    mod unix {
        use std::io;
        use std::net::{Ipv4Addr, UdpSocket};
        use std::os::unix::io::FromRawFd;

        const AF_INET: i32 = 2;
        const SOCK_DGRAM: i32 = 2;
        const SOL_SOCKET: i32 = 1;
        const SO_REUSEADDR: i32 = 2;
        /// Linux / Android 上 SO_REUSEPORT 是 15；只有它能让多个监听都收到组播
        const SO_REUSEPORT: i32 = 15;

        #[repr(C)]
        struct SockAddrIn {
            family: u16,
            port: u16,
            addr: u32,
            zero: [u8; 8],
        }

        extern "C" {
            fn socket(af: i32, ty: i32, proto: i32) -> i32;
            fn setsockopt(fd: i32, level: i32, name: i32, val: *const u8, len: u32) -> i32;
            fn bind(fd: i32, name: *const u8, len: u32) -> i32;
            fn close(fd: i32) -> i32;
        }

        fn set_opt(fd: i32, name: i32) -> io::Result<()> {
            let on: i32 = 1;
            let rc = unsafe {
                setsockopt(
                    fd,
                    SOL_SOCKET,
                    name,
                    &on as *const i32 as *const u8,
                    std::mem::size_of::<i32>() as u32,
                )
            };
            if rc == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }

        pub fn open(ip: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
            unsafe {
                let fd = socket(AF_INET, SOCK_DGRAM, 0);
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                // 两项都要设：ADDR 允许同端口绑定，REUSEPORT 让组播投递给所有监听者。
                // REUSEPORT 在个别内核/容器里不可用，设不上不算失败（ADDR 已能避免 AddrInUse）。
                let addr = set_opt(fd, SO_REUSEADDR);
                let _ = set_opt(fd, SO_REUSEPORT);
                if let Err(e) = addr {
                    close(fd);
                    return Err(e);
                }
                let sa = SockAddrIn {
                    family: AF_INET as u16,
                    port: port.to_be(),
                    // 与 Windows 分支同理：地址字段需要网络字节序
                    addr: u32::from_ne_bytes(ip.octets()),
                    zero: [0; 8],
                };
                let rc = bind(
                    fd,
                    &sa as *const SockAddrIn as *const u8,
                    std::mem::size_of::<SockAddrIn>() as u32,
                );
                if rc != 0 {
                    let e = io::Error::last_os_error();
                    close(fd);
                    return Err(e);
                }
                Ok(UdpSocket::from_raw_fd(fd))
            }
        }
    }
    unix::open(bind_ip(), port)
}

/// 其余平台（本项目未发布）退回普通绑定，保持可编译。
#[cfg(not(any(windows, unix)))]
fn bind_shared(port: u16) -> io::Result<UdpSocket> {
    UdpSocket::bind((bind_ip(), port))
}

/// 收公告直到超时；按「IP + 指纹」去重，并过滤掉自己发的包。
pub fn listen(timeout: Duration, self_fingerprint: &str) -> io::Result<Vec<Peer>> {
    let mut seen: HashMap<String, Peer> = HashMap::new();
    // 复用同一套绑定与解码逻辑，避免两条路径对「什么算一台设备」判断不一致
    listen_each(timeout, self_fingerprint, |p, _from| {
        seen.insert(p.addr.clone(), p.clone());
    })?;
    Ok(seen.into_values().collect())
}

/// 边收边回调：每收到一条有效公告就交给调用方处理，供守护进程即时更新设备列表。
/// 常驻端不能用 listen 的「窗口结束才返回」——那样新设备最多要等一整轮窗口才出现在管理页。
/// 第二个参数是发来公告的地址，调用方可以据此单播回执（见 reply_to）。
pub fn listen_each(
    timeout: Duration,
    self_fingerprint: &str,
    mut on_peer: impl FnMut(&Peer, SocketAddr),
) -> io::Result<()> {
    // 同时听 28718 与旧的 53318：本机升级后，同网段未升级的 0.20.x 设备仍能被发现。
    listen_ports_each(&DISCOVERY_PORTS, timeout, self_fingerprint, &mut on_peer)
}

/// 收到公告后单播回执一份自己的公告。
/// 为什么需要它：多网卡或开了 VPN 时，广播通常只从默认路由那块网卡发出，
/// 另一块网卡上的设备就永远收不到；反过来单播是走对方 IP 的直连路由，能绕开这个限制。
/// 只给「已经证明能到我这」的来源回执，不会额外制造广播风暴。
pub fn reply_to(from: SocketAddr, a: &Announcement) {
    reply_to_ports(from, a, &DISCOVERY_PORTS);
}

fn reply_to_ports(from: SocketAddr, a: &Announcement, ports: &[u16]) {
    // 标记成「回执」：对端收到后不会再回，避免两台设备每几秒对轰一轮
    let mut r = a.clone();
    r.reply = true;
    if let Ok(payload) = encode(&r) {
        if let Ok(sock) = UdpSocket::bind((bind_ip(), 0)) {
            // 不知道对端是旧端口还是新端口：两份都发，重复包会被对端按地址去重。
            for port in ports.iter().copied() {
                let _ = sock.send_to(&payload, SocketAddr::new(from.ip(), port));
            }
        }
    }
}

/// 指定端口监听，仅供测试：正式路径同时听新端口和旧端口，测试用独立端口避免受本机旧版守护进程影响
/// （Windows 上旧监听没设 SO_REUSEADDR 时，后来者连「共享绑定」都会被拒）。
#[cfg(test)]
fn listen_on(port: u16, timeout: Duration, self_fingerprint: &str) -> io::Result<Vec<Peer>> {
    let mut seen: HashMap<String, Peer> = HashMap::new();
    listen_ports_each(
        &[port],
        timeout,
        self_fingerprint,
        &mut |p: &Peer, _from| {
            seen.insert(p.addr.clone(), p.clone());
        },
    )?;
    Ok(seen.into_values().collect())
}

/// 一次监听多个发现端口。第一个端口是主端口，绑不上直接报错；
/// 后续端口（旧版兼容端口）绑不上就跳过，不能因为兼容失败把新端口也拖死。
fn listen_ports_each(
    ports: &[u16],
    timeout: Duration,
    self_fingerprint: &str,
    on_peer: &mut dyn FnMut(&Peer, SocketAddr),
) -> io::Result<()> {
    // v0.12：发现监听必须能和常驻进程共用一个端口。桌面守护进程常驻时，
    // 命令行 `tc discover`、e2e 用例再听一次就会 AddrInUse（v0.11 之前跑门禁得先退托盘）。
    // 先按「端口可复用」绑，失败再退回普通绑定，行为至少不比旧版更差。
    let mut socks = Vec::new();
    for (index, port) in ports.iter().copied().enumerate() {
        let sock = match bind_shared(port).or_else(|first| {
            UdpSocket::bind((bind_ip(), port)).map_err(|second| {
                io::Error::new(
                    second.kind(),
                    format!("发现端口 UDP {port} 无法监听：{first}；普通绑定也失败：{second}"),
                )
            })
        }) {
            Ok(sock) => sock,
            Err(e) if index == 0 => return Err(e),
            // 兼容端口被别人占用（例如本机还跑着旧版）时只跳过这一路
            Err(_) => continue,
        };
        // 多端口轮流读，单次等待缩短到 100ms，两个端口一轮仍是 200ms 左右。
        if sock
            .set_read_timeout(Some(Duration::from_millis(100)))
            .is_err()
        {
            if index == 0 {
                return Err(io::Error::other("发现端口设置读超时失败"));
            }
            continue;
        }
        // 组播加入失败不致命：广播和回环两条腿仍然可用
        let _ = sock.join_multicast_v4(&DISCOVERY_GROUP, &Ipv4Addr::UNSPECIFIED);
        socks.push(sock);
    }

    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 2048];
    while std::time::Instant::now() < deadline {
        for sock in &socks {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) => {
                    if let Ok(a) = decode(&buf[..n]) {
                        // 公告是 UDP、无需鉴权，指纹字段完全可伪造。虽然真正传输走
                        // TLS 证书+信任门禁、不会把文件发给伪造者，但格式非法的指纹会
                        // 污染设备列表并可能触发下游解析异常。先按 64-hex 校验。
                        if a.fingerprint.len() != 64
                            || !a.fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
                        {
                            continue;
                        }
                        if a.fingerprint == self_fingerprint {
                            continue; // 不把自己列进设备列表
                        }
                        let ip = match from {
                            SocketAddr::V4(v4) => *v4.ip(),
                            SocketAddr::V6(_) => continue,
                        };
                        // port 来自对端公告、完全不可信：填 0 或 99999 会让设备列表里
                        // 出现点了必然失败的条目，还会被用来做地址诱导。
                        // 只接受常规端口范围（排除 0 与特权端口），不合格就整条丢弃。
                        if !(1024..=65534).contains(&a.port) {
                            continue;
                        }
                        let addr = format!("{ip}:{}", a.port);
                        on_peer(
                            &Peer {
                                addr,
                                fingerprint: a.fingerprint.clone(),
                                name: a.device.name.clone(),
                                platform: a.device.platform.clone(),
                                reply: a.reply,
                            },
                            from,
                        );
                    }
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// 常驻端用：一直广播，直到 stop 置位。
/// 分片睡眠是为了让停止能在一个分片内生效，而不是干等满一个广播间隔——
/// 手机上这直接关系到用户关掉接收后还能不能马上安静下来。
pub fn announce_loop(a: Announcement, interval: Duration, stop: &AtomicBool) {
    let slice = Duration::from_millis(200);
    while !stop.load(Ordering::Relaxed) {
        let _ = announce(&a);
        let mut waited = Duration::ZERO;
        while waited < interval && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(slice);
            waited += slice;
        }
    }
}

/// 进程内一直广播（桌面 CLI 用，进程退出即停）。
pub fn announce_forever(a: Announcement, interval: Duration) {
    let never = AtomicBool::new(false);
    announce_loop(a, interval, &never);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announcement_roundtrip() {
        let a = Announcement {
            device: DeviceInfo {
                id: "x".into(),
                name: "我的电脑".into(),
                platform: "windows".into(),
            },
            fingerprint: "ab".repeat(32),
            port: 53318,
            version: "0.2.0".into(),
            ts: 1,
            reply: false,
        };
        let bytes = encode(&a).unwrap();
        let back = decode(&bytes).unwrap();
        assert_eq!(back.fingerprint, a.fingerprint);
        assert_eq!(back.port, 53318);
    }

    /// 停止要快：手机上用户关掉接收后，不能还在继续广播。
    #[test]
    fn announce_loop_stops_promptly() {
        let a = Announcement {
            device: DeviceInfo {
                id: "x".into(),
                name: "手机".into(),
                platform: "android".into(),
            },
            fingerprint: "cd".repeat(32),
            port: 53318,
            version: "0.4.0".into(),
            ts: 1,
            reply: false,
        };
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        // 广播间隔设成 30 秒，若停止逻辑失效，这个 join 会拖到 30 秒，测试会明显变慢
        let h = std::thread::spawn(move || {
            announce_loop(a, Duration::from_secs(30), &stop2);
        });
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
        let t0 = std::time::Instant::now();
        h.join().unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "停止太慢：{:?}",
            t0.elapsed()
        );
    }

    /// v0.12：两个监听必须能同时绑同一个发现端口。
    /// 之前守护进程一直在听，`tc discover` 与 e2e 用例再听一次就 AddrInUse，
    /// 于是跑门禁前得先退托盘——这条用例锁住「共存」这个结论。
    #[test]
    fn two_listeners_can_share_the_discovery_port() {
        // 用一次性端口而不是 53318：本机可能还跑着旧版守护进程（没设 SO_REUSEADDR），
        // Windows 会直接拒绝任何后来者，测出来的就不是本次改动的问题了。
        let probe = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let a = Announcement {
            device: DeviceInfo {
                id: "x".into(),
                name: "共享测试".into(),
                platform: "windows".into(),
            },
            fingerprint: "ef".repeat(32),
            port: 53318,
            version: "0.12.0".into(),
            ts: 1,
            reply: false,
        };
        let h1 = std::thread::spawn(move || listen_on(port, Duration::from_millis(2500), ""));
        let h2 = std::thread::spawn(move || listen_on(port, Duration::from_millis(2500), ""));
        // 等两个监听都绑好再发：先发的话后绑的那个收不到
        std::thread::sleep(Duration::from_millis(400));
        for _ in 0..3 {
            announce_to(&a, port).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        }
        let p1 = h1.join().unwrap().expect("第一个监听不该失败");
        let p2 = h2.join().unwrap().expect("第二个监听不该失败");
        // 组播在个别网卡组合下可能只投递给其中一个，所以断言「至少一边收到」，
        // 真正的回归点是两次 listen 都成功返回而不是 AddrInUse。
        assert!(
            !p1.is_empty() || !p2.is_empty(),
            "两个监听都成功绑定后，至少应有一边收到公告"
        );
    }

    fn sample_announcement(name: &str, fingerprint: String) -> Announcement {
        Announcement {
            device: DeviceInfo {
                id: "x".into(),
                name: name.into(),
                platform: "linux".into(),
            },
            fingerprint,
            port: 28718,
            version: "1.4.4".into(),
            ts: 1,
            reply: false,
        }
    }

    /// 兼容端口不能从列表里悄悄掉出去：0.20 旧客户端只认 53318。
    #[test]
    fn discovery_ports_keep_legacy_020_port() {
        assert_eq!(DISCOVERY_PORTS, [DISCOVERY_PORT, LEGACY_DISCOVERY_PORT]);
        assert_eq!(DISCOVERY_PORTS[1], 53318);
    }

    /// 公告必须同时投到两个端口，而不是只发主端口。
    #[test]
    fn announce_hits_every_discovery_port() {
        let s1 = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let s2 = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let p1 = s1.local_addr().unwrap().port();
        let p2 = s2.local_addr().unwrap().port();
        s1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let a = sample_announcement("announce", "ab".repeat(32));
        announce_ports(&a, &[p1, p2]).unwrap();
        for s in [&s1, &s2] {
            let mut buf = [0u8; 2048];
            let (n, _) = s.recv_from(&mut buf).expect("该端口应收到公告");
            assert_eq!(decode(&buf[..n]).unwrap().device.name, "announce");
        }
    }

    /// 回执也要同时回两个端口；只回旧端口或只回新端口都会让一方看不见。
    #[test]
    fn reply_hits_every_discovery_port() {
        let s1 = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let s2 = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let p1 = s1.local_addr().unwrap().port();
        let p2 = s2.local_addr().unwrap().port();
        s1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let a = sample_announcement("reply", "cd".repeat(32));
        reply_to_ports(SocketAddr::from((Ipv4Addr::LOCALHOST, 9)), &a, &[p1, p2]);
        for s in [&s1, &s2] {
            let mut buf = [0u8; 2048];
            let (n, _) = s.recv_from(&mut buf).expect("该端口应收到回执");
            assert!(decode(&buf[..n]).unwrap().reply);
        }
    }
}
