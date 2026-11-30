// W9.0 预研 shim：Arch gfxstream 0.1.2 缺失的扩展 API stub（fence 导出/资源导入/快照恢复）
// 仅用于 capset 查询等基础通路验证；生产部署需版本匹配的 gfxstream 构建
#include <stdint.h>
int stream_renderer_export_fence(uint64_t fence_id, uint32_t length, uint8_t type, void* sync_fence) { (void)fence_id;(void)length;(void)type;(void)sync_fence; return -1; }
int stream_renderer_import_resource(uint8_t* resource_uuid, uint32_t type, uint64_t* resource_id) { (void)resource_uuid;(void)type;(void)resource_id; return -1; }
int stream_renderer_restore(uint64_t seqno, uint32_t size, uint64_t handle) { (void)seqno;(void)size;(void)handle; return -1; }
int stream_renderer_resume(void) { return -1; }
int stream_renderer_suspend(void) { return -1; }
int stream_renderer_snapshot(uint64_t seqno, uint32_t size, uint64_t handle) { (void)seqno;(void)size;(void)handle; return -1; }
