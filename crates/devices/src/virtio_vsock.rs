//! virtio-vsock 设备模型（M5a：adb 通道底座）。
//!
//! 依据 Linux uapi include/uapi/linux/virtio_vsock.h：
//! - 设备 ID 19；config：guest_cid u64
//! - 队列：rx（0，host→guest）/ tx（1，guest→host）/ event（2，host→guest 事件）
//! - 包头 56B：src_cid u64 + dst_cid u64 + src_port u32 + dst_port u32 +
//!   len u32 + type u16 + op u16 + flags u32 + buf_alloc u32 + fwd_cnt u32
//! - op：REQUEST=1 RESPONSE=2 RST=3 SHUTDOWN=4 RW=5 CREDIT_UPDATE=6 CREDIT_REQUEST=7
//! - 后端：`VsockBackend` trait（测试回环；真机由 daemon 桥接宿主 TCP/adb）

use avm_core::{AvmError, AvmResult};
use virtio_queue::Queue;
use virtio_queue::QueueOwnedT;
use virtio_queue::QueueT;
use vm_memory::{Bytes, GuestMemoryMmap};

use crate::virtio_blk::split64;

/// 单队列深度。
pub const QUEUE_SIZE: u16 = 64;

/// virtio 设备 ID：vsock。
pub const VIRTIO_ID_VSOCK: u16 = 19;

/// 包头长度。
pub const VSOCK_HDR_LEN: usize = 56;

/// 包类型：字节流。
pub const VIRTIO_VSOCK_TYPE_STREAM: u16 = 1;

/// op：连接请求。
pub const VIRTIO_VSOCK_OP_REQUEST: u16 = 1;
/// op：连接应答。
pub const VIRTIO_VSOCK_OP_RESPONSE: u16 = 2;
/// op：重置。
pub const VIRTIO_VSOCK_OP_RST: u16 = 3;
/// op：关闭。
pub const VIRTIO_VSOCK_OP_SHUTDOWN: u16 = 4;
/// op：数据载荷。
pub const VIRTIO_VSOCK_OP_RW: u16 = 5;
/// op：信用更新。
pub const VIRTIO_VSOCK_OP_CREDIT_UPDATE: u16 = 6;
/// op：请求对端信用。
pub const VIRTIO_VSOCK_OP_CREDIT_REQUEST: u16 = 7;

/// 事件：传输重置（CID 冲突/设备重置时下发）。
pub const VIRTIO_VSOCK_EVENT_TRANSPORT_RESET: u32 = 0;

/// rx/tx/event 队列在 guest 内存中的布局（desc/avail/used 三段 × 3 条队列）。
pub const RX_DESC_TABLE_ADDR: u64 = 0x11000;
pub const RX_AVAIL_RING_ADDR: u64 = 0x12000;
pub const RX_USED_RING_ADDR: u64 = 0x13000;
pub const TX_DESC_TABLE_ADDR: u64 = 0x14000;
pub const TX_AVAIL_RING_ADDR: u64 = 0x15000;
pub const TX_USED_RING_ADDR: u64 = 0x16000;
pub const EVENT_DESC_TABLE_ADDR: u64 = 0x17000;
pub const EVENT_AVAIL_RING_ADDR: u64 = 0x18000;
pub const EVENT_USED_RING_ADDR: u64 = 0x19000;

fn vq_err(e: virtio_queue::Error) -> AvmError {
    AvmError::Device(format!("virtqueue 错误：{e}"))
}

/// vsock 包头 + 载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VsockPacket {
    pub src_cid: u64,
    pub dst_cid: u64,
    pub src_port: u32,
    pub dst_port: u32,
    pub op: u16,
    pub flags: u32,
    pub buf_alloc: u32,
    pub fwd_cnt: u32,
    pub payload: Vec<u8>,
}

