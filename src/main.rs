use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use std::collections::HashMap;

use economy_server::auth::AuthManager;
use economy_server::bind::BindBus;
use economy_server::config::{self, Config};
use economy_server::i18n::{self, t, t_vars};
use economy_server::server::{self, AppState};
use economy_server::storage;
use tokio::sync::watch;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

mod output;

const DEFAULT_CTL_SOCK: &str = "/run/qxeco/control.sock";

#[tokio::main]
async fn main() {
    i18n::init_i18n();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = Mode::parse(&args);
    // ctl / help 是短命命令：不初始化 tracing 日志（避免污染 stdout/stderr 与机器输出）。
    let is_ctl = matches!(parsed, Ok(Mode::Ctl { .. }));
    if !is_ctl {
        init_tracing();
    }
    let result = match parsed {
        Ok(Mode::Help) => {
            print_help();
            Ok(())
        }
        Ok(Mode::Server { opts }) => run_server(opts, false).await,
        Ok(Mode::StartServer { opts }) => run_server(opts, true).await,
        Ok(Mode::KillServer { flag }) => run_kill_server(flag),
        Ok(Mode::Ctl { address, json, no_human_fmt, rest }) => run_ctl(address, json, no_human_fmt, rest).await,
        Err(msg) => {
            eprintln!("qxeco: {msg}");
            eprintln!("{}", t("cli.help_hint"));
            std::process::exit(2);
        }
    };
    if let Err(err) = result {
        if !is_ctl {
            error!(error = %err, "fatal error");
        }
        eprintln!("{}", t_vars("cli.fatal", kv("msg", err.to_string())));
        std::process::exit(1);
    }
}

