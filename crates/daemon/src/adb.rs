//! M5c：最小 adb 线协议客户端（宿主零依赖装 APK）。
//!
//! 实现 AOSP adb 协议的子集：
//! - 帧头 24B：cmd u32 + arg0/arg1/len/checksum/data_crc32（LE）
//! - CNXN（版本 0x01000001，maxdata 4096）→ OPEN（本地 id，服务串）→ OKAY/WRTE/CLSE
//! - 服务：`shell:<cmd>`（一次性输出）；`sync:`（SEND/DATA/DONE 推文件，STAT 查询）
//! - 前提 guest `ro.adb.secure=0`（Android-x86 默认），不做 AUTH

use avm_core::{AvmError, AvmResult};
use std::io::{Read, Write};
use std::net::TcpStream;

/// CNXN：连接协商。
pub const A_CNXN: u32 = 0x4e584e43;
/// AUTH：认证（本实现不支持，收到即报错）。
pub const A_AUTH: u32 = 0x48545541;
/// OPEN：打开本地流。
pub const A_OPEN: u32 = 0x4e45504f;
/// OKAY：流确认。
pub const A_OKAY: u32 = 0x59414b4f;
/// WRTE：流数据。
pub const A_WRTE: u32 = 0x45545257;
/// CLSE：流关闭。
pub const A_CLSE: u32 = 0x45534c43;
/// sync：文件服务。
pub const A_SYNC: u32 = 0x434e5953;

/// sync 子命令。
pub const SYNC_SEND: u32 = 0x444e4553; // "SEND"
pub const SYNC_DATA: u32 = 0x41544144; // "DATA"
pub const SYNC_DONE: u32 = 0x454e4f44; // "DONE"
pub const SYNC_QUIT: u32 = 0x54535551; // "QUIT"
pub const SYNC_OKAY: u32 = 0x59414b4f; // "OKAY"
pub const SYNC_FAIL: u32 = 0x4c494146; // "FAIL"

const MAXDATA: u32 = 4096;

/// adb 帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbFrame {
    pub cmd: u32,
    pub arg0: u32,
    pub arg1: u32,
    pub payload: Vec<u8>,
}

impl AdbFrame {
    pub fn new(cmd: u32, arg0: u32, arg1: u32, payload: Vec<u8>) -> Self {
        Self {
            cmd,
            arg0,
            arg1,
            payload,
        }
    }

    /// 序列化：24B 头 + 载荷。
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + self.payload.len());
        out.extend_from_slice(&self.cmd.to_le_bytes());
        out.extend_from_slice(&self.arg0.to_le_bytes());
        out.extend_from_slice(&self.arg1.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        let crc = data_crc32(&self.payload);
        out.extend_from_slice(&crc.to_le_bytes());
        let magic = self.cmd ^ 0xFFFFFFFF;
        out.extend_from_slice(&magic.to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    /// 从流读一帧（阻塞）。
    pub fn read_from(stream: &mut TcpStream) -> AvmResult<Self> {
        let mut hdr = [0u8; 24];
        read_exact(stream, &mut hdr)?;
        let le32 = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let cmd = le32(&hdr[0..4]);
        let arg0 = le32(&hdr[4..8]);
        let arg1 = le32(&hdr[8..12]);
        let len = le32(&hdr[12..16]);
        let data_crc = le32(&hdr[16..20]);
        let magic = le32(&hdr[20..24]);
        if magic != cmd ^ 0xFFFFFFFF {
            return Err(AvmError::Ipc(format!("adb 帧魔法校验失败 cmd=0x{cmd:08x}")));
        }
        if len > 1024 * 1024 {
            return Err(AvmError::Ipc(format!("adb 帧超长 {len}")));
        }
        let mut payload = vec![0u8; len as usize];
        read_exact(stream, &mut payload)?;
        if data_crc32(&payload) != data_crc {
            return Err(AvmError::Ipc("adb 帧 CRC 校验失败".into()));
        }
        Ok(Self {
            cmd,
            arg0,
            arg1,
            payload,
        })
    }
}

fn read_exact(stream: &mut TcpStream, buf: &mut [u8]) -> AvmResult<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = stream
            .read(&mut buf[done..])
            .map_err(|e| AvmError::Ipc(format!("adb 流读取失败：{e}")))?;
        if n == 0 {
            return Err(AvmError::Ipc("adb 流提前关闭".into()));
        }
        done += n;
    }
    Ok(())
}