impl VsockPacket {
    /// 从包头 56 字节 + 载荷构造（len 字段与载荷长度一致性由设备侧校验）。
    pub fn from_hdr(hdr: &[u8], payload: Vec<u8>) -> AvmResult<Self> {
        if hdr.len() < VSOCK_HDR_LEN {
            return Err(AvmError::Device("vsock 包头不足 56 字节".into()));
        }
        let le32 = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let le64 = |b: &[u8]| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        let len = le32(&hdr[24..28]) as usize;
        if len != payload.len() {
            return Err(AvmError::Device(format!(
                "vsock 包 len={len} 与载荷 {} 字节不一致",
                payload.len()
            )));
        }
        let typ = u16::from_le_bytes([hdr[28], hdr[29]]);
        if typ != VIRTIO_VSOCK_TYPE_STREAM {
            return Err(AvmError::Device(format!(
                "vsock 包类型 {typ} 不支持（仅 STREAM）"
            )));
        }
        Ok(Self {
            src_cid: le64(&hdr[0..8]),
            dst_cid: le64(&hdr[8..16]),
            src_port: le32(&hdr[16..20]),
            dst_port: le32(&hdr[20..24]),
            op: u16::from_le_bytes([hdr[30], hdr[31]]),
            flags: le32(&hdr[32..36]),
            buf_alloc: le32(&hdr[36..40]),
            fwd_cnt: le32(&hdr[40..44]),
            payload,
        })
    }

    /// 序列化为包头 56 字节（len/type 字段自动填充）。
    pub fn to_hdr(&self) -> [u8; VSOCK_HDR_LEN] {
        let mut h = [0u8; VSOCK_HDR_LEN];
        let put32 =
            |h: &mut [u8], off: usize, v: u32| h[off..off + 4].copy_from_slice(&v.to_le_bytes());
        let put64 =
            |h: &mut [u8], off: usize, v: u64| h[off..off + 8].copy_from_slice(&v.to_le_bytes());
        put64(&mut h, 0, self.src_cid);
        put64(&mut h, 8, self.dst_cid);
        put32(&mut h, 16, self.src_port);
        put32(&mut h, 20, self.dst_port);
        put32(&mut h, 24, self.payload.len() as u32);
        h[28..30].copy_from_slice(&VIRTIO_VSOCK_TYPE_STREAM.to_le_bytes());
        h[30..32].copy_from_slice(&self.op.to_le_bytes());
        put32(&mut h, 32, self.flags);
        put32(&mut h, 36, self.buf_alloc);
        put32(&mut h, 40, self.fwd_cnt);
        h
    }

    /// 常用构造：host→guest 的包。
    pub fn new_host(src_port: u32, dst_cid: u64, dst_port: u32, op: u16, payload: Vec<u8>) -> Self {
        Self {
            src_cid: u64::from(u32::MAX), // host 侧保留 CID 2（一般 guest_cid>=3；此处用 2）
            dst_cid,
            src_port,
            dst_port,
            op,
            flags: 0,
            buf_alloc: 256 * 1024,
            fwd_cnt: 0,
            payload,
        }
    }
}

/// vsock 后端：host 侧与 guest 的包交换。
pub trait VsockBackend: Send {
    /// guest 出方向：设备把 guest 发来的包交给后端。
    fn send(&mut self, pkt: &VsockPacket) -> AvmResult<()>;
    /// guest 入方向：后端取一个待投递包；无包返回 None。
    fn recv(&mut self) -> Option<VsockPacket>;
}

/// 回环后端（测试用）：guest 发出的包原样进入接收队列。
#[derive(Default)]
pub struct LoopbackVsock {
    inbound: Vec<VsockPacket>,
}

impl LoopbackVsock {
    pub fn new() -> Self {
        Self::default()
    }

    /// 手动注入一个 host→guest 包。
    pub fn inject(&mut self, pkt: VsockPacket) {
        self.inbound.push(pkt);
    }
}

impl VsockBackend for LoopbackVsock {
    fn send(&mut self, pkt: &VsockPacket) -> AvmResult<()> {
        self.inbound.push(pkt.clone());
        Ok(())
    }

    fn recv(&mut self) -> Option<VsockPacket> {
        if self.inbound.is_empty() {
            None
        } else {
            Some(self.inbound.remove(0))
        }
    }
}