/// 构造单变量 HashMap, 便于 t_vars 调用。
fn kv(key: &str, val: String) -> HashMap<String, String> {
    let mut m = HashMap::new();
    m.insert(key.to_string(), val);
    m
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("qxeco=info,tower_http=warn,sqlx=warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_thread_ids(true)
        .with_thread_names(true)
        .with_ansi(false)
        .try_init();
}

// ---------------- CLI 解析 ----------------

enum Mode {
    Help,
    Server { opts: ServerOpts },
    StartServer { opts: ServerOpts },
    KillServer { flag: Option<String> },
    Ctl { address: Option<String>, json: bool, no_human_fmt: bool, rest: Vec<String> },
}

#[derive(Default)]
struct ServerOpts {
    config_path: Option<PathBuf>,
    overrides: Vec<(String, String)>,
    /// --start-server [flag] 的启动标记; 注入后台子进程 cmdline 供 --kill-server 精确匹配。
    start_flag: Option<String>,
}

impl Mode {
    fn parse(args: &[String]) -> Result<Mode, String> {
        if args.first().map(|s| s.as_str()) == Some("--help")
            || args.first().map(|s| s.as_str()) == Some("-h")
        {
            return Ok(Mode::Help);
        }

        // 找到模式长选项的位置；没找到则默认 ctl。
        let mut idx = 0;
        while idx < args.len() {
            let a = args[idx].as_str();
            if a == "--kill-server" {
                // --kill-server [<flag>]  空格分隔; 带 flag 精确杀, 不带则自动(仅一个杀/多个列表/零个提示)
                // 注意: 本分支直接 return, 不做任何 idx/j 递增(写了也读不到, 触发 unused_assignments 警告)
                let flag = if idx + 1 < args.len() && !args[idx + 1].starts_with('-') {
                    let v = args[idx + 1].clone();
                    if v.trim().is_empty() { None } else { Some(v) }
                } else {
                    None
                };
                return Ok(Mode::KillServer { flag });
            } else if a == "--server" || a == "--start-server" {
                let start_server = a == "--start-server";
                let mut opts = ServerOpts::default();
                // --start-server [<flag>]: 紧跟的非选项 token 作为自定义启动标记(不校验格式)
                if start_server && idx + 1 < args.len() && !args[idx + 1].starts_with('-') {
                    let v = args[idx + 1].clone();
                    if !v.trim().is_empty() {
                        opts.start_flag = Some(v);
                    }
                }
                idx += 1;
                // --config / --config=<path> / --config-<key>=<val> 只认紧跟在后面的
                while idx < args.len() {
                    let cur = args[idx].as_str();
                    if cur == "--config" {
                        let v = args
                            .get(idx + 1)
                            .ok_or_else(|| t("err.need_config_path"))?
                            .clone();
                        opts.config_path = Some(PathBuf::from(v));
                        idx += 2;
                    } else if let Some(rest) = cur.strip_prefix("--config=") {
                        opts.config_path = Some(PathBuf::from(rest));
                        idx += 1;
                    } else if let Some(kvrest) = cur.strip_prefix("--config-") {
                        let (k, v) = kvrest.split_once('=').ok_or_else(|| {
                            t_vars("err.config_key_format", kv("arg", cur.to_string()))
                        })?;
                        if k.trim().is_empty() {
                            return Err(t("err.config_key_empty"));
                        }
                        opts.overrides.push((k.to_string(), v.to_string()));
                        idx += 1;
                    } else {
                        break;
                    }
                }
                return Ok(if start_server {
                    Mode::StartServer { opts }
                } else {
                    Mode::Server { opts }
                });
            } else if a == "--ctl" {
                // --ctl [子命令...]，其后可跟 --address
                return parse_ctl(&args[idx + 1..]);
            } else {
                idx += 1;
            }
        }
        // 没有任何模式长选项 -> 默认 ctl
        parse_ctl(args)
    }
}

fn parse_ctl(args: &[String]) -> Result<Mode, String> {
    let mut address: Option<String> = None;
    let mut json = false;
    let mut no_human_fmt = false;
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--address" {
            let v = args
                .get(i + 1)
                .ok_or_else(|| t("err.need_address"))?
                .clone();
            address = Some(v);
            i += 2;
        } else if let Some(v) = a.strip_prefix("--address=") {
            address = Some(v.to_string());
            i += 1;
        } else if a == "--json" {
            // 开关：置位则往 stdout 输出 JSON（默认不输出）。与 --no-human-fmt 相互独立。
            json = true;
            i += 1;
        } else if a == "--no-human-fmt" {
            no_human_fmt = true;
            i += 1;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    Ok(Mode::Ctl { address, json, no_human_fmt, rest })
}

fn print_help() {
    use std::collections::HashMap;
    let mut vars = HashMap::new();
    vars.insert("sock".to_string(), DEFAULT_CTL_SOCK.to_string());
    let tr = |key: &str| i18n::t_vars(key, vars.clone());

    let lines = [
        tr("help.about"),
        String::new(),
        tr("help.usage"),
        tr("help.line.server"),
        tr("help.line.start_server"),
        tr("help.line.start_server_desc"),
        tr("help.line.ctl"),
        tr("help.line.ctl_alias"),
        String::new(),
        tr("help.server_params"),
        tr("help.opt.config"),
        tr("help.opt.config_key"),
        tr("help.opt.config_ex1"),
        tr("help.opt.config_ex2"),
        tr("help.opt.config_ex3"),
        String::new(),
        tr("help.client"),
        tr("help.opt.address"),
        tr("help.opt.tcp"),
        tr("help.opt.unix"),
        tr("help.opt.fd"),
        tr("help.opt.json"),
        tr("help.opt.no_human"),
        tr("help.opt.streams"),
        String::new(),
        tr("help.subcommands"),
        tr("help.sc.coin_list"),
        tr("help.sc.coin_get"),
        tr("help.sc.coin_create"),
        tr("help.sc.coin_setmain"),
        tr("help.sc.coin_update"),
        tr("help.sc.coin_delete"),
        tr("help.sc.balance"),
        tr("help.sc.add"),
        tr("help.sc.remove"),
        tr("help.sc.pay"),
        tr("help.sc.tx"),
        tr("help.sc.subscribe"),
        tr("help.sc.unsubscribe"),
        tr("help.sc.wallet_create"),
        tr("help.sc.wallet_list"),
        tr("help.sc.wallet_default"),
        tr("help.sc.wallet_remove"),
        tr("help.sc.wallet_add"),
        tr("help.sc.wallet_respond"),
        tr("help.sc.wallet_holders"),
        tr("help.sc.raw"),
        String::new(),
        tr("help.notes"),
        tr("help.note.platform"),
        tr("help.note.wid"),
        String::new(),
        tr("help.env"),
        tr("help.env.line"),
    ];
    for l in lines {
        println!("{l}");
    }
}

// ---------------- 服务端 ----------------

struct Resolved {
    config_path: PathBuf,
    cfg: Config,
}

fn resolve_config(opts: &ServerOpts) -> Result<Resolved, Box<dyn std::error::Error>> {
    let config_path = opts
        .config_path
        .clone()
        .or_else(|| std::env::var("ECONOMY_CONFIG").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| std::env::current_dir().unwrap().join("config").join("config.json"));

    let mut cfg = config::load_or_init(&config_path)?;
    for (k, v) in &opts.overrides {
        apply_override(&mut cfg, k, v)?;
    }
    cfg.validate().map_err(|e| format!("配置校验失败: {e}"))?;
    Ok(Resolved { config_path, cfg })
}

/// 把 --config-<key>=<值> 合并进配置。值优先按 JSON 解析(支持数组/对象/数字/布尔),
/// 解析失败则当作字符串。key 支持点分路径, 如 server.listeners。
fn apply_override(cfg: &mut Config, key: &str, raw: &str) -> Result<(), String> {
    let val: serde_json::Value = serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_string()));
    let mut obj = serde_json::to_value(cfg.clone()).map_err(|e| format!("配置序列化失败: {e}"))?;
    {
        let mut cursor = &mut obj;
        let parts: Vec<&str> = key.split('.').collect();
        for (i, part) in parts.iter().enumerate() {
            if i + 1 == parts.len() {
                if let Some(map) = cursor.as_object_mut() {
                    map.insert(part.to_string(), val.clone());
                } else {
                    return Err(format!("配置路径 {key} 的父级不是对象"));
                }
            } else {
                if cursor.get(*part).is_none() {
                    cursor
                        .as_object_mut()
                        .ok_or_else(|| format!("配置路径 {key} 的父级不是对象"))?
                        .insert(part.to_string(), serde_json::Value::Object(Default::default()));
                }
                cursor = cursor
                    .as_object_mut()
                    .ok_or_else(|| format!("配置路径 {key} 的父级不是对象"))?
                    .get_mut(*part)
                    .ok_or_else(|| format!("配置路径 {key} 不存在"))?;
            }
        }
    }
    *cfg = serde_json::from_value(obj).map_err(|e| format!("覆盖配置 {key} 失败: {e}"))?;
    Ok(())
}