/// adb 数据 CRC32（自定义多项式 0xEDB88320 标准表算法）。
pub fn data_crc32(data: &[u8]) -> u32 {
    // adb 用的是“sum of bytes”校验吗？——不是：新版协议 data_crc 为 CRC32，
    // 但 adb 实际实现是简单的字节求和（checksum.c 的 update_checksum）。
    // 本实现按 AOSP adb/adb_protocol.h：数据校验=逐字节求和 u32。
    data.iter().fold(0u32, |acc, &b| acc.wrapping_add(b as u32))
}

/// adb 客户端（单流会话）。
pub struct AdbClient {
    stream: TcpStream,
    local_id: u32,
    remote_id: Option<u32>,
}

impl AdbClient {
    /// 连接（addr = 桥接端口）并完成 CNXN 握手。
    pub fn connect(addr: &str) -> AvmResult<Self> {
        let mut stream =
            TcpStream::connect(addr).map_err(|e| AvmError::Ipc(format!("adb 连接失败：{e}")))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| AvmError::Ipc(e.to_string()))?;
        let cnxn = AdbFrame::new(A_CNXN, 0x01000001, MAXDATA, Vec::new());
        write_frame(&mut stream, &cnxn)?;
        let reply = AdbFrame::read_from(&mut stream)?;
        match reply.cmd {
            A_CNXN => Ok(Self {
                stream,
                local_id: 1,
                remote_id: None,
            }),
            A_AUTH => Err(AvmError::Ipc(
                "guest 要求 AUTH（ro.adb.secure=1）——需用 secure=0 的镜像".into(),
            )),
            c => Err(AvmError::Ipc(format!("adb 握手异常 cmd=0x{c:08x}"))),
        }
    }

    fn write_frame(&mut self, f: &AdbFrame) -> AvmResult<()> {
        write_frame(&mut self.stream, f)
    }

    /// 打开流并等待 OKAY。
    pub fn open(&mut self, service: &str) -> AvmResult<()> {
        let mut payload = service.as_bytes().to_vec();
        payload.push(0);
        let open = AdbFrame::new(A_OPEN, self.local_id, 0, payload);
        self.write_frame(&open)?;
        loop {
            let f = AdbFrame::read_from(&mut self.stream)?;
            match f.cmd {
                A_OKAY if f.arg1 == self.local_id => {
                    self.remote_id = Some(f.arg0);
                    return Ok(());
                }
                A_CLSE if f.arg1 == self.local_id => {
                    return Err(AvmError::Ipc("adb OPEN 被对端拒绝（CLSE）".into()));
                }
                _ => continue,
            }
        }
    }

    /// 写流数据。
    pub fn write_stream(&mut self, data: &[u8]) -> AvmResult<()> {
        let rid = self
            .remote_id
            .ok_or_else(|| AvmError::Ipc("adb 流未打开".into()))?;
        for chunk in data.chunks(MAXDATA as usize) {
            let wrte = AdbFrame::new(A_WRTE, self.local_id, rid, chunk.to_vec());
            self.write_frame(&wrte)?;
            loop {
                let f = AdbFrame::read_from(&mut self.stream)?;
                match f.cmd {
                    A_OKAY if f.arg1 == self.local_id => break,
                    A_CLSE if f.arg1 == self.local_id => {
                        return Err(AvmError::Ipc("adb 写流被对端关闭".into()));
                    }
                    _ => continue,
                }
            }
        }
        Ok(())
    }

    /// 读流数据直到对端 CLSE（一次性服务，如 shell:）。
    pub fn read_stream_to_close(&mut self) -> AvmResult<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let f = AdbFrame::read_from(&mut self.stream)?;
            match f.cmd {
                A_WRTE if Some(f.arg0) == self.remote_id => {
                    out.extend_from_slice(&f.payload);
                    let rid = f.arg0;
                    let okay = AdbFrame::new(A_OKAY, self.local_id, rid, Vec::new());
                    self.write_frame(&okay)?;
                }
                A_CLSE if Some(f.arg0) == self.remote_id => {
                    return Ok(out);
                }
                _ => continue,
            }
        }
    }

    /// shell 一次性命令，返回输出。
    pub fn shell(&mut self, cmd: &str) -> AvmResult<String> {
        self.open(&format!("shell:{cmd}"))?;
        let out = self.read_stream_to_close()?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// sync: 推送文件到指定路径。
    pub fn push(&mut self, local: &[u8], remote_path: &str, mode: u32) -> AvmResult<()> {
        self.open("sync:")?;
        // SEND：路径\0 + mode
        let mut send = remote_path.as_bytes().to_vec();
        send.push(0);
        send.extend_from_slice(&mode.to_le_bytes());
        let mut smsg = SYNC_SEND.to_le_bytes().to_vec();
        smsg.extend_from_slice(&(send.len() as u32).to_le_bytes());
        smsg.extend_from_slice(&send);
        self.stream
            .write_all(&smsg)
            .map_err(|e| AvmError::Ipc(format!("sync SEND 写失败：{e}")))?;
        // DATA 块（≤64KB）
        for chunk in local.chunks(64 * 1024) {
            let mut dmsg = SYNC_DATA.to_le_bytes().to_vec();
            dmsg.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            dmsg.extend_from_slice(chunk);
            self.stream
                .write_all(&dmsg)
                .map_err(|e| AvmError::Ipc(format!("sync DATA 写失败：{e}")))?;
        }
        // DONE：mtime=0
        let mut dmsg = SYNC_DONE.to_le_bytes().to_vec();
        dmsg.extend_from_slice(&0u32.to_le_bytes());
        self.stream
            .write_all(&dmsg)
            .map_err(|e| AvmError::Ipc(format!("sync DONE 写失败：{e}")))?;
        // 等 OKAY / FAIL
        let mut reply = vec![0u8; 8];
        read_exact(&mut self.stream, &mut reply)?;
        let op = u32::from_le_bytes([reply[0], reply[1], reply[2], reply[3]]);
        if op == SYNC_OKAY {
            // QUIT
            let mut q = SYNC_QUIT.to_le_bytes().to_vec();
            q.extend_from_slice(&0u32.to_le_bytes());
            self.stream
                .write_all(&q)
                .map_err(|e| AvmError::Ipc(e.to_string()))?;
            return Ok(());
        }
        if op == SYNC_FAIL {
            let len = u32::from_le_bytes([reply[4], reply[5], reply[6], reply[7]]) as usize;
            let mut msg = vec![0u8; len];
            read_exact(&mut self.stream, &mut msg)?;
            return Err(AvmError::Ipc(format!(
                "sync 失败：{}",
                String::from_utf8_lossy(&msg)
            )));
        }
        Err(AvmError::Ipc(format!("sync 异常回包 op=0x{op:08x}")))
    }

    /// 一步装 APK：推送 + pm install。
    pub fn install_apk(&mut self, apk: &[u8], remote_name: &str) -> AvmResult<String> {
        let tmp = format!("/data/local/tmp/{remote_name}");
        self.push(apk, &tmp, 0o0600)?;
        self.shell(&format!("pm install -r {tmp}"))
    }
}

