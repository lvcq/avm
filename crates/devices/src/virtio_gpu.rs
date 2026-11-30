//! virtio-gpu 2D 设备模型（M4a）。
//!
//! 最小 virtio-gpu 2D 协议（controlq，cursorq M4a 不实现）：
//! - GET_DISPLAY_INFO：返回单显示头（固定 800x600）
//! - RESOURCE_CREATE_2D / RESOURCE_UNREF：host 侧 2D 资源（RGBA host 镜像）
//! - RESOURCE_ATTACH_BACKING：登记 guest backing 内存段
//! - TRANSFER_TO_HOST_2D：guest backing → host 镜像（按矩形）
//! - SET_SCANOUT：资源绑定扫描输出
//! - RESOURCE_FLUSH：host 镜像 → scanout 帧缓冲
//! 截图出口：`framebuffer()` 返回 scanout 帧缓冲（RGBA）。

use avm_core::{AvmError, AvmResult};
use virtio_queue::Queue;
use virtio_queue::QueueT;
use virtio_queue::{Error as VqError, QueueOwnedT};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use crate::display::FrameSink;
use crate::virtio_blk::split64;

/// 单队列深度。
pub const QUEUE_SIZE: u16 = 64;
/// 虚拟显示分辨率（M4a 固定单头）。
pub const DISPLAY_WIDTH: u32 = 800;
pub const DISPLAY_HEIGHT: u32 = 600;
/// 每像素 4 字节（B8G8R8A8_UNORM）。
pub const PIXEL_SIZE: usize = 4;
/// B8G8R8A8_UNORM 格式 ID。
pub const FORMAT_B8G8R8A8_UNORM: u32 = 1;

/// 控制队列（0 号）布局。
pub const CTRL_DESC_TABLE_ADDR: u64 = 0xB000;
pub const CTRL_AVAIL_RING_ADDR: u64 = 0xC000;
pub const CTRL_USED_RING_ADDR: u64 = 0xD000;
/// 光标队列（1 号）布局（M4a 预留）。
pub const CURSOR_DESC_TABLE_ADDR: u64 = 0xE000;
pub const CURSOR_AVAIL_RING_ADDR: u64 = 0xF000;
pub const CURSOR_USED_RING_ADDR: u64 = 0x10000;

// ---- 命令码（virtio-gpu 规范）----
pub const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
pub const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
pub const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
/// W9.1 修正：真实 uapi 为 0x0105（0x0109 是 GET_CAPSET），guest 真内核驱动按此路由
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
/// capset 查询（W9.1）
pub const VIRTIO_GPU_CMD_GET_CAPSET_INFO: u32 = 0x0108;
pub const VIRTIO_GPU_CMD_GET_CAPSET: u32 = 0x0109;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB: u32 = 0x010c;

/// 3D 命令（uapi virtio_gpu.h 0x0200 段，W9.1）
pub const VIRTIO_GPU_CMD_CTX_CREATE: u32 = 0x0200;
pub const VIRTIO_GPU_CMD_CTX_DESTROY: u32 = 0x0201;
pub const VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
pub const VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
pub const VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
pub const VIRTIO_GPU_CMD_SUBMIT_3D: u32 = 0x0207;
pub const VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB: u32 = 0x0208;
pub const VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB: u32 = 0x0209;

/// capset id（uapi）
pub const VIRTIO_GPU_CAPSET_VIRGL: u32 = 1;
pub const VIRTIO_GPU_CAPSET_VIRGL2: u32 = 2;
pub const VIRTIO_GPU_CAPSET_GFXSTREAM: u32 = 3;
pub const VIRTIO_GPU_CAPSET_VENUS: u32 = 4;

// ---- 响应码 ----
pub const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
pub const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub const VIRTIO_GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
pub const VIRTIO_GPU_RESP_OK_CAPSET: u32 = 0x1103;
/// MAP_BLOB 响应（uapi：VIRTIO_GPU_RESP_OK_MAP_INFO）。
pub const VIRTIO_GPU_RESP_OK_MAP_INFO: u32 = 0x1104;
pub const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
pub const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
pub const VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
pub const VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

fn vq_err(e: VqError) -> AvmError {
    AvmError::Device(format!("virtqueue 错误：{e}"))
}

/// 矩形（16 字节）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl GpuRect {
    fn from_bytes(b: &[u8]) -> Self {
        Self {
            x: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            y: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            width: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            height: u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
        }
    }

    fn to_bytes(self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..4].copy_from_slice(&self.x.to_le_bytes());
        b[4..8].copy_from_slice(&self.y.to_le_bytes());
        b[8..12].copy_from_slice(&self.width.to_le_bytes());
        b[12..16].copy_from_slice(&self.height.to_le_bytes());
        b
    }
}

/// 控制命令头（24 字节）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CtrlHeader {
    pub cmd_type: u32,
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u32,
}

impl CtrlHeader {
    fn from_bytes(b: &[u8]) -> Result<Self, AvmError> {
        if b.len() < 24 {
            return Err(AvmError::Device("控制头不足 24 字节".into()));
        }
        Ok(Self {
            cmd_type: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            flags: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            fence_id: u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
            ctx_id: u32::from_le_bytes([b[16], b[17], b[18], b[19]]),
            ring_idx: u32::from_le_bytes([b[20], b[21], b[22], b[23]]),
        })
    }

    fn to_bytes(self) -> [u8; 24] {
        let mut b = [0u8; 24];
        b[0..4].copy_from_slice(&self.cmd_type.to_le_bytes());
        b[4..8].copy_from_slice(&self.flags.to_le_bytes());
        b[8..16].copy_from_slice(&self.fence_id.to_le_bytes());
        b[16..20].copy_from_slice(&self.ctx_id.to_le_bytes());
        b[20..24].copy_from_slice(&self.ring_idx.to_le_bytes());
        b
    }
}

/// host 侧 2D 资源。
#[derive(Debug)]
struct GpuResource {
    width: u32,
    height: u32,
    /// guest backing 内存段（gpa, len）。
    backing: Option<Vec<(u64, u32)>>,
    /// host 镜像（RGBA）。
    image: Vec<u8>,
    /// 3D 资源（CREATE_3D 创建，图像内容来自 3D 后端而非 backing 拷贝）。
    is_3d: bool,
}

impl GpuResource {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            backing: None,
            image: vec![0; width as usize * height as usize * PIXEL_SIZE],
            is_3d: false,
        }
    }

    /// 3D 资源：host 镜像由后端填充（W9.1 阶段先留空缓冲）。
    fn new_3d(width: u32, height: u32) -> Self {
        let mut r = Self::new(width, height);
        r.is_3d = true;
        r
    }
}

