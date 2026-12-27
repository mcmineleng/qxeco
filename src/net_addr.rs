// 跨平台控制地址 / 监听规格 解析与 socket 探针
// 设计原则(dev, 不做兼容包袱):
//   - 不做 TCP fallback, 不做别名兼容
//   - UDS 路径两平台一致: 显式 unix:/path 或裸路径
//   - Linux 独有: 抽象命名空间(sockaddr_un 首字节 \0), 写作 unix:@name
//   - 默认路径用 default_ctl_sock(), 不硬编码常量到处散

use std::path::{Path, PathBuf};

// ---------- 地址规格 ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddrSpec {
    Tcp(String),
    Unix(PathBuf),
    /// Linux 抽象命名空间(\0 开头, 不落盘, 不占文件系统路径)
    #[cfg(target_os = "linux")]
    AbstractUnix(Vec<u8>),
    Fd(i32),
}

// ---------- 默认控制地址 ----------
// 两平台一致语义: 本机 UDS。Linux 走 /run, Windows 走 exe 同目录。
// 不做 TCP fallback。

#[cfg(unix)]
pub fn default_ctl_sock() -> String {
    "/run/qxeco/control.sock".to_string()
}

#[cfg(windows)]
pub fn default_ctl_sock() -> String {
    exe_dir()
        .map(|p| p.join("control.sock").to_string_lossy().into_owned())
        .unwrap_or_else(|| "control.sock".to_string())
}

#[cfg(windows)]
fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|q| q.to_path_buf()))
}

// ---------- 解析 ----------
// 客户端 --address 与服务端 listeners 共用这一套, 行为两平台一致。

pub fn resolve_addr(addr: &str) -> Result<AddrSpec, String> {
    if let Some(rest) = addr.strip_prefix("fd:") {
        let fd = rest.parse::<i32>().map_err(|_| {
            format!("--address fd: 后必须跟非负整数文件描述符, 如 fd:3, got {addr:?}")
        })?;
        if fd < 0 {
            return Err(format!("--address fd 不能为负数: {addr}"));
        }
        return Ok(AddrSpec::Fd(fd));
    }

    if let Some(rest) = addr.strip_prefix("unix:") {
        // unix:@name -> Linux 抽象 sock
        #[cfg(target_os = "linux")]
        if let Some(name) = rest.strip_prefix('@') {
            if name.is_empty() {
                return Err("--address unix:@ 后必须跟名称".to_string());
            }
            let mut raw = Vec::with_capacity(name.len() + 1);
            raw.push(0);
            raw.extend_from_slice(name.as_bytes());
            return Ok(AddrSpec::AbstractUnix(raw));
        }
        let path = rest.trim_start_matches('/');
        return Ok(AddrSpec::Unix(PathBuf::from(format!("/{path}"))));
    }

    // 裸路径(以 / 或 Windows 盘符/反斜杠开头)按 UDS 处理
    if addr.starts_with('/')
        || addr.starts_with('\\')
        || (addr.as_bytes().get(1) == Some(b':') && addr.as_bytes()[0].is_ascii_alphabetic())
    {
        return Ok(AddrSpec::Unix(PathBuf::from(addr)));
    }

    Ok(AddrSpec::Tcp(addr.to_string()))
}

// ---------- socket 存活性探针 ----------
// 死的(stale) -> 删; 活的(有进程在听) -> 报错退出, 绝不覆盖。

pub enum SockState {
    Absent,
    Dead,
    Alive,
}

/// 探测 UDS 路径状态。非 Linux/非 Unix 上退化为"存在即视为活着"(保守, 不误删)。
#[cfg(unix)]
pub fn probe_unix(path: &Path) -> std::io::Result<SockState> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SockState::Absent),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_socket() {
        // 不是 socket(被普通文件占了) -> 不当 stale 处理, 交上层报错
        return Ok(SockState::Alive);
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Ok(SockState::Alive),
        Err(e) => match e.kind() {
            // 连不上 = 没人听 = stale
            std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::NotFound
            | std::io::ErrorKind::TimedOut => Ok(SockState::Dead),
            _ => Ok(SockState::Alive), // 权限等 -> 保守当活
        },
    }
}

#[cfg(windows)]
pub fn probe_unix(path: &Path) -> std::io::Result<SockState> {
    // Windows UDS: 连接失败即视为 stale(无法像 Unix 那样区分权限/不存在)
    match std::os::windows::io::AsRawSocket::as_raw_socket {
        _ => {}
    }
    if !path.exists() {
        return Ok(SockState::Absent);
    }
    // Windows 上无稳定的 "connect 探活" 语义差异, 保守当活, 让上层报错
    Ok(SockState::Alive)
}

/// 启动时确保监听路径可用: Absent/Dead 返回 Ok(可 bind), Dead 会先 unlink; Alive 返回 Err。
#[cfg(unix)]
pub fn prepare_unix_path(path: &Path) -> Result<(), String> {
    match probe_unix(path).map_err(|e| format!("探测 socket {} 失败: {e}", path.display()))? {
        SockState::Absent => Ok(()),
        SockState::Dead => {
            std::fs::remove_file(path)
                .map_err(|e| format!("删除残留 socket {} 失败: {e}", path.display()))?;
            Ok(())
        }
        SockState::Alive => Err(format!(
            "控制 socket 已被占用(有进程在监听): {}。若确认是残留, 请先停掉占用进程。",
            path.display()
        )),
    }
}

#[cfg(windows)]
pub fn prepare_unix_path(path: &Path) -> Result<(), String> {
    if path.exists() {
        return Err(format!(
            "控制 socket 路径已存在: {}。Windows 不自动删除, 请确认后手动处理。",
            path.display()
        ));
    }
    Ok(())
}
