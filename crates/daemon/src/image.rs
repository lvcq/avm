//! M5e：镜像管理器——多源下载 + 断点续传 + SHA256 校验 + 本地导入 + ISO 提取。
//!
//! 版权边界：镜像与 houdini 不随 avm 分发，只提供清单与下载器；
//! 用户数据目录缓存（Windows：%LOCALAPPDATA%\avm\images，其他：~/.avm/images）。

use avm_core::{AvmError, AvmResult};
use std::collections::BTreeMap;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 清单项：一个可获取的系统镜像。
#[derive(Debug, Clone)]
pub struct ImageEntry {
    /// 稳定名称（路由与目录名）。
    pub name: &'static str,
    /// 展示名。
    pub label: &'static str,
    /// 多源 URL（按优先级轮询）。
    pub urls: &'static [&'static str],
    /// SHA256（十六进制小写；None=未实测补录，跳过校验并标注）。
    pub sha256: Option<&'static str>,
    /// 声称字节数（0=未知，不校验长度）。
    pub size_bytes: u64,
    /// 提取到镜像目录的文件（ISO 内文件名，大小写不敏感、忽略 ;1）。
    pub extract: &'static [&'static str],
}

/// 内置清单（当前推荐组合；URL 稳定性待 Stage 3 实测固化）。
pub fn builtin_manifest() -> Vec<ImageEntry> {
    vec![ImageEntry {
        name: "androidx86-8.1-r6",
        label: "Android-x86 8.1-r6 (64-bit ISO)",
        urls: &[
            // 多源轮询：FossHub 需页面交互，直链以 SourceForge /download 形式优先，
            // 官方页兜底；用户可在面板改用「本地导入」绕开全部外网源。
            "https://sourceforge.net/projects/android-x86/files/Release%208.1/android-x86_64-8.1-r6.iso/download",
            "https://www.fosshub.com/Android-x86-old.html",
        ],
        sha256: None, // 待 Stage 3 实测后补录（清单落盘前必须固化）
        size_bytes: 888_100_000, // FossHub 标称 ~888MB，仅作提示
        extract: &["bzImage", "initrd.img", "ramdisk.img"],
    }]
}

/// 镜像状态（面板可见）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageState {
    /// 尚未获取。
    Missing,
    /// 下载中（已收字节数 / 总数；total=0 未知）。
    Downloading { received: u64, total: u64 },
    /// 就绪（bzImage / initrd / ramdisk 路径 + 校验说明）。
    Ready { files: Vec<String>, note: String },
    /// 失败（错误信息）。
    Failed(String),
}

/// 镜像存储：状态表 + 数据目录。
pub struct ImageStore {
    dir: PathBuf,
    entries: Vec<ImageEntry>,
    states: Mutex<BTreeMap<String, ImageState>>,
}

