//! avm-daemon：avmd 后台守护（M6）——持有 VmStore 并对外提供 HTTP API。

use std::net::SocketAddr;

use avm_api::VmStore;
use avm_core::AvmResult;
use std::path::Path;
use std::sync::Arc;

pub mod adb;
pub mod apk;
pub mod bridge;
pub mod image;

/// 启动 daemon HTTP 服务（阻塞当前线程；内部自建 tokio runtime）。
pub fn run_daemon(listen: SocketAddr) -> AvmResult<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| avm_core::AvmError::Ipc(format!("tokio runtime 构建失败：{e}")))?;
    rt.block_on(serve(listen))
}

/// 镜像管理路由（挂进 daemon 路由）。
///
/// - `GET  /images`                     → 清单 + 状态快照
/// - `POST /images/{name}/download`     → 后台下载（多源轮询 + 续传）
/// - `POST /images/{name}/import`       → 本地导入（body = 本地路径 JSON/纯文本）
pub fn image_routes() -> axum::Router {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/images", get(list_images))
        .route("/images/{name}/download", post(download_image))
        .route("/images/{name}/import", post(import_image))
}

fn image_store() -> &'static Arc<image::ImageStore> {
    static STORE: std::sync::OnceLock<Arc<image::ImageStore>> = std::sync::OnceLock::new();
    STORE.get_or_init(|| {
        image::ImageStore::new().unwrap_or_else(|e| {
            avm_core::log::warn(&format!("镜像存储初始化失败（将不可用）：{e}"));
            panic!("ImageStore init failed")
        })
    })
}

async fn list_images() -> axum::response::Response {
    use axum::response::IntoResponse;
    let snap: Vec<serde_json::Value> = image_store()
        .snapshot()
        .into_iter()
        .map(|(name, label, st)| {
            let (status, detail) = match st {
                image::ImageState::Missing => ("missing", serde_json::json!({})),
                image::ImageState::Downloading { received, total } => (
                    "downloading",
                    serde_json::json!({ "received": received, "total": total }),
                ),
                image::ImageState::Ready { files, note } => {
                    ("ready", serde_json::json!({ "files": files, "note": note }))
                }
                image::ImageState::Failed(msg) => ("failed", serde_json::json!({ "error": msg })),
            };
            serde_json::json!({ "name": name, "label": label, "status": status, "detail": detail })
        })
        .collect();
    (
        axum::http::StatusCode::OK,
        serde_json::json!({ "images": snap }).to_string(),
    )
        .into_response()
}

async fn download_image(
    axum::extract::Path(name): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    match image_store().start_download(&name) {
        Ok(()) => (
            StatusCode::ACCEPTED,
            serde_json::json!({ "started": true, "name": name }).to_string(),
        )
            .into_response(),
        Err(e) => (StatusCode::CONFLICT, format!("{e}")).into_response(),
    }
}

async fn import_image(
    axum::extract::Path(name): axum::extract::Path<String>,
    body: String,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let src = body.trim().trim_matches('"').to_string();
    let store = Arc::clone(image_store());
    let r = tokio::task::spawn_blocking(move || store.import_local(&name, Path::new(&src)))
        .await
        .map_err(|e| format!("{e}"))
        .and_then(|r| r.map_err(|e| e.to_string()));
    match r {
        Ok(note) => (
            StatusCode::OK,
            serde_json::json!({ "imported": true, "note": note }).to_string(),
        )
            .into_response(),
        Err(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
    }
}

/// APK 安装相关路由（挂进 daemon 路由）。
///
/// `POST /apk/install`：body = APK 原始字节。
/// 返回 JSON：{abi, houdini, output}——abi 为检测出的 ABI 列表；
/// houdini=true 表示纯 ARM 包，需镜像带 libhoudini；
/// output 为 pm install 输出（Success/Failure…）。
pub fn apk_routes() -> axum::Router {
    axum::Router::new().route("/apk/install", axum::routing::post(install_apk_route))
}

async fn install_apk_route(body: axum::body::Bytes) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let ok = |v: serde_json::Value| (StatusCode::OK, v.to_string()).into_response();
    let err = |code: StatusCode, msg: String| (code, msg).into_response();

    let abis = match apk::detect_abi(&body) {
        Ok(a) => a,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("APK 解析失败：{e}")),
    };
    let houdini = apk::needs_houdini(&abis);
    let name = format!("avm-{}.apk", std::process::id());
    let addr = apk::bridge_addr().to_string();
    // 阻塞安装丢进 blocking 线程，避免卡 runtime
    let bytes = body.to_vec();
    let result = tokio::task::spawn_blocking(move || {
        let mut client = adb::AdbClient::connect(&addr)?;
        client.install_apk(&bytes, &name)
    })
    .await
    .map_err(|e| format!("任务异常：{e}"))
    .and_then(|r| r.map_err(|e| e.to_string()));
    match result {
        Ok(output) => ok(serde_json::json!({
            "abi": abis,
            "houdini": houdini,
            "output": output,
        })),
        Err(msg) => err(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "abi": abis, "houdini": houdini, "error": msg }).to_string(),
        ),
    }
}

