//! W9.2 3D 后端 crate（W9.0 预研见 docs/W9.0-REPORT.md）。

pub use avm_core::{AvmError, AvmResult};

/// W9.2：rutabaga/gfxstream 接入层，`gfxstream` feature 开启时可用。
#[cfg(feature = "gfxstream")]
pub mod backend;
#[cfg(feature = "gfxstream")]
pub use backend::RutabagaBackend;

/// W9.2：rutabaga API 转出口（需 gfxstream 系统库）。
#[cfg(feature = "gfxstream")]
pub mod prelude {
    pub use rutabaga_gfx::{Rutabaga, RutabagaBuilder};
}

/// 无 gfxstream 系统库时的占位（保持 crate 在所有平台可编译）。
#[cfg(not(feature = "gfxstream"))]
pub mod prelude {
    //! 编译时加 `--features gfxstream` 并配置 gfxstream_backend 系统库后可用。
}