impl ImageStore {
    /// 数据目录：AVM_IMAGES_DIR 覆盖，否则按平台默认。
    pub fn new() -> AvmResult<Arc<Self>> {
        let dir = match std::env::var("AVM_IMAGES_DIR") {
            Ok(p) => PathBuf::from(p),
            Err(_) => dirs_default()?,
        };
        std::fs::create_dir_all(&dir)
            .map_err(|e| AvmError::Ipc(format!("镜像目录创建失败 {dir:?}：{e}")))?;
        let entries = builtin_manifest();
        let mut states = BTreeMap::new();
        // 启动时扫描已就绪镜像（幂等：重启后 Ready 恢复）
        for e in &entries {
            states.insert(e.name.to_string(), scan_ready(&dir, e));
        }
        Ok(Arc::new(Self {
            dir,
            entries,
            states: Mutex::new(states),
        }))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 清单 + 状态快照（JSON 友好）。
    pub fn snapshot(&self) -> Vec<(String, String, ImageState)> {
        self.entries
            .iter()
            .map(|e| {
                let st = self
                    .states
                    .lock()
                    .map(|s| s.get(e.name).cloned())
                    .unwrap_or(Some(ImageState::Missing))
                    .unwrap_or(ImageState::Missing);
                (e.name.to_string(), e.label.to_string(), st)
            })
            .collect()
    }

    fn entry(&self, name: &str) -> AvmResult<&ImageEntry> {
        self.entries
            .iter()
            .find(|e| e.name == name)
            .ok_or_else(|| AvmError::Device(format!("未知镜像 {name}")))
    }

    fn set_state(&self, name: &str, st: ImageState) {
        if let Ok(mut s) = self.states.lock() {
            s.insert(name.to_string(), st);
        }
    }

    /// 启动后台下载线程（多源轮询 + 断点续传）。重复触发直接拒绝。
    pub fn start_download(self: &Arc<Self>, name: &str) -> AvmResult<()> {
        let e = self.entry(name)?.clone();
        {
            let states = self
                .states
                .lock()
                .map_err(|_| AvmError::Ipc("镜像状态锁中毒".into()))?;
            match states.get(e.name) {
                Some(ImageState::Downloading { .. }) => {
                    return Err(AvmError::Device("已在下载中".into()));
                }
                Some(ImageState::Ready { .. }) => {
                    return Err(AvmError::Device("镜像已就绪，无需下载".into()));
                }
                _ => {}
            }
        }
        self.set_state(
            &e.name,
            ImageState::Downloading {
                received: 0,
                total: e.size_bytes,
            },
        );
        let store = Arc::clone(self);
        std::thread::spawn(move || {
            let r = store.download_blocking(&e);
            match r {
                Ok(note) => {
                    let st = scan_ready(&store.dir, &e);
                    store.set_state(
                        &e.name,
                        match st {
                            ImageState::Ready { files, .. } => ImageState::Ready { files, note },
                            other => other,
                        },
                    );
                }
                Err(msg) => store.set_state(&e.name, ImageState::Failed(format!("{msg}"))),
            }
        });
        Ok(())
    }

    /// 阻塞下载：逐源尝试，Range 续传 .part，SHA256 校验。
    fn download_blocking(&self, e: &ImageEntry) -> AvmResult<String> {
        let part = self.dir.join(format!("{}.part", e.name));
        let final_path = self.dir.join(format!("{}.iso", e.name));
        let mut last_err = String::new();
        for url in e.urls {
            match download_with_resume(url, &part, e.size_bytes, &mut |got, total| {
                self.set_state(
                    &e.name,
                    ImageState::Downloading {
                        received: got,
                        total,
                    },
                );
            }) {
                Ok(()) => {
                    std::fs::rename(&part, &final_path)
                        .map_err(|er| AvmError::Ipc(format!("镜像落盘失败：{er}")))?;
                    let note = match e.sha256 {
                        Some(hex) => {
                            let got = sha256_hex_file(&final_path)?;
                            if got != hex {
                                let _ = std::fs::remove_file(&final_path);
                                return Err(AvmError::Device(format!(
                                    "SHA256 不匹配：期望 {hex}，实际 {got}"
                                )));
                            }
                            "sha256 已校验".to_string()
                        }
                        None => "sha256 未登记（清单未实测），未校验".to_string(),
                    };
                    // 提取
                    let files = extract_iso_files(&final_path, &self.dir, e.extract, e.name)?;
                    let _ = note_len_check(e, &final_path);
                    return Ok(format!("{note}；提取 {} 个文件", files.len()));
                }
                Err(er) => {
                    last_err = format!("{url}：{er}");
                    avm_core::log::warn(&format!("镜像源失败 {last_err}"));
                }
            }
        }
        Err(AvmError::Device(format!("全部源失败：{last_err}")))
    }

    /// 本地导入：复制/校验 + 提取（绕开外网源）。
    pub fn import_local(self: &Arc<Self>, name: &str, src: &Path) -> AvmResult<String> {
        let e = self.entry(name)?.clone();
        if !src.is_file() {
            return Err(AvmError::Device(format!("{src:?} 不是文件")));
        }
        self.set_state(
            &e.name,
            ImageState::Downloading {
                received: 0,
                total: e.size_bytes,
            },
        );
        let final_path = self.dir.join(format!("{}.iso", e.name));
        std::fs::copy(src, &final_path)
            .map_err(|er| AvmError::Ipc(format!("导入复制失败：{er}")))?;
        let note = match e.sha256 {
            Some(hex) => {
                let got = sha256_hex_file(&final_path)?;
                if got != hex {
                    let _ = std::fs::remove_file(&final_path);
                    return Err(AvmError::Device(format!(
                        "SHA256 不匹配：期望 {hex}，实际 {got}"
                    )));
                }
                "sha256 已校验".to_string()
            }
            None => "sha256 未登记，未校验".to_string(),
        };
        let note2 = note.clone();
        let files = extract_iso_files(&final_path, &self.dir, e.extract, e.name)?;
        self.set_state(
            &e.name,
            ImageState::Ready {
                files: files.iter().map(|p| p.display().to_string()).collect(),
                note: note2,
            },
        );
        Ok(format!("{note}；提取 {} 个文件", files.len()))
    }
}

fn note_len_check(e: &ImageEntry, path: &Path) -> AvmResult<()> {
    if e.size_bytes > 0 {
        let got = std::fs::metadata(path)
            .map_err(|er| AvmError::Ipc(er.to_string()))?
            .len();
        if got < e.size_bytes / 2 {
            return Err(AvmError::Device(format!(
                "镜像大小可疑：{} 字节（预期约 {}）",
                got, e.size_bytes
            )));
        }
    }
    Ok(())
}

/// 启动扫描：三件套齐 → Ready。
fn scan_ready(dir: &Path, e: &ImageEntry) -> ImageState {
    let mut files = Vec::new();
    for want in e.extract {
        let expect = dir.join(format!("{}-{}", e.name, want));
        if expect.is_file() {
            files.push(expect.display().to_string());
        } else {
            return ImageState::Missing;
        }
    }
    ImageState::Ready {
        files,
        note: "已就绪（本地扫描）".into(),
    }
}

fn dirs_default() -> AvmResult<PathBuf> {
    if cfg!(windows) {
        std::env::var("LOCALAPPDATA")
            .map(|d| PathBuf::from(d).join("avm").join("images"))
            .map_err(|_| AvmError::Device("LOCALAPPDATA 未设置".into()))
    } else {
        let home = std::env::var("HOME").map_err(|_| AvmError::Device("HOME 未设置".into()))?;
        Ok(PathBuf::from(home).join(".avm").join("images"))
    }
}

/// 断点续传下载（阻塞）：已有 .part 则从其长度发 Range。
/// total_hint 用于进度条（Content-Length 缺省时回退）。
fn download_with_resume(
    url: &str,
    part: &Path,
    total_hint: u64,
    on_progress: &mut dyn FnMut(u64, u64),
) -> AvmResult<()> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .build();
    let existing = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    let mut req = agent.get(url);
    if existing > 0 {
        req = req.set("Range", &format!("bytes={existing}-"));
    }
    let resp = req
        .call()
        .map_err(|e| AvmError::Ipc(format!("请求失败：{e}")))?;
    let total = resp
        .header("content-length")
        .and_then(|s| s.parse::<u64>().ok())
        .map(|l| l + existing)
        .unwrap_or(total_hint);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(part)
        .map_err(|e| AvmError::Ipc(format!("part 文件打开失败：{e}")))?;
    let mut reader = resp.into_reader();
    let mut buf = vec![0u8; 64 * 1024];
    let mut got = existing;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| AvmError::Ipc(format!("下载中断（可重试续传）：{e}")))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| AvmError::Ipc(e.to_string()))?;
        got += n as u64;
        on_progress(got, total);
    }
    if total > 0 && got < total {
        return Err(AvmError::Device(format!("下载不完整：{got}/{total}")));
    }
    Ok(())
}