/// W9.1：3D 加速后端抽象（W9.2 由 rutabaga/gfxstream 实现，测试用 mock）。
pub trait Gpu3DBackend: Send {
    /// 支持的 capset 列表：(capset_id, max_version, max_size)
    fn capsets(&self) -> Vec<(u32, u32, u32)>;
    /// capset 内容（GET_CAPSET 响应负载）。
    fn capset_data(&mut self, capset_id: u32, version: u32) -> Option<Vec<u8>>;
    /// 创建 3D 资源。
    fn create_3d_resource(
        &mut self,
        res_id: u32,
        format: u32,
        width: u32,
        height: u32,
    ) -> AvmResult<()>;
    /// 3D 传输（host 侧填充资源像素）。
    fn transfer_to_host_3d(
        &mut self,
        res_id: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        offset: u32,
    ) -> AvmResult<()>;
    /// guest 命令流提交（gfxstream/virgl 命令字节流）。
    fn submit_3d(&mut self, ctx_id: u32, cmd: &[u8]) -> AvmResult<()>;
    /// 创建渲染上下文（CTX_CREATE 转发；context_init 低 8 位为 capset id）。
    fn ctx_create(&mut self, ctx_id: u32, context_init: u32) -> AvmResult<()> {
        let _ = (ctx_id, context_init);
        Ok(())
    }
    /// 销毁渲染上下文（CTX_DESTROY 转发）。
    fn ctx_destroy(&mut self, ctx_id: u32) -> AvmResult<()> {
        let _ = ctx_id;
        Ok(())
    }
    /// 上下文挂接资源（CTX_ATTACH_RESOURCE 转发）。
    fn ctx_attach(&mut self, ctx_id: u32, res_id: u32) -> AvmResult<()> {
        let _ = (ctx_id, res_id);
        Ok(())
    }
    /// 上下文解挂资源（CTX_DETACH_RESOURCE 转发）。
    fn ctx_detach(&mut self, ctx_id: u32, res_id: u32) -> AvmResult<()> {
        let _ = (ctx_id, res_id);
        Ok(())
    }
    /// W9.3：创建 blob 资源（RESOURCE_CREATE_BLOB 转发）。
    /// blob_mem：1=guest 2=host3d 3=host3d_guest；blob_flags：bit0=mappable bit1=shareable。
    fn create_blob(
        &mut self,
        res_id: u32,
        size: u64,
        blob_mem: u32,
        blob_flags: u32,
    ) -> AvmResult<()> {
        let _ = (res_id, size, blob_mem, blob_flags);
        Ok(())
    }
    /// W9.3：资源像素/数据读回（TRANSFER_FROM_HOST_3D → host→guest 拷贝的数据源）。
    fn read_resource(&mut self, res_id: u32, offset: u32, len: u32) -> AvmResult<Vec<u8>> {
        let _ = (res_id, offset, len);
        Ok(Vec::new())
    }
    /// W9.3：blob 映射属性（MAP_BLOB 响应的 map_info 位段）。
    fn map_info(&mut self, res_id: u32) -> AvmResult<u32> {
        let _ = res_id;
        Ok(0)
    }
}

/// virtio-gpu 2D 设备。
pub struct VirtioGpu {
    /// 资源表（id → 资源）。
    resources: std::collections::BTreeMap<u32, GpuResource>,
    /// 3D 上下文表（ctx_id → 关联资源集合）。
    contexts: std::collections::BTreeMap<u32, std::collections::HashSet<u32>>,
    /// 3D 加速后端（W9.2 接 rutabaga；None 时 3D 命令报 UNSPEC）。
    backend_3d: Option<Box<dyn Gpu3DBackend>>,
    /// scanout 0 绑定的资源 id。
    scanout_resource: Option<u32>,
    /// scanout 0 帧缓冲（RGBA，DISPLAY_WIDTH×DISPLAY_HEIGHT）。
    framebuffer: Vec<u8>,
    /// 控制队列。
    ctrl_queue: Option<Queue>,
    /// 光标队列（M4a 预留，不处理）。
    _cursor_queue: Option<Queue>,
    /// 呈现后端（M4b：flush 后调用）。
    sink: Option<Box<dyn FrameSink>>,
}

impl VirtioGpu {
    pub fn new() -> Self {
        Self {
            resources: std::collections::BTreeMap::new(),
            contexts: std::collections::BTreeMap::new(),
            backend_3d: None,
            scanout_resource: None,
            framebuffer: vec![0; DISPLAY_WIDTH as usize * DISPLAY_HEIGHT as usize * PIXEL_SIZE],
            ctrl_queue: None,
            _cursor_queue: None,
            sink: None,
        }
    }

    /// 挂载呈现后端（M4b）。
    pub fn set_sink(&mut self, sink: Box<dyn FrameSink>) {
        self.sink = Some(sink);
    }

    /// 挂载 3D 加速后端（W9.1/W9.2）。
    pub fn set_backend_3d(&mut self, backend: Box<dyn Gpu3DBackend>) {
        self.backend_3d = Some(backend);
    }

    /// 是否已挂载 3D 后端（设备特性协商用）。
    pub fn has_3d(&self) -> bool {
        self.backend_3d.is_some()
    }

    pub fn setup_ctrl_queue(&mut self, mem: &GuestMemoryMmap) -> AvmResult<()> {
        self.ctrl_queue = Some(build_queue(
            mem,
            CTRL_DESC_TABLE_ADDR,
            CTRL_AVAIL_RING_ADDR,
            CTRL_USED_RING_ADDR,
        )?);
        Ok(())
    }

    /// 布置光标队列（占位，不处理任何命令）。
    pub fn setup_cursor_queue(&mut self, mem: &GuestMemoryMmap) -> AvmResult<()> {
        self._cursor_queue = Some(build_queue(
            mem,
            CURSOR_DESC_TABLE_ADDR,
            CURSOR_AVAIL_RING_ADDR,
            CURSOR_USED_RING_ADDR,
        )?);
        Ok(())
    }

    /// 截图出口：scanout 帧缓冲（RGBA 逐行）。
    pub fn framebuffer(&self) -> &[u8] {
        &self.framebuffer
    }

    /// scanout 当前绑定的资源 id。
    pub fn scanout_resource(&self) -> Option<u32> {
        self.scanout_resource
    }

    /// 处理控制队列，返回已处理命令数。
    pub fn process_ctrl_queue(&mut self, mem: &GuestMemoryMmap) -> AvmResult<usize> {
        let mut queue = self
            .ctrl_queue
            .take()
            .ok_or_else(|| AvmError::Device("ctrl 队列尚未 setup".into()))?;
        let mut processed = 0usize;
        queue.disable_notification(mem).map_err(vq_err)?;
        while let Some(chain) = queue.iter(mem).map_err(vq_err)?.next() {
            let head = chain.head_index();
            // 响应缓冲 = 链的 writable 部分（首描述符）
            let resp = self.execute_command(mem, &chain);
            let (resp_type, extra) = resp;
            // 写响应：header（24B）+ 可选负载
            let resp_hdr = CtrlHeader {
                cmd_type: resp_type,
                flags: 0,
                fence_id: 0,
                ctx_id: 0,
                ring_idx: 0,
            }
            .to_bytes();
            let mut written = 0usize;
            let total = resp_hdr.len() + extra.len();
            for d in chain.clone().writable() {
                if written >= total {
                    break;
                }
                let want = (total - written).min(d.len() as usize);
                let chunk: Vec<u8> = if written < 24 {
                    let hdr_take = want.min(24 - written);
                    let mut buf = vec![0u8; want];
                    buf[..hdr_take].copy_from_slice(&resp_hdr[written..written + hdr_take]);
                    if hdr_take < want {
                        buf[hdr_take..].copy_from_slice(&extra[0..want - hdr_take]);
                    }
                    buf
                } else {
                    extra[written - 24..written - 24 + want].to_vec()
                };
                mem.write_slice(&chunk, d.addr())
                    .map_err(|e| AvmError::Device(format!("gpu 响应写入失败：{e}")))?;
                written += want;
            }
            queue.add_used(mem, head, written as u32).map_err(vq_err)?;
            processed += 1;
        }
        queue.enable_notification(mem).map_err(vq_err)?;
        self.ctrl_queue = Some(queue);
        Ok(processed)
    }

