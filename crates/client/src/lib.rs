//! avm-client：daemon HTTP 客户端（CLI 与 M7 面板共用）。

use avm_core::{AvmError, AvmResult};
use serde::Deserialize;

/// daemon 客户端（阻塞 HTTP，ureq）。
#[derive(Debug)]
pub struct Client {
    base: String,
    /// ureq agent（Debug 直通）。
    agent: ureq::Agent,
}

/// 实例 DTO（与 avm-api::StoredVm 字段一致）。
#[derive(Debug, Clone, Deserialize)]
pub struct VmDto {
    pub id: String,
    pub vcpus: u32,
    pub memory_mib: u64,
    pub state: String,
}

/// 镜像状态快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageStatus {
    pub name: String,
    pub label: String,
    /// missing / downloading / ready / failed
    pub status: String,
    pub received: u64,
    pub total: u64,
    pub files: Vec<String>,
    pub note: String,
    pub error: String,
}

/// 镜像管理结果（M5e）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApkInstallResult {
    /// APK 包含的 ABI 列表。
    pub abi: Vec<String>,
    /// 纯 ARM 包（需要镜像带 libhoudini）。
    pub houdini: bool,
    /// pm install 输出。
    pub output: String,
}

impl Client {
    pub fn new(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            agent: ureq::AgentBuilder::new().build(),
        }
    }

    fn map_err(e: ureq::Error) -> AvmError {
        AvmError::Ipc(format!("daemon 请求失败：{e}"))
    }

    /// GET /health → status 字符串。
    pub fn health(&self) -> AvmResult<String> {
        let r: serde_json::Value = self
            .agent
            .get(&format!("{}/health", self.base))
            .call()
            .map_err(Self::map_err)?
            .into_json()
            .map_err(|e| AvmError::Ipc(format!("health 响应解析失败：{e}")))?;
        Ok(r["status"].as_str().unwrap_or_default().to_string())
    }

    /// GET /images → 镜像清单与状态。
    pub fn list_images(&self) -> AvmResult<Vec<ImageStatus>> {
        let r: serde_json::Value = self
            .agent
            .get(&format!("{}/images", self.base))
            .call()
            .map_err(Self::map_err)?
            .into_json()
            .map_err(|e| AvmError::Ipc(format!("镜像列表解析失败：{e}")))?;
        let mut out = Vec::new();
        if let Some(arr) = r["images"].as_array() {
            for it in arr {
                let d = &it["detail"];
                out.push(ImageStatus {
                    name: it["name"].as_str().unwrap_or_default().into(),
                    label: it["label"].as_str().unwrap_or_default().into(),
                    status: it["status"].as_str().unwrap_or_default().into(),
                    received: d["received"].as_u64().unwrap_or(0),
                    total: d["total"].as_u64().unwrap_or(0),
                    files: d["files"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_default(),
                    note: d["note"].as_str().unwrap_or_default().into(),
                    error: d["error"].as_str().unwrap_or_default().into(),
                });
            }
        }
        Ok(out)
    }

    /// POST /images/{name}/download → 后台下载。
    pub fn download_image(&self, name: &str) -> AvmResult<()> {
        self.agent
            .post(&format!("{}/images/{name}/download", self.base))
            .call()
            .map_err(|e| match e {
                ureq::Error::Status(code, resp) => {
                    let mut msg = format!("HTTP {code}");
                    if let Ok(t) = resp.into_string() {
                        msg.push_str(&format!("：{t}"));
                    }
                    AvmError::Ipc(msg)
                }
                other => AvmError::Ipc(format!("daemon 请求失败：{other}")),
            })?;
        Ok(())
    }

    /// POST /images/{name}/import：本地导入 ISO。
    pub fn import_image(&self, name: &str, path: &std::path::Path) -> AvmResult<String> {
        let resp = self
            .agent
            .post(&format!("{}/images/{name}/import", self.base))
            .set("content-type", "text/plain")
            .send_string(&path.display().to_string())
            .map_err(Self::map_err)?;
        let r: serde_json::Value = resp
            .into_json()
            .map_err(|e| AvmError::Ipc(format!("导入响应解析失败：{e}")))?;
        Ok(r["note"].as_str().unwrap_or_default().to_string())
    }

    /// POST /apk/install：上传 APK 原始字节，返回 {abi, houdini, output}。
    pub fn install_apk(&self, apk: &[u8]) -> AvmResult<ApkInstallResult> {
        let resp = self
            .agent
            .post(&format!("{}/apk/install", self.base))
            .set("content-type", "application/vnd.android.package-archive")
            .send_bytes(apk)
            .map_err(Self::map_err)?;
        let r: serde_json::Value = resp
            .into_json()
            .map_err(|e| AvmError::Ipc(format!("安装响应解析失败：{e}")))?;
        Ok(ApkInstallResult {
            abi: r["abi"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default(),
            houdini: r["houdini"].as_bool().unwrap_or(false),
            output: r["output"].as_str().unwrap_or_default().to_string(),
        })
    }

    /// GET /vms → 实例列表。
    pub fn list(&self) -> AvmResult<Vec<VmDto>> {
        let r: Vec<VmDto> = self
            .agent
            .get(&format!("{}/vms", self.base))
            .call()
            .map_err(Self::map_err)?
            .into_json()
            .map_err(|e| AvmError::Ipc(format!("list 响应解析失败：{e}")))?;
        Ok(r)
    }

    /// POST /vms → 创建实例。
    pub fn create(&self, id: &str, vcpus: u32, memory_mib: u64) -> AvmResult<VmDto> {
        let body = serde_json::json!({"id": id, "vcpus": vcpus, "memory_mib": memory_mib});
        let r: VmDto = self
            .agent
            .post(&format!("{}/vms", self.base))
            .send_json(body)
            .map_err(Self::map_err)?
            .into_json()
            .map_err(|e| AvmError::Ipc(format!("create 响应解析失败：{e}")))?;
        Ok(r)
    }

    /// GET /vms/:id → 实例详情。
    pub fn get(&self, id: &str) -> AvmResult<Option<VmDto>> {
        match self.agent.get(&format!("{}/vms/{id}", self.base)).call() {
            Ok(resp) => resp
                .into_json()
                .map(Some)
                .map_err(|e| AvmError::Ipc(format!("get 响应解析失败：{e}"))),
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(e) => Err(Self::map_err(e)),
        }
    }

    /// POST /vms/:id/boot。
    pub fn boot(&self, id: &str) -> AvmResult<VmDto> {
        let r: VmDto = self
            .agent
            .post(&format!("{}/vms/{id}/boot", self.base))
            .call()
            .map_err(Self::map_err)?
            .into_json()
            .map_err(|e| AvmError::Ipc(format!("boot 响应解析失败：{e}")))?;
        Ok(r)
    }

    /// POST /vms/:id/stop。
    pub fn stop(&self, id: &str) -> AvmResult<VmDto> {
        let r: VmDto = self
            .agent
            .post(&format!("{}/vms/{id}/stop", self.base))
            .call()
            .map_err(Self::map_err)?
            .into_json()
            .map_err(|e| AvmError::Ipc(format!("stop 响应解析失败：{e}")))?;
        Ok(r)
    }

    /// DELETE /vms/:id。
    pub fn delete(&self, id: &str) -> AvmResult<bool> {
        match self.agent.delete(&format!("{}/vms/{id}", self.base)).call() {
            Ok(_) => Ok(true),
            Err(ureq::Error::Status(404, _)) => Ok(false),
            Err(e) => Err(Self::map_err(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 无 daemon 时的错误路径（不 panic、返回 AvmError）。
    #[test]
    fn unreachable_daemon_maps_error() {
        let c = Client::new("http://127.0.0.1:1");
        assert!(c.health().is_err());
    }
}