/// SHA256（纯手写实现，避免引入重型依赖）。
pub fn sha256_hex_file(path: &Path) -> AvmResult<String> {
    let mut f =
        std::fs::File::open(path).map_err(|e| AvmError::Ipc(format!("打开文件失败：{e}")))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| AvmError::Ipc(e.to_string()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize_hex())
}

pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = self.state;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ ((!v[4]) & v[6]);
            let t1 = v[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v[7] = v[6];
            v[6] = v[5];
            v[5] = v[4];
            v[4] = v[3].wrapping_add(t1);
            v[3] = v[2];
            v[2] = v[1];
            v[1] = v[0];
            v[0] = t1.wrapping_add(t2);
        }
        for i in 0..8 {
            self.state[i] = self.state[i].wrapping_add(v[i]);
        }
    }

    pub fn finalize_hex(mut self) -> String {
        let bits = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buf_len != 56 {
            self.update(&[0]);
        }
        // 此时 buf_len==56，补长度——注意 update 会推进 total，但我们已不再使用
        let mut b = [0u8; 64];
        b[..56].copy_from_slice(&self.buf[..56]);
        b[56..60].copy_from_slice(&((bits >> 32) as u32).to_be_bytes());
        b[60..64].copy_from_slice(&(bits as u32).to_be_bytes());
        self.compress(&b);
        let mut out = String::with_capacity(64);
        for s in self.state {
            out.push_str(&format!("{s:08x}"));
        }
        out
    }
}