async fn run_server(
    opts: ServerOpts,
    daemonize: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let resolved = resolve_config(&opts)?;
    let cfg = resolved.cfg;

    if daemonize {
        // 未显式给 flag 时自动生成: YYYY:MM:DDTHH:mm:ss+<pid>(不校验格式, 仅保证唯一可读)
        let opts = if opts.start_flag.is_none() {
            ServerOpts { start_flag: Some(gen_start_flag()), ..opts }
        } else {
            opts
        };
        let pid = daemon_spawn(&opts)?;
        // 父进程: 已派生出孤儿进程, 直接退出
        println!(
            "{}",
            t_vars(
                "server.started_bg",
                {
                    let mut m = HashMap::new();
                    m.insert("pid".to_string(), pid.to_string());
                    m.insert("path".to_string(), resolved.config_path.display().to_string());
                    m
                }
            )
        );
        return Ok(());
    }

    tokio::fs::create_dir_all("config").await.ok();
    tokio::fs::create_dir_all("data").await.ok();
    if let Some(parent) = resolved.config_path.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    // 默认控制 socket 目录
    tokio::fs::create_dir_all("/run/qxeco").await.ok();

    let listener_specs = server::parse_listener_specs(&cfg.effective_listeners())?;
    let default_storage = cfg.default_storage().ok_or("no default storage configured")?;
    let storage_path = default_storage.effective_path();
    info!(storage = %default_storage.kind, path = %storage_path, "creating storage backend");
    let storage = storage::create_storage(&default_storage.kind, storage_path).await?;
    if let Some(main_coin) = cfg.main_coin.as_deref() {
        if !main_coin.trim().is_empty() {
            storage.set_main_coin(main_coin).await?;
            info!(main_coin, "main coin seeded from configuration");
        }
    }

    let auth = Arc::new(AuthManager::new(cfg.auth.token.clone()));
    let bind = Arc::new(BindBus::new(&cfg.bind).map_err(|msg| format!("invalid bind configuration: {msg}"))?);
    let bound = server::bind_listeners(listener_specs).await?;
    info!(listeners = cfg.effective_listeners().len(), "qxeco server starting");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cleanup_period = Duration::from_secs((cfg.bind.code_ttl / 2).clamp(1, 30));
    let cleanup_bind = bind.clone();
    let mut cleanup_shutdown = shutdown_rx.clone();
    let cleanup_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(cleanup_period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => cleanup_bind.cleanup(),
                _ = cleanup_shutdown.changed() => break,
            }
        }
    });

    let state = AppState::new(storage, bind, auth, cfg.join.clone());
    let signal_shutdown = shutdown_tx.clone();
    let signal_task = tokio::spawn(async move {
        server::shutdown_signal().await;
        let _ = signal_shutdown.send(true);
    });

    server::serve_bound(bound, state, shutdown_rx).await;
    let _ = signal_task.await;
    let _ = cleanup_task.await;
    drop(shutdown_tx);
    warn!("qxeco server exited");
    Ok(())
}

