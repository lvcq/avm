//! W9.2：rutabaga/gfxstream 3D 后端——`Gpu3DBackend` trait 的真实实现。
//!
//! 生命周期：`RutabagaBackend::new(w, h)` 构建一次，随 VirtioGpu 设备同线程使用。

use crate::prelude::*;
use avm_core::{AvmError, AvmResult};
use avm_devices::virtio_gpu::Gpu3DBackend;
use rutabaga_gfx::{
    ResourceCreate3D, Rutabaga, RutabagaBuilder, RutabagaComponentType, RutabagaFenceHandler,
    Transfer3D, RUTABAGA_CAPSET_GFXSTREAM_VULKAN,
};
use std::sync::Mutex;

// SAFETY: RutabagaBackend 只被 virtio-gpu 设备线程独占访问（trait Gpu3DBackend: Send 的
// 契约即"后端整体搬移到设备线程"），内部 Mutex 保证借用互斥；rutabaga 0.1.75 的
// dyn RutabagaComponent 未标 Send，但所有访问都发生在持有它的设备线程内。
unsafe impl Send for RutabagaBackend {}

/// PIPE_TEXTURE_2D（virgl/gfxstream 通用的 2D 纹理目标）。
const PIPE_TEXTURE_2D: u32 = 2;
/// VIRGL_BIND_RENDER_TARGET（可作渲染目标的资源绑定位）。
const BIND_RENDER_TARGET: u32 = 1 << 1;

/// rutabaga 实例包装。
pub struct RutabagaBackend {
    rt: Mutex<Rutabaga>,
    num_capsets: u32,
}

impl RutabagaBackend {
    /// 构建 gfxstream 后端（capset：gfxstream-vulkan）。
    pub fn new(display_width: u32, display_height: u32) -> AvmResult<Self> {
        let capset_mask = 1u64 << RUTABAGA_CAPSET_GFXSTREAM_VULKAN;
        let rt = RutabagaBuilder::new(capset_mask, RutabagaFenceHandler::new(|_| {}))
            .set_default_component(RutabagaComponentType::Gfxstream)
            .set_use_egl(true)
            .set_use_gles(true)
            .set_use_surfaceless(true)
            .set_display_width(display_width)
            .set_display_height(display_height)
            .build()
            .map_err(|e| AvmError::Device(format!("rutabaga build 失败: {e}")))?;
        let num_capsets = rt.get_num_capsets();
        Ok(Self {
            rt: Mutex::new(rt),
            num_capsets,
        })
    }
}

fn transfer_3d(x: u32, y: u32, w: u32, h: u32, offset: u32) -> Transfer3D {
    Transfer3D {
        x,
        y,
        z: 0,
        w,
        h,
        d: 1,
        level: 0,
        stride: 0,
        layer_stride: 0,
        offset: u64::from(offset),
    }
}

fn poison() -> AvmError {
    AvmError::Device("rutabaga mutex poisoned".to_string())
}

impl Gpu3DBackend for RutabagaBackend {
    fn capsets(&self) -> Vec<(u32, u32, u32)> {
        let rt = match self.rt.lock() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        for i in 0..self.num_capsets {
            if let Ok((id, ver, size)) = rt.get_capset_info(i) {
                out.push((id, ver, size));
            }
        }
        out
    }

    fn capset_data(&mut self, capset_id: u32, version: u32) -> Option<Vec<u8>> {
        self.rt.lock().ok()?.get_capset(capset_id, version).ok()
    }

    fn create_3d_resource(
        &mut self,
        res_id: u32,
        format: u32,
        width: u32,
        height: u32,
    ) -> AvmResult<()> {
        self.rt
            .lock()
            .map_err(|_| poison())?
            .resource_create_3d(
                res_id,
                ResourceCreate3D {
                    target: PIPE_TEXTURE_2D,
                    format,
                    bind: BIND_RENDER_TARGET,
                    width,
                    height,
                    depth: 1,
                    array_size: 1,
                    last_level: 0,
                    nr_samples: 0,
                    flags: 0,
                },
            )
            .map_err(|e| AvmError::Device(format!("resource_create_3d({res_id}) 失败: {e}")))
    }

    fn transfer_to_host_3d(
        &mut self,
        res_id: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        offset: u32,
    ) -> AvmResult<()> {
        // ctx_id=0：设备层发起的资源级传输
        self.rt
            .lock()
            .map_err(|_| poison())?
            .transfer_write(0, res_id, transfer_3d(x, y, width, height, offset), None)
            .map_err(|e| AvmError::Device(format!("transfer_to_host_3d({res_id}) 失败: {e}")))
    }

    fn submit_3d(&mut self, ctx_id: u32, cmd: &[u8]) -> AvmResult<()> {
        let mut buf = cmd.to_vec();
        self.rt
            .lock()
            .map_err(|_| poison())?
            .submit_command(ctx_id, &mut buf, &[])
            .map_err(|e| AvmError::Device(format!("submit_3d(ctx {ctx_id}) 失败: {e}")))
    }

    fn ctx_create(&mut self, ctx_id: u32, context_init: u32) -> AvmResult<()> {
        self.rt
            .lock()
            .map_err(|_| poison())?
            .create_context(ctx_id, context_init, Some("avm-gfxstream"))
            .map_err(|e| AvmError::Device(format!("ctx_create({ctx_id}) 失败: {e}")))
    }

    fn ctx_destroy(&mut self, ctx_id: u32) -> AvmResult<()> {
        self.rt
            .lock()
            .map_err(|_| poison())?
            .destroy_context(ctx_id)
            .map_err(|e| AvmError::Device(format!("ctx_destroy({ctx_id}) 失败: {e}")))
    }

    fn ctx_attach(&mut self, ctx_id: u32, res_id: u32) -> AvmResult<()> {
        self.rt
            .lock()
            .map_err(|_| poison())?
            .context_attach_resource(ctx_id, res_id)
            .map_err(|e| AvmError::Device(format!("ctx_attach({ctx_id},{res_id}) 失败: {e}")))
    }

    fn ctx_detach(&mut self, ctx_id: u32, res_id: u32) -> AvmResult<()> {
        self.rt
            .lock()
            .map_err(|_| poison())?
            .context_detach_resource(ctx_id, res_id)
            .map_err(|e| AvmError::Device(format!("ctx_detach({ctx_id},{res_id}) 失败: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真实 gfxstream 运行时：capset 查询（沙箱无 GPU 也能跑，走 llvmpipe）。
    #[test]
    fn gfxstream_backend_capsets() {
        let mut b = RutabagaBackend::new(800, 600).unwrap();
        let caps = b.capsets();
        assert!(!caps.is_empty(), "至少要有一个 capset");
        assert!(
            caps.iter()
                .any(|&(id, _, _)| id == RUTABAGA_CAPSET_GFXSTREAM_VULKAN),
            "必须包含 gfxstream-vulkan capset"
        );
        let &(id, ver, size) = caps.first().unwrap();
        let data = b.capset_data(id, ver).unwrap();
        assert_eq!(data.len(), size as usize);
    }
}