// ---------- ISO9660 提取 ----------

const SECTOR: usize = 2048;

/// 从 ISO 提取指定文件（大小写不敏感、忽略 ";1" 与版本号）。
pub fn extract_iso_files(
    iso: &Path,
    out_dir: &Path,
    names: &[&str],
    prefix: &str,
) -> AvmResult<Vec<PathBuf>> {
    let mut f =
        std::fs::File::open(iso).map_err(|e| AvmError::Ipc(format!("ISO 打开失败：{e}")))?;
    // PVD 在 LBA 16
    let mut pvd = [0u8; SECTOR];
    f.seek(std::io::SeekFrom::Start(16 * SECTOR as u64))
        .map_err(|e| AvmError::Ipc(e.to_string()))?;
    f.read_exact(&mut pvd)
        .map_err(|e| AvmError::Ipc(format!("PVD 读取失败：{e}")))?;
    if &pvd[1..6] != b"CD001" {
        return Err(AvmError::Device("不是 ISO9660（缺 CD001 标识）".into()));
    }
    let root = &pvd[156..156 + 34];
    let root_lba = u32::from_le_bytes([root[2], root[3], root[4], root[5]]) as u64;
    let root_len = u32::from_le_bytes([root[10], root[11], root[12], root[13]]) as usize;

    let mut dir = vec![0u8; root_len];
    f.seek(std::io::SeekFrom::Start(root_lba * SECTOR as u64))
        .map_err(|e| AvmError::Ipc(e.to_string()))?;
    f.read_exact(&mut dir)
        .map_err(|e| AvmError::Ipc(format!("根目录读取失败：{e}")))?;

    let mut out = Vec::new();
    let mut off = 0usize;
    while off < dir.len() {
        let len = dir[off] as usize;
        if len == 0 {
            // 记录长度 0：跳到下一个扇区边界
            off = (off / SECTOR + 1) * SECTOR;
            continue;
        }
        let rec = &dir[off..off + len];
        off += len;
        let lba = u32::from_le_bytes([rec[2], rec[3], rec[4], rec[5]]) as u64;
        let size = u32::from_le_bytes([rec[10], rec[11], rec[12], rec[13]]) as u64;
        let name_len = rec[32] as usize;
        let raw = String::from_utf8_lossy(&rec[33..33 + name_len]).to_string();
        let name = raw
            .split(';')
            .next()
            .unwrap_or("")
            .trim_end_matches('.')
            .to_lowercase();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        for want in names {
            if name == want.to_lowercase() {
                let dest = out_dir.join(format!("{prefix}-{want}"));
                copy_extent(&mut f, lba * SECTOR as u64, size, &dest)?;
                out.push(dest);
            }
        }
    }
    if out.len() != names.len() {
        return Err(AvmError::Device(format!(
            "ISO 内缺少目标文件：找到 {}/{} 个（{}）",
            out.len(),
            names.len(),
            names.join(",")
        )));
    }
    Ok(out)
}