/// 以孤儿进程方式在后台重新启动自身: 重新 spawn 一个 `qxeco --server ...` 子进程,
/// 标准IO 全部重定向到空设备(Unix 为 /dev/null, Windows 为 NUL), 随后本进程直接退出。
/// 父进程退出后子进程被 init(PID 1) 收养成为孤儿进程。
///
/// 注意: 这里 spawn 出来的子进程跑的是 `--server`, 而 `--server`(run_server) 本身
/// 永远是纯前台逻辑, 不做任何 fork/setsid。脱离终端的动作只发生在本函数(spawn 时),
/// 因此 `--server` 前台启动的行为完全不受影响。
///
/// "彻底脱离控制终端"按平台用各自的原生机制(cfg 隔离):
///   - Unix:    pre_exec 里调 rustix::process::setsid()(Linux 走 linux_raw 直发 syscall,
///              纯 Rust 不链 libc) 成为新会话首进程, 彻底不继承控制终端;
///              再配合 process_group(0) 双保险。
///   - Windows: DETACHED_PROCESS 让子进程不继承父控制台(等价 setsid 的精神),
///              CREATE_NEW_PROCESS_GROUP 隔离 Ctrl+C 广播, CREATE_NO_WINDOW 不弹窗。
fn daemon_spawn(opts: &ServerOpts) -> Result<u32, Box<dyn std::error::Error>> {
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe()?;

    let mut cmd = Command::new(&exe);
    cmd.arg("--server");
    // 透传本次启动的服务端参数, 保证后台进程与前台行为一致
    if let Some(ref p) = opts.config_path {
        cmd.arg(format!("--config={}", p.display()));
    }
    for (k, v) in &opts.overrides {
        cmd.arg(format!("--config-{}={}", k, v));
    }
    // 注入启动标记: 后台子进程带 --start-flag=<flag>, 供 --kill-server 精确识别。
    // 子进程跑 --server(非 --start-server), 不会再生成新 flag, 只沿用此注入值。
    if let Some(ref f) = opts.start_flag {
        cmd.arg(format!("--start-flag={}", f));
    }
    // 标准IO 全部丢弃: Stdio::null() 在 Unix 走 /dev/null, Windows 走 NUL
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Ok(cwd) = std::env::current_dir() {
        cmd.current_dir(cwd);
    }

    // 平台级彻底脱离控制终端
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 新进程组: 终端关闭时的 SIGHUP 只发给前台进程组, 不会波及后台服务
        cmd.process_group(0);
        // setsid(): fork 后、exec 前在子进程内执行, 成为新会话首进程, 彻底脱离控制终端。
        // 这是 unsafe 的 pre_exec, 只在子进程里跑, 不影响父进程; 且此处仅调用 async-signal-safe
        // 的 setsid(2), 符合 pre_exec 的约束。
        //
        // 用 rustix 封装 (Linux 上走 linux_raw 后端直发 syscall, 纯 Rust 不链 libc),
        // 免去手写 asm。
        //
        // 注意: 在部分受限环境(容器/沙盒/某些 seccomp 配置)下 setsid(2) 会被拒绝,
        // 返回 EPERM(Operation not permitted)。此时不应让整个 spawn 失败 ——
        // 进程组隔离已由上面的 process_group(0) 保证, setsid 只是额外的会话隔离,
        // 降级为"忽略失败"继续启动, 子进程仍可正常提供服务。
        // EPERM 在 Linux/POSIX 上恒为 1, 这里硬编码以免为单个常量引入 libc 直接依赖。
        const EPERM: i32 = 1;
        unsafe {
            cmd.pre_exec(|| {
                match rustix::process::setsid() {
                    Ok(_) => Ok(()),
                    Err(err) if err.raw_os_error() == EPERM => {
                        // 受限环境: 放弃 setsid, 但不阻断启动
                        Ok(())
                    }
                    Err(err) => Err(std::io::Error::from_raw_os_error(err.raw_os_error())),
                }
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // DETACHED_PROCESS: 子进程不继承父控制台(等价 Unix setsid 脱离 tty 的精神)
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    let child = cmd.spawn()?;
    Ok(child.id())
}

// ---------------- 启动标记 / 关停 ----------------

const START_FLAG_PREFIX: &str = "--start-flag=";

/// 自动生成启动标记: YYYY:MM:DDTHH:mm:ss+<pid>。仅用于唯一标识本次后台启动, 不校验格式。
fn gen_start_flag() -> String {
    use chrono::Local;
    let ts = Local::now().format("%Y:%m:%dT%H:%M:%S");
    format!("{}+{}", ts, std::process::id())
}

/// 取进程的可执行文件名(Linux: readlink /proc/<pid>/exe), 作为 name() 的兜底。
/// name() 在 Linux 取 /proc/<pid>/comm, 会被 prctl/线程名改写, 且截断到 15 字符, 不可靠。
#[cfg(target_os = "linux")]
fn exe_basename(pid: u32) -> Option<String> {
    let p = format!("/proc/{}/exe", pid);
    std::fs::read_link(&p).ok().and_then(|pb| {
        pb.file_name().map(|n| n.to_string_lossy().into_owned())
    })
}

#[cfg(not(target_os = "linux"))]
fn exe_basename(_pid: u32) -> Option<String> {
    None
}

/// 判定某进程是不是"本工具启动的 qxeco 服务端"。
/// 唯一权威判据是 argv 里的 --start-flag=<flag>(由 --start-server 亲自注入, 不会与外部进程相撞);
/// 进程名只用于日志/提示, 不作为拦截条件 —— comm 会被线程名改写且截断 15 字符, 拿它当硬闸会漏杀。
fn proc_identity(pid: u32, proc_: &sysinfo::Process) -> (bool, Option<String>) {
    let cmd = proc_.cmd();
    let args: Vec<&str> = cmd.iter().filter_map(|a| a.to_str()).collect();
    let flag = args.iter().find_map(|a| a.strip_prefix(START_FLAG_PREFIX)).map(|s| s.to_string());
    let name = proc_.name().to_string_lossy().into_owned();
    let exe = exe_basename(pid);
    let looks_ours = name.contains("qxeco")
        || exe.as_deref().is_some_and(|e| e.contains("qxeco"))
        || args.first().is_some_and(|a0| a0.contains("qxeco"));
    (looks_ours, flag.filter(|f| !f.is_empty()))
}

/// 枚举当前机器上带 --start-flag= 的服务端进程, 返回 (pid, flag)。
/// flag 为不透明标识: 本工具只做透传与展示, 不解析其格式、不校验其中的 pid。
/// 无 --start-flag 的进程(systemd/手动启动/前台)一律忽略, 不会被误杀。
fn find_start_flagged() -> Vec<(u32, String)> {
    use sysinfo::{ProcessesToUpdate, System};
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let mut out = Vec::new();
    for (pid, proc_) in sys.processes() {
        let (_ours, flag) = proc_identity(pid.as_u32(), proc_);
        if let Some(f) = flag {
            out.push((pid.as_u32(), f));
        }
    }
    out
}

/// 诊断用: 枚举"看起来像 qxeco 但没被识别"的进程, 用于在 kill_none 时给出可操作的提示,
/// 而不是只甩一句 server.kill_none 让人猜。
fn find_qxeco_like_unmatched() -> Vec<(u32, String)> {
    use sysinfo::{ProcessesToUpdate, System};
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let mut out = Vec::new();
    for (pid, proc_) in sys.processes() {
        let (ours, flag) = proc_identity(pid.as_u32(), proc_);
        if ours && flag.is_none() {
            let name = proc_.name().to_string_lossy().into_owned();
            out.push((pid.as_u32(), name));
        }
    }
    out
}

/// 按 pid 杀进程。sysinfo 0.32: Process::kill() -> bool (SIGKILL/TerminateProcess 强杀)。
fn kill_pid(pid: u32) -> bool {
    use sysinfo::{Pid, ProcessesToUpdate, System};
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    sys.process(Pid::from_u32(pid)).map(|p| p.kill()).unwrap_or(false)
}

/// --kill-server [<flag>] 处理。所有“正常”路径退出码均为 0(含未找到/多实例), 不用 1。
fn run_kill_server(flag: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
    let found = find_start_flagged();
    if let Some(want) = flag {
        // 精确模式: 杀指定 flag 的进程; 找不到也当成功(幂等), 退出码 0
        let hits: Vec<_> = found.iter().filter(|(_, f)| f == &want).collect();
        if hits.is_empty() {
            eprintln!("{}", t_vars("server.kill_not_found", kv("flag", want)));
            return Ok(());
        }
        let mut killed = 0;
        for (pid, _) in hits {
            if kill_pid(*pid) {
                killed += 1;
            }
        }
        eprintln!("{}", t_vars("server.killed", {
            let mut m = HashMap::new();
            m.insert("flag".to_string(), want);
            m.insert("n".to_string(), killed.to_string());
            m
        }));
        return Ok(());
    }
    // 无 flag: 自动模式 —— 只有一个就杀; 多个则列清单(含 pid 与 flag)让用户自己挑; 零个给诊断。
    match found.len() {
        0 => {
            eprintln!("{}", t("server.kill_none"));
            // 诊断: 若存在看起来像 qxeco 的服务端但没带 --start-flag, 说明是 systemd/手动/前台启动的,
            // 按设计不自动杀, 但把 pid 告诉用户, 免得只剩一句 kill_none 无从下手。
            let like = find_qxeco_like_unmatched();
            if !like.is_empty() {
                let mut list = String::new();
                for (pid, n) in &like {
                    list.push_str(&format!("  pid {}  ({})\n", pid, n));
                }
                eprintln!("{}", t_vars("server.kill_hint_unflagged", kv("list", list)));
            }
            Ok(())
        }
        1 => {
            let (pid, f) = &found[0];
            if kill_pid(*pid) {
                eprintln!("{}", t_vars("server.killed", {
                    let mut m = HashMap::new();
                    m.insert("flag".to_string(), f.clone());
                    m.insert("n".to_string(), "1".to_string());
                    m
                }));
            } else {
                eprintln!("{}", t_vars("server.kill_failed", kv("pid", pid.to_string())));
            }
            Ok(())
        }
        _ => {
            // 多实例: 只列清单+退出, 不擅自选择。flag 是不透明串, 原样回显供 --kill-server <flag> 复用。
            let mut list = String::new();
            for (pid, f) in &found {
                list.push_str(&format!("  pid {}\t{}\n", pid, f));
            }
            eprintln!("{}", t_vars("server.kill_multi", kv("list", list)));
            Ok(())
        }
    }
}

// ---------------- 控制客户端 ----------------

async fn run_ctl(
    address: Option<String>,
    json: bool,
    no_human_fmt: bool,
    rest: Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    if rest.is_empty() {
        eprintln!("{}", t("ctl.missing_subcommand"));
        std::process::exit(2);
    }
    let addr = address.unwrap_or_else(|| DEFAULT_CTL_SOCK.to_string());
    let (method, params) = build_request(&rest)?;
    let token = read_token_from_default_config();
    let resp = ctl_call(&addr, token.as_deref(), Some("test-platform"), &method, params).await?;

    // 双流 + 两个独立开关：
    // - JSON      走 stdout，仅 --json 置位时输出（默认不出 JSON）。
    // - 人类可读  走 stderr，默认输出；--no-human-fmt 置位则关闭。
    // 两者互不干扰：可只要人类可读（默认）、只要 JSON（--json --no-human-fmt）、或都要（--json）。
    if json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
    }
    if !no_human_fmt {
        let renderer = output::Renderer::stderr();
        eprint!("{}", renderer.render_response(&resp, false));
    }
    Ok(())
}

/// 把 ctl 子命令映射为 (action, data)
// ============================================================
//  k=v 参数引擎（全体子命令统一：顺序无关、完整字段名）
// ------------------------------------------------------------
//  设计：
//    - 一切参数写成 key=value，位置无所谓
//    - 键名即 RPC 字段名（camelCase/snake_case 按服务端实际拼写）
//    - 点路径写嵌套对象：name.en_US=Star  -> {"name":{"en_US":"Star"}}
//                       name.en_US=A name.zh_CN=B -> 自动聚合成一个 map
//    - 布尔：flag       -> true
//            flag=true  / false / 1 / 0 / yes / no / on / off
//    - 数字：自动按 i64 / u8 解析（按字段类型表）
//    - 纯 positional（无 '='）仅在 positional 白名单内接受，其余报错并提示拼写
//    - 重复键：后写覆盖前写（不报错，便于脚本里 -- 覆盖默认值）
// ============================================================

/// 值类型提示：决定 k=v 解析成什么 JSON 类型
#[derive(Clone, Copy)]
enum Ty {
    Str,
    Int,
    U8,
    Bool,
}

/// 各子命令的字段类型表。未列出的键一律按 Str 处理。
/// 点路径子键（name.en_US）继承父键的类型语义：父为 Map 时子恒为 Str。
fn field_types(sub: &str) -> &'static [(&'static str, Ty)] {
    const COIN_CREATE: &[(&str, Ty)] = &[
        ("id", Ty::Str),
        ("symbol", Ty::Str),
        ("decimals", Ty::U8),
        // display_names / description 用点路径: name.en_US= description.zh_CN=
    ];
    const COIN_UPDATE: &[(&str, Ty)] = &[
        ("id", Ty::Str),
        ("new_id", Ty::Str),
        ("symbol", Ty::Str),
        ("decimals", Ty::U8),
    ];
    const WALLET_CREATE: &[(&str, Ty)] = &[
        ("wallet_id", Ty::Str),
        ("platform_uid", Ty::Str),
        ("platform_id", Ty::Str),
        ("is_default", Ty::Bool),
    ];
    const WALLET_ADD: &[(&str, Ty)] = &[
        ("platform_uid", Ty::Str),
        ("wallet_id", Ty::Str),
        ("platform_id", Ty::Str),
    ];
    const WALLET_RESPOND: &[(&str, Ty)] = &[
        ("code", Ty::Str),
        ("platform_uid", Ty::Str),
        ("wallet_id", Ty::Str),
        ("username", Ty::Str),
        ("nickname", Ty::Str),
        ("platform_id", Ty::Str),
    ];
    const AMT: &[(&str, Ty)] = &[
        ("wallet_id", Ty::Str),
        ("amount", Ty::Int),
        ("coin", Ty::Str),
    ];
    const PAY: &[(&str, Ty)] = &[
        ("wallet_id", Ty::Str),
        ("to", Ty::Str),
        ("amount", Ty::Int),
        ("coin", Ty::Str),
    ];
    const TX: &[(&str, Ty)] = &[
        ("wallet_id", Ty::Str),
        ("coin", Ty::Str),
        ("limit", Ty::Int),
    ];
    match sub {
        "coin.create" => COIN_CREATE,
        "coin.update" => COIN_UPDATE,
        "wallet.create" => WALLET_CREATE,
        "wallet.add" => WALLET_ADD,
        "wallet.respond" => WALLET_RESPOND,
        "add" => AMT,
        "remove" => AMT,
        "pay" => PAY,
        "tx" => TX,
        _ => &[],
    }
}

