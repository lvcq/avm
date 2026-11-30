//! M5d：APK 分析（ABI 检测）+ 安装路由。
//!
//! ABI 检测：解析 APK（zip）中央目录，收集 `lib/<abi>/` 条目。
//! 纯手写 EOCD/CD 解析（不引第三方 zip 依赖），足够覆盖常规 APK。

use avm_core::{AvmError, AvmResult};
use std::sync::OnceLock;

/// 已知 ABI 集合。
pub const KNOWN_ABIS: [&str; 5] = ["x86_64", "x86", "arm64-v8a", "armeabi-v7a", "armeabi"];

/// EOCD 签名（0x06054b50 LE）。
const EOCD_SIG: u32 = 0x0605_4b50;
/// 中央目录文件头签名。
const CDH_SIG: u32 = 0x0201_4b50;

/// 从 APK 字节解析出包含的 ABI 列表（保序去重）。
pub fn detect_abi(apk: &[u8]) -> AvmResult<Vec<String>> {
    let eocd = find_eocd(apk)
        .ok_or_else(|| AvmError::Device("APK 缺少 EOCD（不是有效 zip/APK）".into()))?;
    let num_entries = u16::from_le_bytes([apk[eocd + 10], apk[eocd + 11]]) as usize;
    let mut cd_off = u32::from_le_bytes([
        apk[eocd + 16],
        apk[eocd + 17],
        apk[eocd + 18],
        apk[eocd + 19],
    ]) as usize;
    let mut abis: Vec<String> = Vec::new();
    for _ in 0..num_entries {
        if cd_off + 46 > apk.len() || le32(apk, cd_off) != CDH_SIG {
            break;
        }
        let name_len = u16::from_le_bytes([apk[cd_off + 28], apk[cd_off + 29]]) as usize;
        let extra_len = u16::from_le_bytes([apk[cd_off + 30], apk[cd_off + 31]]) as usize;
        let comment_len = u16::from_le_bytes([apk[cd_off + 32], apk[cd_off + 33]]) as usize;
        let name_end = (cd_off + 46 + name_len).min(apk.len());
        let name = String::from_utf8_lossy(&apk[cd_off + 46..name_end]);
        if let Some(abi) = name.strip_prefix("lib/").and_then(|r| r.split('/').next()) {
            if !abis.iter().any(|a| a == abi) {
                abis.push(abi.to_string());
            }
        }
        cd_off += 46 + name_len + extra_len + comment_len;
    }
    Ok(abis)
}

/// APK 是否需要 houdini 翻译（无 x86 系 ABI，仅 ARM）。
pub fn needs_houdini(abis: &[String]) -> bool {
    !abis.is_empty() && !abis.iter().any(|a| a.starts_with("x86"))
}

/// 查 EOCD：从文件尾往前扫签名（允许 ≤64KiB 注释）。
fn find_eocd(apk: &[u8]) -> Option<usize> {
    if apk.len() < 22 {
        return None;
    }
    let start = apk.len() - 22;
    let lo = start.saturating_sub(65535);
    let mut i = start;
    while i >= lo {
        if le32(apk, i) == EOCD_SIG {
            return Some(i);
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
    None
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// 桥接地址（daemon 可用 AVM_ADB_ADDR 覆盖，默认 127.0.0.1:5555）。
pub fn bridge_addr() -> &'static str {
    static ADDR: OnceLock<String> = OnceLock::new();
    ADDR.get_or_init(|| {
        std::env::var("AVM_ADB_ADDR").unwrap_or_else(|_| "127.0.0.1:5555".to_string())
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 构造一个最小 APK：EOCD + 两个中央目录条目。
    pub(crate) fn fake_apk(names: &[&str]) -> Vec<u8> {
        let mut cd = Vec::new();
        for name in names {
            let mut h = vec![0u8; 46];
            h[0..4].copy_from_slice(&CDH_SIG.to_le_bytes());
            h[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&h);
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_len = cd.len();
        let mut out = vec![0xFFu8; 100]; // 假本地头区
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        let mut eocd = vec![0u8; 22];
        eocd[0..4].copy_from_slice(&EOCD_SIG.to_le_bytes());
        eocd[10..12].copy_from_slice(&(names.len() as u16).to_le_bytes());
        eocd[12..14].copy_from_slice(&(cd_len as u16).to_le_bytes());
        eocd[16..20].copy_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&eocd);
        out
    }

    #[test]
    fn abi_detection_x86_and_arm() {
        let apk = fake_apk(&[
            "AndroidManifest.xml",
            "lib/x86_64/libgame.so",
            "lib/arm64-v8a/libgame.so",
            "classes.dex",
        ]);
        let abis = detect_abi(&apk).unwrap();
        assert_eq!(abis, vec!["x86_64", "arm64-v8a"]);
        assert!(!needs_houdini(&abis));
    }

    #[test]
    fn abi_detection_arm_only_needs_houdini() {
        let apk = fake_apk(&["lib/armeabi-v7a/libgame.so", "lib/arm64-v8a/libgame.so"]);
        let abis = detect_abi(&apk).unwrap();
        assert_eq!(abis, vec!["armeabi-v7a", "arm64-v8a"]);
        assert!(needs_houdini(&abis), "纯 ARM 包需要 houdini");
    }

    #[test]
    fn abi_detection_invalid_apk_errors() {
        assert!(detect_abi(b"not a zip").is_err());
    }
}