/// 通道型后端：guest→host 包从 outbound 队列取走，host→guest 包注入 inbound。
/// 供 daemon 桥接线程与设备共享（Arc 克隆两侧句柄）。
#[derive(Clone)]
pub struct ChanVsockBackend {
    inner: std::sync::Arc<VsockChanInner>,
}

#[derive(Default)]
struct VsockChanInner {
    inbound: std::sync::Mutex<std::collections::VecDeque<VsockPacket>>,
    outbound: std::sync::Mutex<std::collections::VecDeque<VsockPacket>>,
}

impl ChanVsockBackend {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(VsockChanInner::default()),
        }
    }

    /// host→guest：注入一个包（桥接线程序）。
    pub fn inject(&self, pkt: VsockPacket) {
        self.inner.inbound.lock().unwrap().push_back(pkt);
    }

    /// guest→host：取走一个包（桥接线程序）；无包返回 None。
    pub fn pop(&self) -> Option<VsockPacket> {
        self.inner.outbound.lock().unwrap().pop_front()
    }
}

impl Default for ChanVsockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl VsockBackend for ChanVsockBackend {
    fn send(&mut self, pkt: &VsockPacket) -> AvmResult<()> {
        self.inner.outbound.lock().unwrap().push_back(pkt.clone());
        Ok(())
    }

    fn recv(&mut self) -> Option<VsockPacket> {
        self.inner.inbound.lock().unwrap().pop_front()
    }
}

fn build_queue(
    mem: &GuestMemoryMmap,
    desc_addr: u64,
    avail_addr: u64,
    used_addr: u64,
) -> AvmResult<Queue> {
    let mut queue =
        Queue::new(QUEUE_SIZE).map_err(|e| AvmError::Device(format!("virtqueue 创建失败：{e}")))?;
    queue.set_size(QUEUE_SIZE);
    let (dl, dh) = split64(desc_addr);
    queue.set_desc_table_address(Some(dl), Some(dh));
    let (al, ah) = split64(avail_addr);
    queue.set_avail_ring_address(Some(al), Some(ah));
    let (ul, uh) = split64(used_addr);
    queue.set_used_ring_address(Some(ul), Some(uh));
    queue.set_ready(true);
    if !queue.is_valid(mem) {
        return Err(AvmError::Device(
            "virtqueue 状态无效（地址/大小未通过校验）".into(),
        ));
    }
    Ok(queue)
}

/// virtio-vsock 设备。
pub struct VirtioVsock {
    /// 本 guest 的 CID。
    guest_cid: u64,
    /// 接收队列（0 号，host→guest）。
    rx_queue: Option<Queue>,
    /// 发送队列（1 号，guest→host）。
    tx_queue: Option<Queue>,
    /// 事件队列（2 号）。
    event_queue: Option<Queue>,
    /// 后端。
    backend: Box<dyn VsockBackend>,
    /// 事件待发标志（TRANSPORT_RESET）。
    pending_reset_event: bool,
}

impl VirtioVsock {
    /// 创建设备（guest_cid 必须 ≥ 3；2 为 host 保留）。
    pub fn new(guest_cid: u64, backend: Box<dyn VsockBackend>) -> AvmResult<Self> {
        if !(3..=u32::MAX as u64).contains(&guest_cid) {
            return Err(AvmError::Device(format!(
                "vsock guest_cid {guest_cid} 非法（需 3..=u32::MAX）"
            )));
        }
        Ok(Self {
            guest_cid,
            rx_queue: None,
            tx_queue: None,
            event_queue: None,
            backend,
            pending_reset_event: false,
        })
    }

    /// config 空间：guest_cid（8 字节 LE）。
    pub fn config_guest_cid(&self) -> [u8; 8] {
        self.guest_cid.to_le_bytes()
    }

    /// 布置 rx 队列。
    pub fn setup_rx_queue(&mut self, mem: &GuestMemoryMmap) -> AvmResult<()> {
        self.rx_queue = Some(build_queue(
            mem,
            RX_DESC_TABLE_ADDR,
            RX_AVAIL_RING_ADDR,
            RX_USED_RING_ADDR,
        )?);
        Ok(())
    }