fn copy_extent(f: &mut std::fs::File, off: u64, size: u64, dest: &Path) -> AvmResult<()> {
    f.seek(std::io::SeekFrom::Start(off))
        .map_err(|e| AvmError::Ipc(e.to_string()))?;
    let mut out = std::fs::File::create(dest)
        .map_err(|e| AvmError::Ipc(format!("创建 {dest:?} 失败：{e}")))?;
    let mut remaining = size;
    let mut buf = vec![0u8; 256 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        f.read_exact(&mut buf[..want])
            .map_err(|e| AvmError::Ipc(format!("ISO 数据读取失败：{e}")))?;
        out.write_all(&buf[..want])
            .map_err(|e| AvmError::Ipc(e.to_string()))?;
        remaining -= want as u64;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 构造最小 ISO：LBA16 PVD，根目录 LBA18，文件数据从 LBA19 起
    pub(crate) fn build_iso(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
        const S: usize = 2048;
        let mut iso = Vec::new();
        // LBA0..16 空
        iso.resize(16 * S, 0);
        // PVD
        let mut pvd = vec![0u8; S];
        pvd[0] = 0x01;
        pvd[1..6].copy_from_slice(b"CD001");
        // 根目录记录（LBA18）：手工构造
        let mut root_rec = vec![0u8; 34];
        root_rec[0] = 34;
        root_rec[2..6].copy_from_slice(&18u32.to_le_bytes());
        root_rec[10..14].copy_from_slice(&(S as u32).to_le_bytes());
        root_rec[32] = 1;
        root_rec[33] = 0; // "."
        for i in 0..34 {
            pvd[156 + i] = root_rec[i];
        }
        iso.extend_from_slice(&pvd);
        // LBA17 空，LBA18 = 根目录
        iso.resize(18 * S, 0);
        let mut dir = Vec::new();
        let mut dot = vec![0u8; 34];
        dot[0] = 34;
        dot[2..6].copy_from_slice(&18u32.to_le_bytes());
        dot[10..14].copy_from_slice(&(S as u32).to_le_bytes());
        dot[32] = 1;
        dot[33] = 0;
        dir.extend_from_slice(&dot);
        // 文件从 LBA19 起
        let mut lba = 19u32;
        let mut data_extents: Vec<(u64, u64)> = Vec::new(); // (offset, size)
        for (name, content) in files {
            let iso_name = format!("{}.FILE;1", name.to_uppercase().replace('.', ""));
            let name_field = if *name == "bzImage" {
                "BZIMAGE.;1".to_string()
            } else if *name == "initrd.img" {
                "INITRD.IMG;1".to_string()
            } else {
                "RAMDISK.IMG;1".to_string()
            };
            let _ = iso_name;
            let rec_len = 33 + name_field.len();
            let mut rec = vec![0u8; rec_len];
            rec[0] = rec_len as u8;
            rec[2..6].copy_from_slice(&lba.to_le_bytes());
            rec[10..14].copy_from_slice(&(content.len() as u32).to_le_bytes());
            rec[32] = name_field.len() as u8;
            rec[33..].copy_from_slice(name_field.as_bytes());
            dir.extend_from_slice(&rec);
            data_extents.push((lba as u64 * S as u64, content.len() as u64));
            // 数据占位（先记 offset，内容稍后写入）
            iso.resize(lba as usize * S, 0);
            iso.extend(std::iter::repeat(0u8).take(((content.len() + S - 1) / S) * S));
            lba += ((content.len() + S - 1) / S) as u32;
        }
        // 回填目录内容
        let dir_bytes = iso.len(); // 暂存
        let _ = dir_bytes;
        // 目录扇区写入
        let dir_off = 18 * S;
        iso[dir_off..dir_off + dir.len()].copy_from_slice(&dir);
        // 文件数据回填
        for ((off, size), (_, content)) in data_extents.iter().zip(files.iter()) {
            iso[*off as usize..*off as usize + *size as usize].copy_from_slice(content);
        }
        iso
    }

    #[test]
    fn sha256_known_vector() {
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            h.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn iso_extract_three_files() {
        let bz = vec![1u8; 5000];
        let initrd = vec![2u8; 300];
        let ramdisk = vec![3u8; 70000];
        let iso_path = std::env::temp_dir().join("avm-test.iso");
        std::fs::write(
            &iso_path,
            build_iso(&[
                ("bzImage", bz.clone()),
                ("initrd.img", initrd.clone()),
                ("ramdisk.img", ramdisk.clone()),
            ]),
        )
        .unwrap();
        let out = std::env::temp_dir().join("avm-imgtest-out");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        let files = extract_iso_files(
            &iso_path,
            &out,
            &["bzImage", "initrd.img", "ramdisk.img"],
            "t1",
        )
        .unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(std::fs::read(&files[0]).unwrap(), bz);
        assert_eq!(std::fs::read(&files[1]).unwrap(), initrd);
        assert_eq!(std::fs::read(&files[2]).unwrap(), ramdisk);
    }

    #[test]
    fn sha256_file_matches_vector() {
        let p = std::env::temp_dir().join("avm-sha-test.txt");
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha256_hex_file(&p).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// 本地 HTTP 服务：支持 Range 请求（验证续传）
    fn spawn_range_server(total: u64) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut body = vec![0xABu8; total as usize];
            for (i, b) in body.iter_mut().enumerate() {
                *b = (i % 251) as u8;
            }
            if let Ok(mut s) = listener.incoming().next().unwrap() {
                s.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                // 读到头结束
                loop {
                    let n = s.read(&mut tmp).unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_lowercase();
                let resp = if let Some(idx) = head.find("bytes=") {
                    let start: u64 = head[idx + 6..]
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                        .parse()
                        .unwrap();
                    let slice = &body[start as usize..];
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\n\r\n",
                        slice.len()
                    )
                    .into_bytes()
                    .into_iter()
                    .chain(slice.iter().copied())
                    .collect::<Vec<u8>>()
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                        .into_bytes()
                        .into_iter()
                        .chain(body.iter().copied())
                        .collect::<Vec<u8>>()
                };
                s.write_all(&resp).ok();
            }
        });
        addr.to_string()
    }

    #[test]
    fn download_resume_and_progress() {
        let total = 300_000u64;
        let addr = spawn_range_server(total);
        let part = std::env::temp_dir().join("avm-part-test.iso");
        let _ = std::fs::remove_file(&part);
        // 第一段：手工写 100k 到 part（模拟上次中断）
        let pre = vec![0xABu8; 100_000];
        std::fs::write(&part, &pre).unwrap();
        let mut progress = Vec::new();
        download_with_resume(
            &format!("http://{addr}/iso"),
            &part,
            total,
            &mut |got, t| progress.push((got, t)),
        )
        .unwrap();
        let got = std::fs::read(&part).unwrap();
        assert_eq!(got.len() as u64, total);
        // 续传请求不应重写前 100k（progress 起点 >= 100k）
        assert!(progress.first().unwrap().0 >= 100_000);
        assert_eq!(progress.last().unwrap().1, total);
        let _ = std::fs::remove_file(&part);
    }
}
