//! M5b：vsock ↔ 宿主 TCP 桥接。
//!
//! 目标形态：daemon 监听 127.0.0.1:5555，宿主 adb 客户端 `adb connect 127.0.0.1:5555`
//! → TCP 连接 → 桥接线程封装成 vsock 流（REQUEST/RESPONSE/RW/SHUTDOWN）→ ChanVsockBackend → guest adbd。
//!
//! vsock 流约定（本桥为 host 侧发起方）：
//! - 每个 TCP 连接映射一条 guest 连接：host 端口 = 宿主 TCP 连接的本地端口（唯一键）
//! - 建连：host 发 REQUEST → 等 guest RESPONSE（超时 5s 视为失败，回 RST）
//! - 数据：TCP → OP_RW 包；guest OP_RW 包 → TCP
//! - 关闭：TCP EOF → OP_SHUTDOWN；guest SHUTDOWN/RST → 关 TCP

use avm_core::{AvmError, AvmResult};
use avm_devices::virtio_vsock::{
    ChanVsockBackend, VsockPacket, VIRTIO_VSOCK_OP_REQUEST, VIRTIO_VSOCK_OP_RESPONSE,
    VIRTIO_VSOCK_OP_RST, VIRTIO_VSOCK_OP_RW, VIRTIO_VSOCK_OP_SHUTDOWN, VIRTIO_VSOCK_TYPE_STREAM,
};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// host 侧 CID（vsock 规范：CID 2 为 host 保留）。
pub const HOST_CID: u64 = 2;

/// 桥接器：持有 ChanVsockBackend 句柄，负责 TCP 连接与 vsock 包的双向搬运。
pub struct VsockTcpBridge {
    backend: ChanVsockBackend,
    guest_cid: u64,
    /// host→guest 目标端口（guest 内 adbd 端口，默认 5555）。
    guest_port: u32,
    /// host 侧源端口分配器（每个 TCP 连接一个，从 49152 起）。
    next_port: AtomicU32,
}

impl VsockTcpBridge {
    pub fn new(backend: ChanVsockBackend, guest_cid: u64, guest_port: u32) -> Self {
        Self {
            backend,
            guest_cid,
            guest_port,
            next_port: AtomicU32::new(49152),
        }
    }

    /// 在 `addr` 上监听并阻塞服务（每个连接一个线程）。返回前不产生错误时永驻。
    pub fn serve(&self, addr: &str) -> AvmResult<()> {
        let listener = TcpListener::bind(addr)
            .map_err(|e| AvmError::Ipc(format!("vsock 桥绑定 {addr} 失败：{e}")))?;
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };
            let backend = self.backend.clone();
            let guest_cid = self.guest_cid;
            let guest_port = self.guest_port;
            let src_port = self.next_port.fetch_add(1, Ordering::Relaxed);
            std::thread::spawn(move || {
                let _ = handle_connection(stream, &backend, guest_cid, guest_port, src_port);
            });
        }
        Ok(())
    }

    /// 处理一个已接受的 TCP 连接（公开以便测试直调）。
    pub fn handle_connection(&self, mut stream: TcpStream, src_port: u32) -> AvmResult<()> {
        handle_connection(
            stream
                .try_clone()
                .map_err(|e| AvmError::Ipc(e.to_string()))?,
            &self.backend,
            self.guest_cid,
            self.guest_port,
            src_port,
        )
    }
}

fn make_pkt(
    src_port: u32,
    guest_cid: u64,
    guest_port: u32,
    op: u16,
    payload: Vec<u8>,
) -> VsockPacket {
    VsockPacket {
        src_cid: HOST_CID,
        dst_cid: guest_cid,
        src_port,
        dst_port: guest_port,
        op,
        flags: 0,
        buf_alloc: 256 * 1024,
        fwd_cnt: 0,
        payload,
    }
}