    /// 执行单条控制命令，返回（响应码，附加负载）。
    fn execute_command(
        &mut self,
        mem: &GuestMemoryMmap,
        chain: &virtio_queue::DescriptorChain<&GuestMemoryMmap>,
    ) -> (u32, Vec<u8>) {
        // 收集 readable
        let mut readable: Vec<(u64, u32)> = Vec::new();
        for d in chain.clone().readable() {
            readable.push((d.addr().0, d.len()));
        }
        if readable.is_empty() {
            return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
        }
        let (haddr, hlen) = readable[0];
        if hlen < 24 {
            return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
        }
        let mut hb = [0u8; 24];
        if mem.read_slice(&mut hb, GuestAddress(haddr)).is_err() {
            return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
        }
        let hdr = match CtrlHeader::from_bytes(&hb) {
            Ok(h) => h,
            Err(_) => return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new()),
        };
        // 负载 = readable[1..] 串接（至多 64 字节，足够全部 2D 命令）
        let mut payload = Vec::new();
        for (addr, len) in readable.iter().skip(1).take(4) {
            let mut buf = vec![0u8; *len as usize];
            if mem.read_slice(&mut buf, GuestAddress(*addr)).is_err() {
                return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
            }
            payload.extend_from_slice(&buf);
        }

        match hdr.cmd_type {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => {
                // header + 单显示模式（rect + enabled + flags）
                let mut extra = Vec::with_capacity(24);
                let mode_rect = GpuRect {
                    x: 0,
                    y: 0,
                    width: DISPLAY_WIDTH,
                    height: DISPLAY_HEIGHT,
                };
                extra.extend_from_slice(&mode_rect.to_bytes());
                extra.extend_from_slice(&1u32.to_le_bytes()); // enabled
                extra.extend_from_slice(&0u32.to_le_bytes()); // flags
                (VIRTIO_GPU_RESP_OK_DISPLAY_INFO, extra)
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                if payload.len() < 16 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let format = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let width = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                let height = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
                let res_id =
                    u32::from_le_bytes([payload[12], payload[13], payload[14], payload[15]]);
                if res_id == 0
                    || self.resources.contains_key(&res_id)
                    || format != FORMAT_B8G8R8A8_UNORM
                    || width == 0
                    || height == 0
                {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                self.resources
                    .insert(res_id, GpuResource::new(width, height));
                (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF => {
                if payload.len() < 4 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                match self.resources.remove(&res_id) {
                    Some(_) => {
                        if self.scanout_resource == Some(res_id) {
                            self.scanout_resource = None;
                        }
                        (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
                    }
                    None => (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new()),
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                if payload.len() < 4 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let resource = match self.resources.get_mut(&res_id) {
                    Some(r) => r,
                    None => return (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new()),
                };
                // backing 内存段来自链上后续 writable?（不，mem entries 由驱动放在
                // ATTACH_BACKING 命令后的额外 readable 描述符）
                // 此处 M4a 简化：登记链上 payload 之后的段不可行，改为空 backing
                // ——测试用 TRANSFER 前必须先 ATTACH 并由驱动提供 mem entries。
                // M4a 支持在 payload[16..] 内嵌 mem entries（addr u64 + len u32 + pad）。
                let mut entries = Vec::new();
                let mut off = 16usize; // 4+4+8 头部
                while off + 16 <= payload.len() {
                    let addr = u64::from_le_bytes([
                        payload[off],
                        payload[off + 1],
                        payload[off + 2],
                        payload[off + 3],
                        payload[off + 4],
                        payload[off + 5],
                        payload[off + 6],
                        payload[off + 7],
                    ]);
                    let len = u32::from_le_bytes([
                        payload[off + 8],
                        payload[off + 9],
                        payload[off + 10],
                        payload[off + 11],
                    ]);
                    entries.push((addr, len));
                    off += 16;
                }
                resource.backing = Some(entries);
                (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => {
                if payload.len() < 24 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let rect = GpuRect::from_bytes(&payload[..16]);
                let offset =
                    u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
                let res_id =
                    u32::from_le_bytes([payload[20], payload[21], payload[22], payload[23]]);
                match self.transfer_to_host(mem, res_id, rect, offset) {
                    Ok(()) => (VIRTIO_GPU_RESP_OK_NODATA, Vec::new()),
                    Err(_) => (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new()),
                }
            }
            VIRTIO_GPU_CMD_SET_SCANOUT => {
                if payload.len() < 8 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let scanout_id =
                    u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let res_id = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                if scanout_id != 0 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                if res_id != 0 && !self.resources.contains_key(&res_id) {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                }
                self.scanout_resource = if res_id == 0 { None } else { Some(res_id) };
                (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
            }
            VIRTIO_GPU_CMD_RESOURCE_FLUSH => {
                if payload.len() < 20 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let rect = GpuRect::from_bytes(&payload[..16]);
                let res_id =
                    u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
                match self.flush(res_id, rect) {
                    Ok(()) => (VIRTIO_GPU_RESP_OK_NODATA, Vec::new()),
                    Err(_) => (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new()),
                }
            }
            VIRTIO_GPU_CMD_GET_CAPSET_INFO => {
                // 负载：capset_index u32
                if payload.len() < 4 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let idx = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let Some(b) = self.backend_3d.as_mut() else {
                    return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                };
                match b.capsets().get(idx as usize) {
                    Some(&(id, ver, size)) => {
                        let mut extra = Vec::with_capacity(12);
                        extra.extend_from_slice(&id.to_le_bytes());
                        extra.extend_from_slice(&ver.to_le_bytes());
                        extra.extend_from_slice(&size.to_le_bytes());
                        (VIRTIO_GPU_RESP_OK_CAPSET_INFO, extra)
                    }
                    None => (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new()),
                }
            }
            VIRTIO_GPU_CMD_GET_CAPSET => {
                // 负载：capset_id u32 + capset_version u32
                if payload.len() < 8 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let ver = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                let Some(b) = self.backend_3d.as_mut() else {
                    return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                };
                match b.capset_data(id, ver) {
                    Some(data) => (VIRTIO_GPU_RESP_OK_CAPSET, data),
                    None => (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new()),
                }
            }
            VIRTIO_GPU_CMD_CTX_CREATE => {
                // ctx_id 在 ctrl_hdr；负载：nlen u32 + context_init u32 + debug_name[64]
                if hdr.ctx_id == 0 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                if self.contexts.contains_key(&hdr.ctx_id) {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID, Vec::new());
                }
                // 负载：nlen u32 + context_init u32 + debug_name[64]
                let context_init = if payload.len() >= 8 {
                    u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]])
                } else {
                    0
                };
                if let Some(b) = self.backend_3d.as_mut() {
                    if b.ctx_create(hdr.ctx_id, context_init).is_err() {
                        return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                    }
                }
                self.contexts
                    .insert(hdr.ctx_id, std::collections::HashSet::new());
                (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
            }
            VIRTIO_GPU_CMD_CTX_DESTROY => {
                if hdr.ctx_id == 0 || !self.contexts.remove(&hdr.ctx_id).is_some() {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID, Vec::new());
                }
                if let Some(b) = self.backend_3d.as_mut() {
                    if b.ctx_destroy(hdr.ctx_id).is_err() {
                        return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                    }
                }
                (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
            }
            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE | VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE => {
                // 负载：resource_id u32
                if payload.len() < 4 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let Some(ctx) = self.contexts.get_mut(&hdr.ctx_id) else {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID, Vec::new());
                };
                if !self.resources.contains_key(&res_id) {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                }
                if hdr.cmd_type == VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE {
                    ctx.insert(res_id);
                    if let Some(b) = self.backend_3d.as_mut() {
                        if b.ctx_attach(hdr.ctx_id, res_id).is_err() {
                            return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                        }
                    }
                } else {
                    if !ctx.remove(&res_id) {
                        return (VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID, Vec::new());
                    }
                    if let Some(b) = self.backend_3d.as_mut() {
                        if b.ctx_detach(hdr.ctx_id, res_id).is_err() {
                            return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                        }
                    }
                }
                (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_3D => {
                // 负载：resource_id/target/format/bind/width/height/depth/array_size/
                //        last_level/nr_samples/flags（11×u32）
                if payload.len() < 44 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let format = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
                // uapi: resource_id(0) target(4) format(8) bind(12) width(16) height(20) ...
                let width =
                    u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
                let height =
                    u32::from_le_bytes([payload[20], payload[21], payload[22], payload[23]]);
                if res_id == 0 || self.resources.contains_key(&res_id) || width == 0 || height == 0
                {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let Some(b) = self.backend_3d.as_mut() else {
                    return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                };
                if b.create_3d_resource(res_id, format, width, height).is_err() {
                    return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                }
                self.resources
                    .insert(res_id, GpuResource::new_3d(width, height));
                (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D => {
                // 负载：box(16B) + offset u32 + resource_id u32
                if payload.len() < 24 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let rect = GpuRect::from_bytes(&payload[..16]);
                let offset =
                    u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
                let res_id =
                    u32::from_le_bytes([payload[20], payload[21], payload[22], payload[23]]);
                let Some(b) = self.backend_3d.as_mut() else {
                    return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                };
                match b.transfer_to_host_3d(res_id, rect.x, rect.y, rect.width, rect.height, offset)
                {
                    Ok(()) => (VIRTIO_GPU_RESP_OK_NODATA, Vec::new()),
                    Err(_) => (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new()),
                }
            }
            VIRTIO_GPU_CMD_SUBMIT_3D => {
                // 负载：size u32 + padding u32 + 命令流（size 字节）
                if payload.len() < 8 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let size = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                if payload.len() < 8 + size as usize {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                if hdr.ctx_id == 0 || !self.contexts.contains_key(&hdr.ctx_id) {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID, Vec::new());
                }
                let Some(b) = self.backend_3d.as_mut() else {
                    return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                };
                match b.submit_3d(hdr.ctx_id, &payload[8..8 + size as usize]) {
                    Ok(()) => (VIRTIO_GPU_RESP_OK_NODATA, Vec::new()),
                    Err(_) => (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new()),
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB => {
                // 负载：resource_id u32 + blob_mem u32 + blob_flags u32 + size u64 + blob_id u64
                if payload.len() < 28 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let blob_mem = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                let blob_flags =
                    u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
                let size = u64::from_le_bytes([
                    payload[12],
                    payload[13],
                    payload[14],
                    payload[15],
                    payload[16],
                    payload[17],
                    payload[18],
                    payload[19],
                ]);
                if res_id == 0 || self.resources.contains_key(&res_id) || size == 0 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                // blob_mem：1=guest 2=host3d 3=host3d_guest（uapi virgl_blobs_for_testing 之外的合法值）
                if !(1..=3).contains(&blob_mem) {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let Some(b) = self.backend_3d.as_mut() else {
                    return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                };
                if b.create_blob(res_id, size, blob_mem, blob_flags).is_err() {
                    return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                }
                self.resources.insert(res_id, GpuResource::new_3d(0, 0));
                (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
            }
            VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB | VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB => {
                // 负载：resource_id u32；MAP_BLOB 响应负载：map_info u32 + pad u32
                if payload.len() < 4 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let res_id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let Some(resource) = self.resources.get_mut(&res_id) else {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                };
                if !resource.is_3d {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                if hdr.cmd_type == VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB {
                    let Some(b) = self.backend_3d.as_mut() else {
                        return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                    };
                    match b.map_info(res_id) {
                        Ok(info) => {
                            let mut out = info.to_le_bytes().to_vec();
                            out.extend_from_slice(&[0u8; 4]);
                            (VIRTIO_GPU_RESP_OK_MAP_INFO, out)
                        }
                        Err(_) => (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new()),
                    }
                } else {
                    (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
                }
            }
            VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D => {
                // 负载：rect(16) + offset u32 + resource_id u32；host → guest backing 数据回填
                if payload.len() < 24 {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                let rect = GpuRect::from_bytes(&payload[..16]);
                let offset =
                    u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
                let res_id =
                    u32::from_le_bytes([payload[20], payload[21], payload[22], payload[23]]);
                let len = u64::from(rect.width) * u64::from(rect.height) * 4;
                let Some(resource) = self.resources.get_mut(&res_id) else {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                };
                let Some(backing) = resource.backing.as_ref() else {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, Vec::new());
                };
                let Some(b) = self.backend_3d.as_mut() else {
                    return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                };
                let Ok(data) = b.read_resource(res_id, offset, len.min(u64::from(u32::MAX)) as u32)
                else {
                    return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                };
                // 线性写入 backing 段（与 2D 传输同布局约定）
                let mut done = 0usize;
                for &(addr, seg_len) in backing {
                    let n = (data.len() - done).min(seg_len as usize);
                    if n == 0 {
                        break;
                    }
                    if mem
                        .write(&data[done..done + n], GuestAddress(addr))
                        .is_err()
                    {
                        return (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new());
                    }
                    done += n;
                }
                if done < data.len() {
                    return (VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, Vec::new());
                }
                (VIRTIO_GPU_RESP_OK_NODATA, Vec::new())
            }
            _ => (VIRTIO_GPU_RESP_ERR_UNSPEC, Vec::new()),
        }
    }

    /// guest backing → host 镜像（矩形区域，RGBA 行拷贝）。
    fn transfer_to_host(
        &mut self,
        mem: &GuestMemoryMmap,
        res_id: u32,
        rect: GpuRect,
        offset: u32,
    ) -> AvmResult<()> {
        let resource = self
            .resources
            .get_mut(&res_id)
            .ok_or_else(|| AvmError::Device(format!("资源 {res_id} 不存在")))?;
        let backing = resource
            .backing
            .as_ref()
            .ok_or_else(|| AvmError::Device(format!("资源 {res_id} 无 backing")))?;
        if rect.x + rect.width > resource.width || rect.y + rect.height > resource.height {
            return Err(AvmError::Device("transfer 矩形越界".into()));
        }
        let stride = resource.width as usize * PIXEL_SIZE;
        let mut src = offset as usize; // backing 内偏移（线性布局）
        for row in rect.y..rect.y + rect.height {
            let dst = row as usize * stride + rect.x as usize * PIXEL_SIZE;
            let row_bytes = rect.width as usize * PIXEL_SIZE;
            let mut got = 0usize;
            let mut row_buf = vec![0u8; row_bytes];
            while got < row_bytes {
                // 从 backing 段读取剩余部分
                let mut seg_iter = backing.iter().copied();
                let mut advanced = 0usize;
                let need = row_bytes - got;
                let mut filled = false;
                for (addr, len) in seg_iter.by_ref() {
                    let seg_start = advanced;
                    let seg_end = seg_start + len as usize;
                    advanced = seg_end;
                    if seg_end <= src {
                        continue;
                    }
                    let in_off = src.saturating_sub(seg_start);
                    if in_off >= len as usize {
                        continue;
                    }
                    let take = need.min(len as usize - in_off);
                    mem.read_slice(
                        &mut row_buf[got..got + take],
                        GuestAddress(addr + in_off as u64),
                    )
                    .map_err(|e| AvmError::Device(format!("backing 读取失败：{e}")))?;
                    got += take;
                    src += take;
                    filled = true;
                    break;
                }
                let _ = filled;
                if got >= row_bytes {
                    break;
                }
                if advanced == 0 {
                    return Err(AvmError::Device("backing 数据不足".into()));
                }
            }
            resource.image[dst..dst + row_bytes].copy_from_slice(&row_buf);
        }
        Ok(())
    }

    /// host 镜像 → scanout 帧缓冲（矩形 blit）。
    fn flush(&mut self, res_id: u32, rect: GpuRect) -> AvmResult<()> {
        if self.scanout_resource != Some(res_id) {
            return Err(AvmError::Device(format!("资源 {res_id} 未绑定 scanout")));
        }
        let resource = self
            .resources
            .get(&res_id)
            .ok_or_else(|| AvmError::Device(format!("资源 {res_id} 不存在")))?;
        let src_w = resource.width as usize;
        let src_h = resource.height as usize;
        // W9.4：3D 资源 flush 时先从后端拉取最新像素（线性 RGBA，w×h×4）
        if resource.is_3d && src_w > 0 && src_h > 0 {
            let len = src_w * src_h * PIXEL_SIZE;
            let Some(b) = self.backend_3d.as_mut() else {
                return Err(AvmError::Device("3D 资源 flush 需要后端".into()));
            };
            let data = b.read_resource(res_id, 0, len as u32)?;
            let resource = self
                .resources
                .get_mut(&res_id)
                .ok_or_else(|| AvmError::Device(format!("资源 {res_id} 不存在")))?;
            if data.len() >= len {
                resource.image.copy_from_slice(&data[..len]);
            }
        }
        let resource = self
            .resources
            .get(&res_id)
            .ok_or_else(|| AvmError::Device(format!("资源 {res_id} 不存在")))?;
        // 矩形与显示区求交
        let x0 = rect.x.min(DISPLAY_WIDTH);
        let y0 = rect.y.min(DISPLAY_HEIGHT);
        let x1 = (rect.x + rect.width).min(DISPLAY_WIDTH);
        let y1 = (rect.y + rect.height).min(DISPLAY_HEIGHT);
        if x1 <= x0 || y1 <= y0 {
            return Ok(()); // 空矩形：无事发生
        }
        let dst_stride = DISPLAY_WIDTH as usize * PIXEL_SIZE;
        let src_stride = src_w * PIXEL_SIZE;
        for row in y0..y1 {
            let sy = (row - rect.y) as usize;
            if sy >= src_h {
                break;
            }
            let sx = (x0 - rect.x) as usize;
            let w = (x1 - x0) as usize;
            let src = sy * src_stride + sx * PIXEL_SIZE;
            let dst = row as usize * dst_stride + x0 as usize * PIXEL_SIZE;
            self.framebuffer[dst..dst + w * PIXEL_SIZE]
                .copy_from_slice(&resource.image[src..src + w * PIXEL_SIZE]);
        }
        if let Some(sink) = self.sink.as_mut() {
            sink.present(DISPLAY_WIDTH, DISPLAY_HEIGHT, &self.framebuffer)?;
        }
        Ok(())
    }
}

/// 从 guest 内存按固定地址布置一条队列。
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const MEM_SIZE: usize = 0x40000;

    fn make_mem() -> Arc<GuestMemoryMmap> {
        Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEM_SIZE)]).unwrap())
    }

    /// 在 guest 内存为控制队列写 desc 表 + avail ring，加入一条链。
    /// descs: (addr, len, writable)，自动串 NEXT。
    fn enqueue_chain(mem: &GuestMemoryMmap, descs: &[(u64, u32, bool)]) {
        let n = descs.len() as u16;
        for (i, (addr, len, writable)) in descs.iter().enumerate() {
            let mut d = [0u8; 16];
            d[0..8].copy_from_slice(&addr.to_le_bytes());
            d[8..12].copy_from_slice(&len.to_le_bytes());
            let mut flags: u16 = 0;
            if *writable {
                flags |= 2;
            }
            if (i as u16) + 1 < n {
                flags |= 1;
                d[14..16].copy_from_slice(&(i as u16 + 1).to_le_bytes());
            }
            d[12..14].copy_from_slice(&flags.to_le_bytes());
            mem.write_slice(&d, GuestAddress(CTRL_DESC_TABLE_ADDR + i as u64 * 16))
                .unwrap();
        }
        let avail_idx_addr = CTRL_AVAIL_RING_ADDR + 2;
        let cur: u16 = mem.read_obj(GuestAddress(avail_idx_addr)).unwrap_or(0);
        mem.write_obj(
            0u16,
            GuestAddress(CTRL_AVAIL_RING_ADDR + 4 + 2 * cur as u64),
        )
        .unwrap();
        mem.write_obj(cur.wrapping_add(1), GuestAddress(avail_idx_addr))
            .unwrap();
    }

    /// 构造一条命令链：hdr_addr 命令头 + payload_addr 负载 + resp_addr 响应缓冲。
    fn command(
        mem: &GuestMemoryMmap,
        cmd: u32,
        payload: &[u8],
        payload_addr: u64,
        resp_addr: u64,
        resp_len: u32,
    ) {
        mem.write_slice(&payload, GuestAddress(payload_addr))
            .unwrap();
        let mut hb = [0u8; 24];
        hb[0..4].copy_from_slice(&cmd.to_le_bytes());
        mem.write_slice(&hb, GuestAddress(0x20000)).unwrap();
        enqueue_chain(
            mem,
            &[
                (0x20000, 24, false),
                (payload_addr, payload.len() as u32, false),
                (resp_addr, resp_len, true),
            ],
        );
    }

    fn read_resp(mem: &GuestMemoryMmap, resp_addr: u64) -> u32 {
        let mut b = [0u8; 4];
        mem.read_slice(&mut b, GuestAddress(resp_addr)).unwrap();
        u32::from_le_bytes(b)
    }

    const PAYLOAD: u64 = 0x21000;
    const RESP: u64 = 0x22000;

    #[test]
    fn display_info_reports_fixed_mode() {
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO,
            &[0u8; 4],
            PAYLOAD,
            RESP,
            64,
        );
        assert_eq!(dev.process_ctrl_queue(mem.as_ref()).unwrap(), 1);
        assert_eq!(
            read_resp(mem.as_ref(), RESP),
            VIRTIO_GPU_RESP_OK_DISPLAY_INFO
        );
        // 负载区：rect 800x600 + enabled=1
        let mut extra = [0u8; 24];
        mem.read_slice(&mut extra, GuestAddress(RESP + 24)).unwrap();
        let rect = GpuRect::from_bytes(&extra[..16]);
        assert_eq!(rect.width, DISPLAY_WIDTH);
        assert_eq!(rect.height, DISPLAY_HEIGHT);
        assert_eq!(u32::from_le_bytes(extra[16..20].try_into().unwrap()), 1);
    }

    #[test]
    fn create_unref_resource_lifecycle() {
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();
        // create
        let mut p = [0u8; 16];
        p[0..4].copy_from_slice(&FORMAT_B8G8R8A8_UNORM.to_le_bytes());
        p[4..8].copy_from_slice(&64u32.to_le_bytes());
        p[8..12].copy_from_slice(&64u32.to_le_bytes());
        p[12..16].copy_from_slice(&1u32.to_le_bytes());
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
        // 重复 id 拒绝
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP),
            VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER
        );
        // unref
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_UNREF,
            &p[12..16],
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
    }

    /// 全链路：create → attach backing → transfer → set scanout → flush → 截图比对。
    #[test]
    fn full_pipeline_scanout_snapshot() {
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();

        // backing：guest 内存 0x24000 起，4 行 × 64 像素
        let backing_addr: u64 = 0x24000;
        let res_w = 64u32;
        let res_h = 4u32;
        // 图案：第 r 行 = (0x40+r) 的 B8G8R8A8
        for r in 0..res_h {
            let row = vec![(0x40 + r) as u8; res_w as usize * PIXEL_SIZE];
            mem.write_slice(
                &row,
                GuestAddress(backing_addr + r as u64 * res_w as u64 * PIXEL_SIZE as u64),
            )
            .unwrap();
        }

        // 1. create
        let mut p = [0u8; 16];
        p[0..4].copy_from_slice(&FORMAT_B8G8R8A8_UNORM.to_le_bytes());
        p[4..8].copy_from_slice(&res_w.to_le_bytes());
        p[8..12].copy_from_slice(&res_h.to_le_bytes());
        p[12..16].copy_from_slice(&7u32.to_le_bytes());
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);

        // 2. attach backing（payload: res_id + nr_entries + pad + mem entry）
        let mut p = [0u8; 32];
        p[0..4].copy_from_slice(&7u32.to_le_bytes());
        p[4..8].copy_from_slice(&1u32.to_le_bytes());
        p[16..24].copy_from_slice(&backing_addr.to_le_bytes());
        p[24..28].copy_from_slice(&(res_w * res_h * PIXEL_SIZE as u32).to_le_bytes());
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);

        // 3. transfer to host 2D（全图）
        let mut p = [0u8; 24];
        let rect = GpuRect {
            x: 0,
            y: 0,
            width: res_w,
            height: res_h,
        };
        p[..16].copy_from_slice(&rect.to_bytes());
        p[20..24].copy_from_slice(&7u32.to_le_bytes());
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);

        // 4. set scanout
        let mut p = [0u8; 8];
        p[4..8].copy_from_slice(&7u32.to_le_bytes());
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_SET_SCANOUT,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(dev.scanout_resource(), Some(7));

        // 5. flush（放到显示 (16, 8)）
        let mut p = [0u8; 20];
        let dst_rect = GpuRect {
            x: 16,
            y: 8,
            width: res_w,
            height: res_h,
        };
        p[..16].copy_from_slice(&dst_rect.to_bytes());
        p[16..20].copy_from_slice(&7u32.to_le_bytes());
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_FLUSH,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);

        // 6. 截图比对：显示 (16,8) 处第 0 行应为 0x40
        let fb = dev.framebuffer();
        let stride = DISPLAY_WIDTH as usize * PIXEL_SIZE;
        let off = 8 * stride + 16 * PIXEL_SIZE;
        assert_eq!(&fb[off..off + PIXEL_SIZE], &[0x40, 0x40, 0x40, 0x40]);
        let off_r2 = 10 * stride + 20 * PIXEL_SIZE; // 第 2 行（0x42）
        assert_eq!(&fb[off_r2..off_r2 + PIXEL_SIZE], &[0x42, 0x42, 0x42, 0x42]);
        // 未写入区域保持 0
        assert_eq!(&fb[0..PIXEL_SIZE], &[0, 0, 0, 0]);
    }

    #[test]
    fn flush_presents_to_bmp_sink() {
        use crate::display::BmpSink;
        let mut dev = VirtioGpu::new();
        let path = std::env::temp_dir().join("avm-gpu-scanout.bmp");
        dev.set_sink(Box::new(BmpSink::new(&path)));
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();
        // 最小链路：create → flush（未绑定 scanout 应报错，不落盘）
        let mut p = [0u8; 20];
        p[16..20].copy_from_slice(&9u32.to_le_bytes());
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_FLUSH,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP),
            VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID
        );
        assert!(!path.exists());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn flush_unbound_resource_rejected() {
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();
        let mut p = [0u8; 20];
        p[16..20].copy_from_slice(&9u32.to_le_bytes());
        command(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_FLUSH,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP),
            VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID
        );
    }