fn write_frame(stream: &mut TcpStream, f: &AdbFrame) -> AvmResult<()> {
    stream
        .write_all(&f.encode())
        .map_err(|e| AvmError::Ipc(format!("adb 帧写失败：{e}")))
}

use std::time::Duration;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    /// 假 adbd：CNXN 握手 + shell 服务回显 + sync 接收。
    pub(crate) fn spawn_fake_adbd_for_route(
        store: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    ) -> String {
        spawn_fake_adbd(store)
    }

    pub(crate) fn spawn_fake_adbd(store: std::sync::Arc<std::sync::Mutex<Vec<u8>>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok(mut s) = listener.incoming().next().unwrap() {
                s.set_read_timeout(Some(Duration::from_secs(5))).ok();
                // CNXN
                let f = AdbFrame::read_from(&mut s).unwrap();
                assert_eq!(f.cmd, A_CNXN);
                write_frame(
                    &mut s,
                    &AdbFrame::new(A_CNXN, 0x01000001, MAXDATA, Vec::new()),
                )
                .unwrap();
                // OPEN
                let open = AdbFrame::read_from(&mut s).unwrap();
                assert_eq!(open.cmd, A_OPEN);
                let service = String::from_utf8_lossy(&open.payload);
                write_frame(&mut s, &AdbFrame::new(A_OKAY, 7, open.arg0, Vec::new())).unwrap();
                if service.starts_with("shell:pm install") {
                    let out = b"Success";
                    write_frame(&mut s, &AdbFrame::new(A_WRTE, 7, open.arg0, out.to_vec()))
                        .unwrap();
                    write_frame(&mut s, &AdbFrame::new(A_OKAY, open.arg0, 7, Vec::new())).unwrap();
                    write_frame(&mut s, &AdbFrame::new(A_CLSE, 7, open.arg0, Vec::new())).unwrap();
                } else if service.starts_with("sync:") {
                    // 读 sync 流直到 DONE
                    let mut buf = [0u8; 65536];
                    let mut total = Vec::new();
                    loop {
                        let n = s.read(&mut buf).unwrap();
                        if n == 0 {
                            break;
                        }
                        total.extend_from_slice(&buf[..n]);
                        // DONE 出现即回 OKAY，随后吃掉 QUIT 继续下一个服务
                        if total.windows(4).any(|w| w == SYNC_DONE.to_le_bytes()) {
                            *store.lock().unwrap() = total.clone();
                            let mut ok = SYNC_OKAY.to_le_bytes().to_vec();
                            ok.extend_from_slice(&0u32.to_le_bytes());
                            s.write_all(&ok).unwrap();
                            let mut quit = vec![0u8; 8];
                            s.read_exact(&mut quit).ok();
                            break;
                        }
                    }
                }
                // 继续等下一个 OPEN（同一连接多个流，真实 adbd 行为）
                s.read(&mut [0u8; 0]).ok();
                let next = AdbFrame::read_from(&mut s).ok();
                match next {
                    Some(f) if f.cmd == A_OPEN => {
                        write_frame(&mut s, &AdbFrame::new(A_OKAY, 8, f.arg0, Vec::new())).unwrap();
                        let out = b"Success";
                        write_frame(&mut s, &AdbFrame::new(A_WRTE, 8, f.arg0, out.to_vec()))
                            .unwrap();
                        write_frame(&mut s, &AdbFrame::new(A_OKAY, f.arg0, 8, Vec::new())).unwrap();
                        write_frame(&mut s, &AdbFrame::new(A_CLSE, 8, f.arg0, Vec::new())).unwrap();
                        return;
                    }
                    _ => return,
                }
            }
        });
        addr.to_string()
    }

    #[test]
    fn shell_via_fake_adbd() {
        let addr = spawn_fake_adbd(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
        let mut c = AdbClient::connect(&addr).unwrap();
        let out = c.shell("pm install -r /data/local/tmp/x.apk").unwrap();
        assert_eq!(out, "Success");
    }

    #[test]
    fn push_apk_via_fake_adbd() {
        let store = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let addr = spawn_fake_adbd(store.clone());
        let mut c = AdbClient::connect(&addr).unwrap();
        let apk = vec![0x50u8, 0x4B, 0x03, 0x04, 1, 2, 3, 4]; // zip 魔法开头
        c.push(&apk, "/data/local/tmp/x.apk", 0o0600).unwrap();
        let got = store.lock().unwrap().clone();
        // SEND 头 + DATA + DONE 都进来了，载荷字节在流中
        assert!(
            got.windows(apk.len()).any(|w| w == apk.as_slice()),
            "APK 字节应出现在 sync 流中"
        );
    }
}