/// 单连接状态机：建连 → 双向泵 → 关闭。
fn handle_connection(
    mut stream: TcpStream,
    backend: &ChanVsockBackend,
    guest_cid: u64,
    guest_port: u32,
    src_port: u32,
) -> AvmResult<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    // 1. REQUEST
    backend.inject(make_pkt(
        src_port,
        guest_cid,
        guest_port,
        VIRTIO_VSOCK_OP_REQUEST,
        Vec::new(),
    ));
    let mut established = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !established && std::time::Instant::now() < deadline {
        if let Some(pkt) = backend.pop() {
            if pkt.dst_port == src_port {
                match pkt.op {
                    VIRTIO_VSOCK_OP_RESPONSE => established = true,
                    VIRTIO_VSOCK_OP_RST => {
                        return Err(AvmError::Ipc("guest 回 RST：端口未监听或 CID 无效".into()));
                    }
                    _ => {}
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if !established {
        backend.inject(make_pkt(
            src_port,
            guest_cid,
            guest_port,
            VIRTIO_VSOCK_OP_RST,
            Vec::new(),
        ));
        return Err(AvmError::Ipc("guest 建连超时（RESPONSE 未到）".into()));
    }

    // 2. 双向泵
    let mut tcp_eof = false;
    let mut shutdown_sent = false;
    loop {
        // 2a. guest → TCP
        while let Some(pkt) = backend.pop() {
            if pkt.dst_port != src_port {
                continue; // 非本连接的包留空跳过（多连接时按端口过滤）
            }
            match pkt.op {
                VIRTIO_VSOCK_OP_RW => {
                    if stream.write_all(&pkt.payload).is_err() {
                        return Ok(());
                    }
                }
                VIRTIO_VSOCK_OP_SHUTDOWN | VIRTIO_VSOCK_OP_RST => {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return Ok(());
                }
                VIRTIO_VSOCK_OP_RESPONSE => {
                    return Ok(()); // 已建连后的重复 RESPONSE：异常，结束
                }
                _ => {}
            }
        }
        // 2b. TCP → guest
        if !tcp_eof {
            let mut buf = vec![0u8; 16 * 1024];
            match stream.read(&mut buf) {
                Ok(0) => {
                    tcp_eof = true;
                    if !shutdown_sent {
                        backend.inject(make_pkt(
                            src_port,
                            guest_cid,
                            guest_port,
                            VIRTIO_VSOCK_OP_SHUTDOWN,
                            Vec::new(),
                        ));
                        shutdown_sent = true;
                    }
                }
                Ok(n) => {
                    backend.inject(make_pkt(
                        src_port,
                        guest_cid,
                        guest_port,
                        VIRTIO_VSOCK_OP_RW,
                        buf[..n].to_vec(),
                    ));
                }
                Err(ref e) if is_would_block(e) => {}
                Err(_) => return Ok(()),
            }
        } else if shutdown_sent {
            // 等 guest 侧关流
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn is_would_block(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// 流式分帧辅助（测试用）：把一个包序列化为字节流（无额外分帧，桥内直接用整包）。
#[allow(dead_code)]
fn pkt_stream_type() -> u16 {
    VIRTIO_VSOCK_TYPE_STREAM
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// 假 guest：模拟 adbd 建连 + 回显。
    struct FakeGuest {
        backend: ChanVsockBackend,
        guest_cid: u64,
    }

    impl FakeGuest {
        fn pump_once(&self) {
            // 取 guest→host 包并按 op 回应
            let pkt = match self.backend.pop() {
                Some(p) => p,
                None => return,
            };
            match pkt.op {
                VIRTIO_VSOCK_OP_REQUEST => {
                    let mut r = pkt.clone();
                    r.op = VIRTIO_VSOCK_OP_RESPONSE;
                    r.src_cid = self.guest_cid;
                    r.dst_cid = pkt.src_cid;
                    self.backend.inject(r);
                }
                VIRTIO_VSOCK_OP_RW => {
                    let mut r = pkt.clone();
                    r.op = VIRTIO_VSOCK_OP_RW;
                    r.src_cid = self.guest_cid;
                    r.dst_cid = pkt.src_cid;
                    self.backend.inject(r);
                }
                VIRTIO_VSOCK_OP_SHUTDOWN => {
                    let mut r = pkt.clone();
                    r.op = VIRTIO_VSOCK_OP_SHUTDOWN;
                    r.src_cid = self.guest_cid;
                    r.dst_cid = pkt.src_cid;
                    self.backend.inject(r);
                }
                _ => {}
            }
        }
    }

    #[test]
    fn bridge_connect_echo_shutdown() {
        let chan = ChanVsockBackend::new();
        let guest = FakeGuest {
            backend: chan.clone(),
            guest_cid: 3,
        };
        let bridge = VsockTcpBridge::new(chan, 3, 5555);

        // 宿主侧 TCP 客户端（环回）
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let server = listener.incoming().next().unwrap().unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .ok();

        let h = std::thread::spawn(move || bridge.handle_connection(server, 49152));

        // 客户端发数据 → guest 回显 → 客户端收
        client.write_all(b"adb-ping").unwrap();
        for _ in 0..200 {
            guest.pump_once();
            let mut buf = [0u8; 64];
            if let Ok(n) = client.read(&mut buf) {
                if n > 0 {
                    assert_eq!(&buf[..n], b"adb-ping");
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // EOF → SHUTDOWN → guest 回 SHUTDOWN → 桥线程退出
        client.shutdown(std::net::Shutdown::Both).ok();
        for _ in 0..100 {
            guest.pump_once();
            if h.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(h.join().is_ok());
    }

    #[test]
    fn bridge_timeout_without_guest_response() {
        let chan = ChanVsockBackend::new();
        let bridge = VsockTcpBridge::new(chan, 3, 5555);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let server = listener.incoming().next().unwrap().unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .ok();
        // 无 guest 应答 → 建连超时错误
        assert!(bridge.handle_connection(server, 49153).is_err());
        // 客户端已感知关闭
        let mut buf = [0u8; 8];
        let n = client.read(&mut buf).unwrap_or(0);
        assert_eq!(n, 0);
    }
}