/// 这些键接受"点路径"写法（k.subkey=v 聚合成 map）
const MAP_KEYS: &[&str] = &["name", "description"];

fn lookup_ty(sub: &str, key: &str) -> Ty {
    field_types(sub)
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, t)| *t)
        .unwrap_or(Ty::Str)
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "y" | "on" => Some(true),
        "false" | "0" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

fn coerce(sub: &str, key: &str, raw: &str) -> Result<serde_json::Value, String> {
    // 注意: bad 必须返回 String(而非 Result)。它被用在 map_err(|_| bad(..))
    // 与 ok_or_else(|| bad(..)) 中, 这两个组合子期待闭包返回“错误类型本身”。
    // 若返回 Result, 表达式会变成 Result<_, Result<_, String>>, ? 无法把内层
    // Result 转成 String(E0277)。
    let bad = |want: &str| -> String {
        t_vars(
            "err.kv_type",
            {
                let mut m = std::collections::HashMap::<String, String>::new();
                m.insert("sub".to_string(), sub.to_string());
                m.insert("key".to_string(), key.to_string());
                m.insert("want".to_string(), want.to_string());
                m.insert("val".to_string(), raw.to_string());
                m
            },
        )
    };
    Ok(match lookup_ty(sub, key) {
        Ty::Str => serde_json::Value::String(raw.to_string()),
        Ty::Int => serde_json::Value::Number(
            serde_json::Number::from(raw.parse::<i64>().map_err(|_| bad("整数"))?),
        ),
        Ty::U8 => {
            let n = raw.parse::<u8>().map_err(|_| bad("0-255 整数"))?;
            serde_json::Value::Number(serde_json::Number::from(n))
        }
        Ty::Bool => serde_json::Value::Bool(
            parse_bool(raw).ok_or_else(|| bad("布尔(true/false)"))?,
        ),
    })
}