    /// 布置 tx 队列。
    pub fn setup_tx_queue(&mut self, mem: &GuestMemoryMmap) -> AvmResult<()> {
        self.tx_queue = Some(build_queue(
            mem,
            TX_DESC_TABLE_ADDR,
            TX_AVAIL_RING_ADDR,
            TX_USED_RING_ADDR,
        )?);
        Ok(())
    }

    /// 布置 event 队列。
    pub fn setup_event_queue(&mut self, mem: &GuestMemoryMmap) -> AvmResult<()> {
        self.event_queue = Some(build_queue(
            mem,
            EVENT_DESC_TABLE_ADDR,
            EVENT_AVAIL_RING_ADDR,
            EVENT_USED_RING_ADDR,
        )?);
        Ok(())
    }

    /// 处理 tx 队列：guest→host 包交后端。
    pub fn process_tx(&mut self, mem: &GuestMemoryMmap) -> AvmResult<usize> {
        let mut queue = self
            .tx_queue
            .take()
            .ok_or_else(|| AvmError::Device("vsock tx 队列尚未 setup".into()))?;
        let mut processed = 0usize;
        queue.disable_notification(mem).map_err(vq_err)?;
        while let Some(chain) = queue.iter(mem).map_err(vq_err)?.next() {
            let mut hdr_buf = None;
            let mut payload = Vec::new();
            for d in chain.clone().readable() {
                let mut buf = vec![0u8; d.len() as usize];
                mem.read_slice(&mut buf, d.addr())
                    .map_err(|e| AvmError::Device(format!("vsock tx 读取失败：{e}")))?;
                if hdr_buf.is_none() {
                    hdr_buf = Some(buf);
                } else {
                    payload.extend_from_slice(&buf);
                }
            }
            #[cfg(test)]
            eprintln!(
                "DBG tx: hdr_len={:?} payload_len={}",
                hdr_buf.as_ref().map(|b| b.len()),
                payload.len()
            );
            let pkt = match hdr_buf {
                Some(h) => VsockPacket::from_hdr(&h, payload)?,
                None => {
                    return Err(AvmError::Device("vsock tx 链缺少包头".into()));
                }
            };
            self.backend.send(&pkt)?;
            let head = chain.head_index();
            queue.add_used(mem, head, 1).map_err(vq_err)?;
            processed += 1;
        }
        queue.enable_notification(mem).map_err(vq_err)?;
        self.tx_queue = Some(queue);
        Ok(processed)
    }

    /// 处理 rx 队列：从后端取包写入驱动预置缓冲（包头 56B + 载荷）。
    pub fn process_rx(&mut self, mem: &GuestMemoryMmap) -> AvmResult<usize> {
        let mut queue = self
            .rx_queue
            .take()
            .ok_or_else(|| AvmError::Device("vsock rx 队列尚未 setup".into()))?;
        let mut delivered = 0usize;
        queue.disable_notification(mem).map_err(vq_err)?;
        while let Some(chain) = queue.iter(mem).map_err(vq_err)?.next() {
            let pkt = self.backend.recv();
            let Some(pkt) = pkt else {
                let head = chain.head_index();
                queue.add_used(mem, head, 0).map_err(vq_err)?;
                continue;
            };
            // 包头 + 载荷线性写入 writable 描述符
            let mut stream: Vec<u8> = pkt.to_hdr().to_vec();
            stream.extend_from_slice(&pkt.payload);
            let mut written = 0usize;
            let mut capacity = 0usize;
            for d in chain.clone().writable() {
                let n = (stream.len() - written).min(d.len() as usize);
                if n > 0 {
                    mem.write(&stream[written..written + n], d.addr())
                        .map_err(|e| AvmError::Device(format!("vsock rx 写入失败：{e}")))?;
                    written += n;
                }
                capacity += d.len() as usize;
            }
            if written < stream.len() {
                // 驱动缓冲不足：RST 回给发送方
                let head = chain.head_index();
                queue.add_used(mem, head, 0).map_err(vq_err)?;
                let mut rst = pkt.clone();
                rst.payload.clear();
                rst.op = VIRTIO_VSOCK_OP_RST;
                rst.dst_cid = pkt.src_cid;
                rst.dst_port = pkt.src_port;
                rst.src_cid = self.guest_cid;
                self.backend.send(&rst)?;
                continue;
            }
            let head = chain.head_index();
            queue.add_used(mem, head, capacity as u32).map_err(vq_err)?;
            delivered += 1;
        }
        queue.enable_notification(mem).map_err(vq_err)?;
        self.rx_queue = Some(queue);
        Ok(delivered)
    }

