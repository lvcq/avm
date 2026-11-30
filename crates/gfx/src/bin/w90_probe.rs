//! W9.0 预研探针：gfxstream 后端实例化 + capset 查询。
//! 运行环境需 PKG_CONFIG_PATH 指向 libgfxstream_backend.so（编译期）；
//! 运行期该 .so 在 LD_LIBRARY_PATH 或系统路径中。

#[cfg(feature = "gfxstream")]
use rutabaga_gfx::{
    RutabagaBuilder, RutabagaComponentType, RutabagaFenceHandler, RUTABAGA_CAPSET_GFXSTREAM_VULKAN,
};

#[cfg(feature = "gfxstream")]
fn main() {
    // capset_mask：gfxstream-vulkan（bit 3）
    let capset_mask = 1u64 << RUTABAGA_CAPSET_GFXSTREAM_VULKAN;
    let builder =
        RutabagaBuilder::new(capset_mask, rutabaga_gfx::RutabagaFenceHandler::new(|_| {}))
            .set_default_component(RutabagaComponentType::Gfxstream)
            .set_use_egl(true)
            .set_use_gles(true)
            .set_use_surfaceless(true)
            .set_display_width(800)
            .set_display_height(600);

    match builder.build() {
        Ok(rutabaga) => {
            println!("== Rutabaga Gfxstream 实例化成功 ==");
            for i in 0..8u32 {
                match rutabaga.get_capset_info(i) {
                    Ok((id, ver, size)) => println!("capset[{i}] id={id} ver={ver} size={size}"),
                    Err(_) => break,
                }
            }
            match rutabaga.get_capset(RUTABAGA_CAPSET_GFXSTREAM_VULKAN, 0) {
                Ok(data) => println!("gfxstream-vulkan capset 字节数={}", data.len()),
                Err(e) => println!("gfxstream-vulkan capset 查询失败：{e:?}"),
            }
        }
        Err(e) => {
            println!("== Rutabaga Gfxstream 实例化失败：{e:?} ==");
        }
    }
}

#[cfg(not(feature = "gfxstream"))]
fn main() {
    println!("用 --features gfxstream 编译本探针（需 gfxstream_backend 系统库）");
}