/// 把 k=v 序列解析成 JSON Object。
/// positional 白名单：这些键允许用裸值（无 '='）按声明顺序补齐。
fn parse_kv(
    sub: &str,
    args: &[String],
    positional: &[&str],
) -> Result<serde_json::Value, String> {
    use serde_json::Value;
    let mut obj = serde_json::Map::new();
    let mut pos_i = 0usize;
    for tok in args {
        if tok == "--" {
            continue;
        }
        if let Some(eq) = tok.find('=') {
            let (k, v) = (&tok[..eq], &tok[eq + 1..]);
            if k.is_empty() {
                return Err(t("err.kv_empty_key"));
            }
            // 点路径: name.en_US=Star -> obj["name"]["en_US"]="Star"
            if let Some(dot) = k.find('.') {
                let (parent, child) = (&k[..dot], &k[dot + 1..]);
                if !MAP_KEYS.contains(&parent) {
                    return Err(t_vars(
                        "err.kv_bad_dot",
                        {
                            let mut m = std::collections::HashMap::new();
                            m.insert("key".to_string(), k.to_string());
                            m.insert("parent".to_string(), parent.to_string());
                            m
                        },
                    ));
                }
                if child.is_empty() {
                    return Err(t("err.kv_empty_key"));
                }
                let entry = obj
                    .entry(parent.to_string())
                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
                match entry {
                    Value::Object(map) => {
                        map.insert(child.to_string(), Value::String(v.to_string()));
                    }
                    _ => return Err(t_vars("err.kv_not_map", kv("key", parent.to_string()))),
                }
            } else {
                obj.insert(k.to_string(), coerce(sub, k, v)?);
            }
        } else if tok.starts_with('-') {
            return Err(t_vars(
                "err.kv_unknown_flag",
                {
                    let mut m = std::collections::HashMap::new();
                    m.insert("flag".to_string(), tok.clone());
                    m.insert("hint".to_string(), "参数已统一为 k=v 形式，例如 platform_uid=xxx".to_string());
                    m
                },
            ));
        } else {
            // 裸位置值：仅在白名单内按顺序接受
            if pos_i >= positional.len() {
                return Err(t_vars(
                    "err.kv_unexpected_pos",
                    {
                        let mut m = std::collections::HashMap::new();
                        m.insert("val".to_string(), tok.clone());
                        m.insert(
                            "want".to_string(),
                            format!("{}=", positional.join("= ... ")),
                        );
                        m
                    },
                ));
            }
            let key = positional[pos_i];
            pos_i += 1;
            let val = coerce(sub, key, tok)?;
            obj.insert(key.to_string(), val);
        }
    }
    Ok(Value::Object(obj))
}