    #[test]
    fn unknown_command_reports_unspec() {
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();
        command(mem.as_ref(), 0x7FFF, &[0u8; 4], PAYLOAD, RESP, 32);
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_ERR_UNSPEC);
    }

    #[test]
    fn process_requires_setup() {
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        assert!(dev.process_ctrl_queue(mem.as_ref()).is_err());
    }

    // ---- W9.1：3D 扩展 ----

    /// 记录调用轨迹的 mock 后端。
    struct Mock3D {
        created: std::sync::Arc<std::sync::Mutex<Vec<(u32, u32, u32, u32)>>>,
        submitted: std::sync::Arc<std::sync::Mutex<Vec<(u32, Vec<u8>)>>>,
        blobs: std::sync::Arc<std::sync::Mutex<Vec<(u32, u64, u32, u32)>>>,
        reads: std::sync::Arc<std::sync::Mutex<Vec<(u32, u32, u32)>>>,
        pixels: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl Mock3D {
        fn new() -> Self {
            Self {
                created: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                submitted: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                blobs: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                reads: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                pixels: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
    }

    impl Gpu3DBackend for Mock3D {
        fn capsets(&self) -> Vec<(u32, u32, u32)> {
            vec![(VIRTIO_GPU_CAPSET_GFXSTREAM, 1, 128)]
        }
        fn capset_data(&mut self, capset_id: u32, version: u32) -> Option<Vec<u8>> {
            if capset_id == VIRTIO_GPU_CAPSET_GFXSTREAM && version == 1 {
                Some(vec![0xABu8; 8])
            } else {
                None
            }
        }
        fn create_3d_resource(
            &mut self,
            res_id: u32,
            format: u32,
            width: u32,
            height: u32,
        ) -> AvmResult<()> {
            self.created
                .lock()
                .unwrap()
                .push((res_id, format, width, height));
            Ok(())
        }
        fn transfer_to_host_3d(
            &mut self,
            _res_id: u32,
            _x: u32,
            _y: u32,
            _width: u32,
            _height: u32,
            _offset: u32,
        ) -> AvmResult<()> {
            Ok(())
        }
        fn submit_3d(&mut self, ctx_id: u32, cmd: &[u8]) -> AvmResult<()> {
            self.submitted.lock().unwrap().push((ctx_id, cmd.to_vec()));
            Ok(())
        }
        fn create_blob(
            &mut self,
            res_id: u32,
            size: u64,
            blob_mem: u32,
            blob_flags: u32,
        ) -> AvmResult<()> {
            self.blobs
                .lock()
                .unwrap()
                .push((res_id, size, blob_mem, blob_flags));
            Ok(())
        }
        fn read_resource(&mut self, res_id: u32, offset: u32, len: u32) -> AvmResult<Vec<u8>> {
            // 可识别的回读模式：有 pixels 用 pixels，否则 offset 作为填充字节
            self.reads.lock().unwrap().push((res_id, offset, len));
            let px = self.pixels.lock().unwrap();
            if !px.is_empty() {
                let mut out = px.clone();
                out.resize(len as usize, 0);
                return Ok(out);
            }
            Ok(vec![offset as u8; len as usize])
        }
        fn map_info(&mut self, res_id: u32) -> AvmResult<u32> {
            Ok(u32::from(res_id) | 0x1)
        }
    }

    /// 带 ctx_id 的命令链构造。
    fn command_ctx(
        mem: &GuestMemoryMmap,
        cmd: u32,
        ctx_id: u32,
        payload: &[u8],
        payload_addr: u64,
        resp_addr: u64,
        resp_len: u32,
    ) {
        mem.write_slice(payload, GuestAddress(payload_addr))
            .unwrap();
        let mut hb = [0u8; 24];
        hb[0..4].copy_from_slice(&cmd.to_le_bytes());
        hb[16..20].copy_from_slice(&ctx_id.to_le_bytes());
        mem.write_slice(&hb, GuestAddress(0x20000)).unwrap();
        enqueue_chain(
            mem,
            &[
                (0x20000, 24, false),
                (payload_addr, payload.len() as u32, false),
                (resp_addr, resp_len, true),
            ],
        );
    }

    #[test]
    fn transfer_2d_uses_uapi_0x0105() {
        // 0x0109 在真实 uapi 里是 GET_CAPSET；2D 传输必须走 0x0105
        assert_eq!(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D, 0x0105);
    }

    #[test]
    fn capset_negotiation_with_backend() {
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();
        dev.set_backend_3d(Box::new(Mock3D::new()));

        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_GET_CAPSET_INFO,
            0,
            &0u32.to_le_bytes(),
            PAYLOAD,
            RESP,
            64,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP),
            VIRTIO_GPU_RESP_OK_CAPSET_INFO
        );
        let mut b = [0u8; 12];
        mem.read_slice(&mut b, GuestAddress(RESP + 24)).unwrap();
        assert_eq!(
            u32::from_le_bytes(b[0..4].try_into().unwrap()),
            VIRTIO_GPU_CAPSET_GFXSTREAM
        );
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(b[8..12].try_into().unwrap()), 128);

        let mut req = Vec::new();
        req.extend_from_slice(&VIRTIO_GPU_CAPSET_GFXSTREAM.to_le_bytes());
        req.extend_from_slice(&1u32.to_le_bytes());
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_GET_CAPSET,
            0,
            &req,
            PAYLOAD,
            RESP + 0x800,
            64,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP + 0x800),
            VIRTIO_GPU_RESP_OK_CAPSET
        );
        let mut d = [0u8; 8];
        mem.read_slice(&mut d, GuestAddress(RESP + 0x800 + 24))
            .unwrap();
        assert!(d.iter().all(|&x| x == 0xAB));
    }

    #[test]
    fn capset_requires_backend() {
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_GET_CAPSET_INFO,
            0,
            &0u32.to_le_bytes(),
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_ERR_UNSPEC);
    }

    #[test]
    fn ctx_lifecycle_validation() {
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();

        // 未创建 ctx 就 attach → INVALID_CONTEXT_ID
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE,
            5,
            &1u32.to_le_bytes(),
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP),
            VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID
        );

        // attach 不存在的资源 → INVALID_RESOURCE_ID
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_CTX_CREATE,
            5,
            &[0u8; 8],
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE,
            5,
            &99u32.to_le_bytes(),
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP),
            VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID
        );

        // 创建 2D 资源 → attach → detach → destroy 全链
        let create = vec![
            FORMAT_B8G8R8A8_UNORM.to_le_bytes(),
            16u32.to_le_bytes(),
            16u32.to_le_bytes(),
            1u32.to_le_bytes(),
        ]
        .concat();
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D,
            0,
            &create,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
        let _ = create;
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE,
            5,
            &1u32.to_le_bytes(),
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE,
            5,
            &1u32.to_le_bytes(),
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_CTX_DESTROY,
            5,
            &[],
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
        // destroy 后再 attach → INVALID_CONTEXT_ID
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE,
            5,
            &1u32.to_le_bytes(),
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP),
            VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID
        );
    }

    #[test]
    fn flush_3d_resource_pulls_pixels_from_backend() {
        let mock = Mock3D::new();
        // 后端像素模式：0xC8 填满（16×8×4 = 512 字节）
        *mock.pixels.lock().unwrap() = vec![0xC8u8; 16 * 8 * 4];
        let reads = mock.reads.clone();
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();
        dev.set_backend_3d(Box::new(mock));

        // CREATE_3D res=3，64×32（大于 flush 矩形，验证矩形拉取路径）
        let mut p = Vec::new();
        for v in [3u32, 1, FORMAT_B8G8R8A8_UNORM, 0, 16, 8, 1, 1, 1, 1, 0] {
            p.extend_from_slice(&v.to_le_bytes());
        }
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_CREATE_3D,
            0,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();

        // SET_SCANOUT(0, 3)
        let mut sp = Vec::new();
        sp.extend_from_slice(&0u32.to_le_bytes());
        sp.extend_from_slice(&3u32.to_le_bytes());
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_SET_SCANOUT,
            0,
            &sp,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);

        // RESOURCE_FLUSH rect 16×8 → 应先从后端拉取 16×8×4 字节
        let mut fp = Vec::new();
        fp.extend_from_slice(&0u32.to_le_bytes());
        fp.extend_from_slice(&0u32.to_le_bytes());
        fp.extend_from_slice(&16u32.to_le_bytes());
        fp.extend_from_slice(&8u32.to_le_bytes());
        fp.extend_from_slice(&3u32.to_le_bytes());
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_FLUSH,
            0,
            &fp,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(reads.lock().unwrap().as_slice(), &[(3u32, 0u32, 512u32)]);
        // framebuffer 前 8 行前 16 像素全是 0xC8
        let stride = 800usize * 4;
        for row in 0..8usize {
            let line = &dev.framebuffer()[row * stride..row * stride + 16 * 4];
            assert!(
                line.iter().all(|&x| x == 0xC8),
                "row {row} 未被 3D flush 填充"
            );
        }
    }

    #[test]
    fn blob_lifecycle_and_readback() {
        let mock = Mock3D::new();
        let blobs = mock.blobs.clone();
        let reads = mock.reads.clone();
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();
        dev.set_backend_3d(Box::new(mock));

        // 1. CREATE_BLOB：res=6, blob_mem=host3d(2), flags=mappable(1), size=64
        let mut p = Vec::new();
        p.extend_from_slice(&6u32.to_le_bytes());
        p.extend_from_slice(&2u32.to_le_bytes());
        p.extend_from_slice(&1u32.to_le_bytes());
        p.extend_from_slice(&64u64.to_le_bytes());
        p.extend_from_slice(&0u64.to_le_bytes());
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB,
            0,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(
            blobs.lock().unwrap().as_slice(),
            &[(6u32, 64u64, 2u32, 1u32)]
        );

        // 2. MAP_BLOB → OK_MAP_INFO，map_info = 6|1 = 7
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB,
            0,
            &6u32.to_le_bytes(),
            PAYLOAD,
            RESP + 0x400,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP + 0x400),
            VIRTIO_GPU_RESP_OK_MAP_INFO
        );
        let mut mi = [0u8; 4];
        mem.read_slice(&mut mi, GuestAddress(RESP + 0x400 + 24))
            .unwrap();
        assert_eq!(u32::from_le_bytes(mi), 7);

        // 3. UNMAP_BLOB → OK_NODATA
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB,
            0,
            &6u32.to_le_bytes(),
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);

        // 4. ATTACH_BACKING（16B 头 + 一个 entry：addr=0x30000 len=64）
        let mut ab = vec![6u32.to_le_bytes().as_slice(), &[0u8; 12]].concat();
        ab.extend_from_slice(&0x30000u64.to_le_bytes());
        ab.extend_from_slice(&64u32.to_le_bytes());
        ab.extend_from_slice(&0u32.to_le_bytes());
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING,
            0,
            &ab,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);

        // 5. TRANSFER_FROM_HOST_3D：rect 16×1（64 字节）offset=0xAB → backing 全填 0xAB
        let mut tf = Vec::new();
        tf.extend_from_slice(&0u32.to_le_bytes());
        tf.extend_from_slice(&0u32.to_le_bytes());
        tf.extend_from_slice(&16u32.to_le_bytes());
        tf.extend_from_slice(&1u32.to_le_bytes());
        tf.extend_from_slice(&0xABu32.to_le_bytes());
        tf.extend_from_slice(&6u32.to_le_bytes());
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D,
            0,
            &tf,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(reads.lock().unwrap().as_slice(), &[(6u32, 0xABu32, 64u32)]);
        let mut got = vec![0u8; 64];
        mem.read_slice(&mut got, GuestAddress(0x30000)).unwrap();
        assert!(got.iter().all(|&x| x == 0xAB));
    }

    #[test]
    fn create_3d_and_submit_forwarded_to_backend() {
        let mock = Mock3D::new();
        let created = mock.created.clone();
        let submitted = mock.submitted.clone();
        let mut dev = VirtioGpu::new();
        let mem = make_mem();
        dev.setup_ctrl_queue(mem.as_ref()).unwrap();
        dev.set_backend_3d(Box::new(mock));

        // CREATE_3D：resource_id=1, format, bind, w=64, h=32（11×u32）
        let mut p = Vec::new();
        for v in [1u32, 1, FORMAT_B8G8R8A8_UNORM, 0, 64, 32, 1, 1, 1, 1, 0] {
            p.extend_from_slice(&v.to_le_bytes());
        }
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_RESOURCE_CREATE_3D,
            0,
            &p,
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(read_resp(mem.as_ref(), RESP), VIRTIO_GPU_RESP_OK_NODATA);

        // 未创建 ctx 提交 → INVALID_CONTEXT_ID
        let mut sub = Vec::new();
        sub.extend_from_slice(&4u32.to_le_bytes());
        sub.extend_from_slice(&0u32.to_le_bytes());
        sub.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_SUBMIT_3D,
            7,
            &sub,
            PAYLOAD,
            RESP + 0x400,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP + 0x400),
            VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID
        );

        // ctx 5 创建 + attach + 提交 → mock 收到命令流
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_CTX_CREATE,
            5,
            &[0u8; 8],
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE,
            5,
            &1u32.to_le_bytes(),
            PAYLOAD,
            RESP,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        command_ctx(
            mem.as_ref(),
            VIRTIO_GPU_CMD_SUBMIT_3D,
            5,
            &sub,
            PAYLOAD,
            RESP + 0x400,
            32,
        );
        dev.process_ctrl_queue(mem.as_ref()).unwrap();
        assert_eq!(
            read_resp(mem.as_ref(), RESP + 0x400),
            VIRTIO_GPU_RESP_OK_NODATA
        );

        // 校验 mock 轨迹
        assert_eq!(created.lock().unwrap().len(), 1);
        assert_eq!(
            created.lock().unwrap()[0],
            (1, FORMAT_B8G8R8A8_UNORM, 64, 32)
        );
        assert_eq!(submitted.lock().unwrap().len(), 1);
        assert_eq!(
            submitted.lock().unwrap()[0],
            (5, vec![0xDE, 0xAD, 0xBE, 0xEF])
        );
    }
}