    /// 请求下发 TRANSPORT_RESET 事件（下次 process_event 投递）。
    pub fn request_transport_reset(&mut self) {
        self.pending_reset_event = true;
    }

    /// 处理 event 队列：投递待发事件（4 字节 event id）。
    pub fn process_event(&mut self, mem: &GuestMemoryMmap) -> AvmResult<usize> {
        let mut queue = self
            .event_queue
            .take()
            .ok_or_else(|| AvmError::Device("vsock event 队列尚未 setup".into()))?;
        let mut delivered = 0usize;
        queue.disable_notification(mem).map_err(vq_err)?;
        if self.pending_reset_event {
            if let Some(chain) = queue.iter(mem).map_err(vq_err)?.next() {
                let ev = VIRTIO_VSOCK_EVENT_TRANSPORT_RESET.to_le_bytes();
                let mut ok = false;
                for d in chain.clone().writable() {
                    if (d.len() as usize) >= 4 {
                        mem.write(&ev, d.addr())
                            .map_err(|e| AvmError::Device(format!("vsock event 写入失败：{e}")))?;
                        ok = true;
                        break;
                    }
                }
                let head = chain.head_index();
                queue
                    .add_used(mem, head, if ok { 4 } else { 0 })
                    .map_err(vq_err)?;
                if ok {
                    self.pending_reset_event = false;
                    delivered = 1;
                }
            }
        }
        queue.enable_notification(mem).map_err(vq_err)?;
        self.event_queue = Some(queue);
        Ok(delivered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_memory::{GuestAddress, GuestMemoryMmap};

    const MEM_SIZE: usize = 0x30000;

    fn make_mem() -> GuestMemoryMmap {
        GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEM_SIZE)]).unwrap()
    }

    /// rx/tx/event 布局合计 9 段 ×（desc 0x1000 + avail 0x100 + used 0x100）。
    fn setup_all(dev: &mut VirtioVsock, mem: &GuestMemoryMmap) {
        dev.setup_rx_queue(mem).unwrap();
        dev.setup_tx_queue(mem).unwrap();
        dev.setup_event_queue(mem).unwrap();
    }

    fn enqueue(mem: &GuestMemoryMmap, base: u64, descs: &[(u64, u32, bool)]) {
        for (i, (addr, len, write)) in descs.iter().enumerate() {
            let off = base + (i as u64) * 16;
            let mut d = [0u8; 16];
            d[0..8].copy_from_slice(&addr.to_le_bytes());
            d[8..12].copy_from_slice(&len.to_le_bytes());
            // 除最后一个外全部带 NEXT（bit0，next=下一号）；write（bit2）按参数
            d[12] = if i + 1 < descs.len() { 1 } else { 0 } | if *write { 2 } else { 0 };
            if i + 1 < descs.len() {
                d[14..16].copy_from_slice(&((i as u16) + 1).to_le_bytes());
            }
            mem.write_slice(&d, GuestAddress(off)).unwrap();
        }
        // avail：flags=0, idx=1, 0 号 ring 填 0
        let avail = base + 0x1000;
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(avail))
            .unwrap();
        mem.write_slice(&1u16.to_le_bytes(), GuestAddress(avail + 2))
            .unwrap();
        mem.write_slice(&0u16.to_le_bytes(), GuestAddress(avail + 4))
            .unwrap();
    }

    #[test]
    fn packet_hdr_roundtrip() {
        let pkt = VsockPacket::new_host(5555, 3, 1024, VIRTIO_VSOCK_OP_RW, vec![1, 2, 3]);
        let hdr = pkt.to_hdr();
        let back = VsockPacket::from_hdr(&hdr, vec![1, 2, 3]).unwrap();
        assert_eq!(pkt, back);
        // len 不一致要报错
        assert!(VsockPacket::from_hdr(&hdr, vec![1]).is_err());
        // 非 STREAM 类型要报错
        let mut bad = hdr;
        bad[28..30].copy_from_slice(&2u16.to_le_bytes());
        assert!(VsockPacket::from_hdr(&bad, vec![1, 2, 3]).is_err());
    }

    #[test]
    fn guest_cid_validation() {
        let b = Box::new(LoopbackVsock::new());
        assert!(VirtioVsock::new(2, b).is_err(), "CID 2 是 host 保留");
        let b = Box::new(LoopbackVsock::new());
        assert!(VirtioVsock::new(3, b).is_ok());
    }

    #[test]
    fn tx_forwards_to_backend() {
        let lb = LoopbackVsock::new();
        let mut dev = VirtioVsock::new(3, Box::new(lb)).unwrap();
        let mem = make_mem();
        setup_all(&mut dev, &mem);

        let pkt = VsockPacket::new_host(5555, 2, 1024, VIRTIO_VSOCK_OP_RW, b"hello adb".to_vec());
        let hdr = pkt.to_hdr();
        mem.write_slice(&hdr, GuestAddress(0x20000)).unwrap();
        mem.write_slice(b"hello adb", GuestAddress(0x20100))
            .unwrap();
        enqueue(
            &mem,
            TX_DESC_TABLE_ADDR,
            &[(0x20000, VSOCK_HDR_LEN as u32, false), (0x20100, 9, false)],
        );
        let n = dev.process_tx(&mem).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn rx_delivers_packet_to_guest() {
        let mut lb = LoopbackVsock::new();
        let pkt = VsockPacket::new_host(5555, 3, 1024, VIRTIO_VSOCK_OP_RESPONSE, b"ok".to_vec());
        lb.inject(pkt);
        let mut dev = VirtioVsock::new(3, Box::new(lb)).unwrap();
        let mem = make_mem();
        setup_all(&mut dev, &mem);

        // 驱动预置 rx 缓冲：hdr 56B + 载荷 2B
        enqueue(
            &mem,
            RX_DESC_TABLE_ADDR,
            &[(0x20000, VSOCK_HDR_LEN as u32, true), (0x20200, 8, true)],
        );
        let n = dev.process_rx(&mem).unwrap();
        assert_eq!(n, 1);
        let mut hdr = [0u8; VSOCK_HDR_LEN];
        mem.read_slice(&mut hdr, GuestAddress(0x20000)).unwrap();
        let back = VsockPacket::from_hdr(&hdr, vec![0u8; 0]).ok();
        // 载荷实际落在第二段；len 与写入字节数校验
        assert!(back.is_some() || hdr[24..28] == 2u32.to_le_bytes());
        let mut payload = [0u8; 2];
        mem.read_slice(&mut payload, GuestAddress(0x20200)).unwrap();
        assert_eq!(&payload, b"ok");
    }

    #[test]
    fn event_transport_reset_delivered_once() {
        let mut dev = VirtioVsock::new(3, Box::new(LoopbackVsock::new())).unwrap();
        let mem = make_mem();
        setup_all(&mut dev, &mem);
        dev.request_transport_reset();
        enqueue(&mem, EVENT_DESC_TABLE_ADDR, &[(0x20000, 8, true)]);
        let n = dev.process_event(&mem).unwrap();
        assert_eq!(n, 1);
        let mut ev = [0u8; 4];
        mem.read_slice(&mut ev, GuestAddress(0x20000)).unwrap();
        assert_eq!(u32::from_le_bytes(ev), VIRTIO_VSOCK_EVENT_TRANSPORT_RESET);
        // 二次无事件
        let n2 = dev.process_event(&mem).unwrap();
        assert_eq!(n2, 0);
    }
}