/// 必填校验：缺哪个报哪个，一次报全
fn require(obj: &serde_json::Value, fields: &[&str]) -> Result<(), String> {
    let missing: Vec<&str> = fields
        .iter()
        .filter(|f| {
            obj.get(**f)
                .map(|v| match v {
                    serde_json::Value::String(s) => s.trim().is_empty(),
                    _ => false,
                })
                .unwrap_or(true)
        })
        .cloned()
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(t_vars(
            "err.kv_missing",
            {
                let mut m = std::collections::HashMap::new();
                m.insert("fields".to_string(), missing.join(", "));
                m.insert("example".to_string(), format!("{}=...", missing[0]));
                m
            },
        ))
    }
}

fn build_request(args: &[String]) -> Result<(String, serde_json::Value), String> {
    use serde_json::Value;
    let (cmd, rest) = args.split_first().ok_or("缺少子命令")?;
    let s = |v: &Value| v.as_str().map(|x| x.to_string());

    match cmd.as_str() {
        "raw" => {
            let raw = rest.first().ok_or_else(|| t("ctl.need_json"))?;
            let v: Value = serde_json::from_str(raw)
                .map_err(|e| t_vars("ctl.raw_parse", kv("err", e.to_string())))?;
            let method = v.get("action").or_else(|| v.get("method")).and_then(s)
                .ok_or_else(|| t("ctl.raw_missing_action"))?;
            let data = v.get("data").or_else(|| v.get("params")).cloned().unwrap_or(Value::Object(Default::default()));
            Ok((method, data))
        }

        // ---------- coin ----------
        "coin" => {
            let (sub, r) = rest.split_first().ok_or_else(|| t("ctl.coin_need_sub"))?;
            match sub.as_str() {
                "list" => Ok(("coin.list".into(), Value::Object(Default::default()))),
                "get" => {
                    let m = parse_kv("coin.get", r, &["id"])?;
                    require(&m, &["id"])?;
                    Ok(("coin.get".into(), m))
                }
                "create" => {
                    // 裸值兼容顺序: id symbol decimals
                    let m = parse_kv("coin.create", r, &["id", "symbol", "decimals"])?;
                    require(&m, &["id"])?;
                    Ok(("coin.create".into(), m))
                }
                "set-main" => {
                    let m = parse_kv("coin.set_main", r, &["id"])?;
                    require(&m, &["id"])?;
                    Ok(("coin.set_main".into(), m))
                }
                "update" => {
                    let m = parse_kv("coin.update", r, &["id"])?;
                    require(&m, &["id"])?;
                    Ok(("coin.update".into(), m))
                }
                "delete" => {
                    let m = parse_kv("coin.delete", r, &["id"])?;
                    require(&m, &["id"])?;
                    Ok(("coin.delete".into(), m))
                }
                other => Err(t_vars("err.unknown_subcommand", kv("cmd", format!("coin {other}")))),
            }
        }

        // ---------- wallet ----------
        "wallet" => {
            let (sub, r) = rest.split_first().ok_or_else(|| {
                "wallet 需要子命令 (create|list|default|remove|add|respond|holders)".to_string()
            })?;
            match sub.as_str() {
                "create" => {
                    let m = parse_kv("wallet.create", r, &["wallet_id", "platform_uid"])?;
                    require(&m, &["platform_uid"])?;
                    Ok(("wallet.create".into(), m))
                }
                "list" => {
                    let m = parse_kv("wallet.list", r, &[])?;
                    Ok(("wallet.list".into(), m))
                }
                "default" => {
                    let m = parse_kv("wallet.default", r, &["wallet_id"])?;
                    require(&m, &["wallet_id"])?;
                    Ok(("wallet.default".into(), m))
                }
                "remove" => {
                    let m = parse_kv("wallet.remove", r, &["wallet_id"])?;
                    Ok(("wallet.remove".into(), m))
                }
                "add" => {
                    let m = parse_kv("wallet.add", r, &["platform_uid", "wallet_id"])?;
                    require(&m, &["platform_uid"])?;
                    Ok(("wallet.add".into(), m))
                }
                "respond" => {
                    let m = parse_kv("wallet.respond", r, &["code", "platform_uid", "wallet_id"])?;
                    require(&m, &["code", "platform_uid", "wallet_id"])?;
                    Ok(("wallet.respond".into(), m))
                }
                "holders" => {
                    let m = parse_kv("wallet.holders", r, &["wallet_id"])?;
                    require(&m, &["wallet_id"])?;
                    Ok(("wallet.holders".into(), m))
                }
                other => Err(t_vars("err.unknown_subcommand", kv("cmd", format!("wallet {other}")))),
            }
        }

        // ---------- 顶层动作 ----------
        "balance" => {
            let m = parse_kv("balance", rest, &["wallet_id", "coin"])?;
            require(&m, &["wallet_id"])?;
            Ok(("wallet.balance".into(), m))
        }
        "add" => {
            let m = parse_kv("add", rest, &["wallet_id", "amount", "coin"])?;
            require(&m, &["wallet_id", "amount"])?;
            Ok(("add".into(), m))
        }
        "remove" => {
            let m = parse_kv("remove", rest, &["wallet_id", "amount", "coin"])?;
            require(&m, &["wallet_id", "amount"])?;
            Ok(("remove".into(), m))
        }
        "pay" => {
            let m = parse_kv("pay", rest, &["wallet_id", "to", "amount", "coin"])?;
            require(&m, &["wallet_id", "to", "amount"])?;
            Ok(("pay".into(), m))
        }
        "tx" => {
            let m = parse_kv("tx", rest, &["wallet_id", "coin", "limit"])?;
            require(&m, &["wallet_id"])?;
            Ok(("transaction.list".into(), m))
        }
        "subscribe" => {
            let m = parse_kv("subscribe", rest, &["wallet_id"])?;
            require(&m, &["wallet_id"])?;
            // event_types 支持重复或逗号分隔: event_types=a,b
            let evs: Vec<String> = m.get("event_types")
                .and_then(|v| s(v))
                .map(|x| x.split(',').filter(|p| !p.is_empty()).map(|p| p.to_string()).collect())
                .unwrap_or_default();
            let mut o = m;
            if !evs.is_empty() {
                o["event_types"] = serde_json::Value::Array(evs.into_iter().map(serde_json::Value::String).collect());
            }
            Ok(("wallet.subscribe".into(), o))
        }
        "unsubscribe" => {
            let m = parse_kv("unsubscribe", rest, &["wallet_id"])?;
            require(&m, &["wallet_id"])?;
            Ok(("wallet.unsubscribe".into(), m))
        }
        "bind" => {
            let (_sub, _r) = rest.split_first().ok_or_else(|| t("ctl.bind_need_sub"))?;
            Err(t_vars("err.unknown_subcommand", kv("cmd", "bind".to_string())))
        }
        other => Err(t_vars("err.unknown_subcommand", kv("cmd", other.to_string()))),
    }
}

