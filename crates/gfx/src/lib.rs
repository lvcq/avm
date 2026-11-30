//! W9.2 3D 后端 crate（W9.0 预研已完成，见 docs/W9.0-REPORT.md）。

pub use avm_core::{AvmError, AvmResult};

/// W9.2：rutabaga 接入层。`gfxstream` feature 开启时暴露 rutabaga API。
#[cfg(feature = "gfxstream")]
pub mod prelude {
    pub use rutabaga_gfx::{Rutabaga, RutabagaBuilder};
}

/// 无 gfxstream 系统库时的占位（保持 crate 在所有平台可编译）。
#[cfg(not(feature = "gfxstream"))]
pub mod prelude {
    //! 编译时加 `--features gfxstream` 并配置 gfxstream_backend 系统库后可用。
}