/// 在当前 tokio runtime 中启动服务（测试/嵌入用）。
pub async fn serve(listen: SocketAddr) -> AvmResult<()> {
    avm_core::log::init_from_env();
    avm_core::log::info(&format!("avmd 启动，监听 {listen}"));
    let store = VmStore::shared();
    let app = avm_api::router(store)
        .merge(apk_routes())
        .merge(image_routes());
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|e| avm_core::AvmError::Ipc(format!("监听 {listen} 失败：{e}")))?;
    axum::serve(listener, app)
        .await
        .map_err(|e| avm_core::AvmError::Ipc(format!("HTTP 服务异常：{e}")))
}

#[cfg(test)]
mod apk_route_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn apk_install_route_end_to_end() {
        // 起假 adbd（复用 adb.rs 测试里的实现，直接内联精简版）
        let store = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let addr = adb::tests::spawn_fake_adbd_for_route(store.clone());
        std::env::set_var("AVM_ADB_ADDR", &addr);

        // 构造含 x86_64 lib 的最小 APK
        let apk = apk::tests::fake_apk(&["lib/x86_64/libgame.so", "classes.dex"]);
        let app = apk_routes();
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/apk/install")
            .header("content-type", "application/vnd.android.package-archive")
            .body(axum::body::Body::from(apk))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["houdini"], serde_json::json!(false));
        assert_eq!(v["output"], serde_json::json!("Success"));
    }
}

#[cfg(test)]
mod image_route_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn image_list_and_import_end_to_end() {
        // 隔离镜像目录 + 复用 image.rs 测试里的 ISO 夹具
        let dir = std::env::temp_dir().join("avm-imgstore-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("AVM_IMAGES_DIR", &dir);

        let app = apk_routes().merge(image_routes());
        use tower::ServiceExt;

        // 1. 列表：初始 missing
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/images")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["images"][0]["name"], "androidx86-8.1-r6");
        assert_eq!(v["images"][0]["status"], "missing");

        // 2. 本地导入合成 ISO
        let iso = image::tests::build_iso(&[
            ("bzImage", vec![1u8; 5000]),
            ("initrd.img", vec![2u8; 300]),
            ("ramdisk.img", vec![3u8; 70000]),
        ]);
        let iso_path = dir.join("synthetic.iso");
        std::fs::write(&iso_path, iso).unwrap();
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/images/androidx86-8.1-r6/import")
                    .header("content-type", "text/plain")
                    .body(axum::body::Body::from(iso_path.display().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["imported"], serde_json::json!(true));

        // 3. 再次列表：ready
        let app2 = apk_routes().merge(image_routes());
        let resp = app2
            .oneshot(
                axum::http::Request::builder()
                    .uri("/images")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["images"][0]["status"], "ready");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn serve_binds_and_health_ok() {
        // 绑定随机空闲端口
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        // 直接测 serve 的绑定路径（用已占用端口应报错）
        let r = serve(addr).await;
        assert!(r.is_err(), "端口被占应绑定失败");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_daemon_serves_requests() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener); // 释放端口给 serve
        let handle = tokio::spawn(async move { serve(addr).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        // 用 client crate 打 health
        let client = avm_client::Client::new(&format!("http://{addr}"));
        let status = client.health().unwrap();
        assert_eq!(status, "ok");
        handle.abort();
    }
}

/// 轻量实例注册表（pool 骨架依赖；与 VmStore 并存，M8 后由 pool 直接持有）。
#[derive(Debug, Default, Clone)]
pub struct InstanceRegistry {
    inner: std::sync::Arc<
        std::sync::Mutex<std::collections::BTreeMap<String, avm_core::InstanceState>>,
    >,
}

impl InstanceRegistry {
    pub fn register(
        &self,
        cfg: &avm_core::InstanceConfig,
        state: avm_core::InstanceState,
    ) -> avm_core::AvmResult<()> {
        let mut map = self
            .inner
            .lock()
            .map_err(|_| avm_core::AvmError::Ipc("registry 锁中毒".into()))?;
        if map.contains_key(&cfg.id) {
            return Err(avm_core::AvmError::Config(format!(
                "实例 {} 已注册",
                cfg.id
            )));
        }
        map.insert(cfg.id.clone(), state);
        Ok(())
    }

    pub fn state(&self, id: &str) -> Option<avm_core::InstanceState> {
        self.inner.lock().ok()?.get(id).copied()
    }

    pub fn list(&self) -> Vec<String> {
        self.inner
            .lock()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn set_state(&self, id: &str, state: avm_core::InstanceState) -> avm_core::AvmResult<()> {
        let mut map = self
            .inner
            .lock()
            .map_err(|_| avm_core::AvmError::Ipc("registry 锁中毒".into()))?;
        match map.get_mut(id) {
            Some(s) => {
                avm_core::log::info(&format!("实例 {id} 状态: {:?} -> {:?}", *s, state));
                *s = state;
                Ok(())
            }
            None => Err(avm_core::AvmError::Config(format!("未知实例 {id}"))),
        }
    }
}