/// 尝试从默认/环境变量配置里读 token, 便于 ctl 免手动传 token
fn read_token_from_default_config() -> Option<String> {
    let path = std::env::var("ECONOMY_CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let cwd = std::env::current_dir().ok()?;
            Some(cwd.join("config").join("config.json"))
        })?;
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    match v.get("auth").and_then(|a| a.get("token")).and_then(|t| t.as_str()) {
        // 非空 => 用这个 token；显式空串 => 认证关闭，返回 None（ctl 不带 Authorization 头）
        Some(t) if !t.trim().is_empty() => Some(t.trim().to_string()),
        _ => None,
    }
}

/// 解析 --address:
/// - `fd:N`        -> 复用已连接的 fd N(在其上直接跑 WS)
/// - `unix:/path` / `unix:///path` -> UDS
/// - `host:port`   -> TCP
fn resolve_target(addr: &str) -> Result<server::ClientTarget, String> {
    if let Some(rest) = addr.strip_prefix("fd:") {
        let fd = rest
            .parse::<i32>()
            .map_err(|_| format!("--address fd: 后必须跟非负整数文件描述符, 如 fd:3,  got {addr:?}"))?;
        if fd < 0 {
            return Err(format!("--address fd 不能为负数: {addr}"));
        }
        return Ok(server::ClientTarget::Fd(fd));
    }
    if let Some(rest) = addr.strip_prefix("unix:") {
        let path = rest.trim_start_matches('/');
        Ok(server::ClientTarget::Unix(PathBuf::from(format!(
            "/{path}"
        ))))
    } else if addr.starts_with('/') {
        // 裸路径（无 unix: 前缀）按 Unix socket 处理，
        // 与 DEFAULT_CTL_SOCK=/run/qxeco/control.sock 及默认 UDS 监听对齐，
        // 避免被误当 TCP 造成 WS 握手 "HTTP format error"。
        Ok(server::ClientTarget::Unix(PathBuf::from(addr)))
    } else {
        Ok(server::ClientTarget::Tcp(addr.to_string()))
    }
}

async fn ctl_call(
    address: &str,
    token: Option<&str>,
    platform_id: Option<&str>,
    action: &str,
    data: serde_json::Value,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let target = resolve_target(address)?;
    let id = uuid::Uuid::new_v4().to_string();
    let req = serde_json::json!({
        "api_version": "1.0",
        "action": action,
        "data": data,
        "id": id,
    });
    let resp = server::client_request(target, token, platform_id, &req.to_string())
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e.to_string().into() })?;
    Ok(resp)
}
