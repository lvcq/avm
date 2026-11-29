# avm 对 vm-memory 0.18.0 的本地补丁

上游问题：`default = ["rawfd"]` 且 io.rs 的 unix 实现未按平台门控，
而 linux-loader / virtio-queue 均继承 default → 任何 Windows 宿主构建失败。

补丁内容：
1. `src/io.rs`：14 处 `cfg(feature = "rawfd")` → `cfg(all(feature = "rawfd", unix))`
2. `src/lib.rs`：移除 rawfd 的 Windows compile_error（门控后 Windows 下 rawfd 为无实现空壳）

副作用：Windows 上 `File/Stdout/TcpStream` 无 `ReadVolatile` 实现。
avm 在 `crates/vmm/src/boot.rs` 用 `KernelFile` 安全包装补齐（读入临时缓冲后
`VolatileSlice::copy_from`，无 unsafe）。

上游修复后删除本目录与 Cargo.toml 的 [patch.crates-io] 段。
