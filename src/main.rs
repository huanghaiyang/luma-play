mod app;
mod audio;
mod capture;
mod gpu_convert;
mod gui;
mod h264;
mod hw_encode;
mod input;
mod keymap;
mod library;
mod models;
mod protocol;
mod recorder;
mod server;
mod winutil;
mod wol;

use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use app::AppState;
use models::{APP_NAME, APP_VERSION};

struct Cli {
    headless: bool,
    port: Option<u16>,
    data_dir: Option<PathBuf>,
    wol_mac: Option<String>,
    wol_broadcast: Option<String>,
    wol_port: Option<u16>,
    wol_password: Option<String>,
    wol_list: bool,
    help: bool,
    version: bool,
}

fn parse_cli() -> Result<Cli, String> {
    let mut cli = Cli {
        headless: false,
        port: None,
        data_dir: None,
        wol_mac: None,
        wol_broadcast: None,
        wol_port: None,
        wol_password: None,
        wol_list: false,
        help: false,
        version: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--headless" | "--no-gui" => cli.headless = true,
            "-h" | "--help" => cli.help = true,
            "-V" | "--version" => cli.version = true,
            "--port" | "-p" => {
                let v = args.next().ok_or_else(|| "--port 需要一个端口号".to_string())?;
                cli.port = Some(v.parse::<u16>().map_err(|_| format!("无效端口：{v}"))?);
            }
            "--data-dir" => {
                let v = args.next().ok_or_else(|| "--data-dir 需要一个目录路径".to_string())?;
                cli.data_dir = Some(PathBuf::from(v));
            }
            "--wol" => {
                let v = args.next().ok_or_else(|| "--wol 需要一个目标 MAC 地址".to_string())?;
                cli.wol_mac = Some(v);
            }
            "--wol-broadcast" => {
                let v = args.next().ok_or_else(|| "--wol-broadcast 需要一个 IPv4 广播地址".to_string())?;
                cli.wol_broadcast = Some(v);
            }
            "--wol-port" => {
                let v = args.next().ok_or_else(|| "--wol-port 需要一个端口号".to_string())?;
                cli.wol_port = Some(v.parse::<u16>().map_err(|_| format!("无效端口：{v}"))?);
            }
            "--wol-password" => {
                let v = args.next().ok_or_else(|| "--wol-password 需要 SecureOn 密码".to_string())?;
                cli.wol_password = Some(v);
            }
            "--wol-list" => cli.wol_list = true,
            other if other.starts_with("--port=") => {
                let v = &other["--port=".len()..];
                cli.port = Some(v.parse::<u16>().map_err(|_| format!("无效端口：{v}"))?);
            }
            other if other.starts_with("--data-dir=") => {
                cli.data_dir = Some(PathBuf::from(&other["--data-dir=".len()..]));
            }
            other if other.starts_with("--wol=") => {
                cli.wol_mac = Some(other["--wol=".len()..].to_string());
            }
            other if other.starts_with("--wol-broadcast=") => {
                cli.wol_broadcast = Some(other["--wol-broadcast=".len()..].to_string());
            }
            other if other.starts_with("--wol-port=") => {
                let v = &other["--wol-port=".len()..];
                cli.wol_port = Some(v.parse::<u16>().map_err(|_| format!("无效端口：{v}"))?);
            }
            other if other.starts_with("--wol-password=") => {
                cli.wol_password = Some(other["--wol-password=".len()..].to_string());
            }
            other => return Err(format!("未知参数：{other}（使用 --help 查看帮助）")),
        }
    }
    Ok(cli)
}

fn print_help() {
    println!(
        "{APP_NAME} v{APP_VERSION} — 局域网浏览器串流游戏启动器\n\n\
用法: LumaPlay [选项]\n\n\
选项:\n  \
  --headless, --no-gui     仅启动后台串流服务（无桌面窗口）\n  \
  -p, --port <端口>        指定 HTTP/WebSocket 端口（默认读取设置，首次为 8765）\n  \
  --data-dir <目录>        指定数据目录（游戏库、设置、封面；默认在程序旁的 data 目录）\n  \
  --wol <MAC>              发送网络唤醒魔术包后退出（如 AA:BB:CC:DD:EE:FF）\n  \
  --wol-broadcast <IPv4>   配合 --wol 指定广播地址（默认 255.255.255.255）\n  \
  --wol-port <端口>        配合 --wol 指定 UDP 端口（默认 9）\n  \
  --wol-password <密码>    配合 --wol 附加 4/6 字节 SecureOn 密码（十六进制）\n  \
  --wol-list               列出本机网卡的 MAC、IPv4 与广播地址\n  \
  -h, --help               显示此帮助\n  \
  -V, --version            显示版本\n\n\
环境变量:\n  \
  LUMAPLAY_DATA_DIR        同 --data-dir\n  \
  LUMAPLAY_DRY_RUN_INPUT=1 测试用：不真正注入键鼠，仅统计输入\n  \
  RUST_LOG                  日志过滤（如 info、lumaplay=debug）"
    );
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("lumaplay=info,warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .try_init();
}

fn main() {
    winutil::enable_dpi_awareness();
    init_logging();

    let cli = match parse_cli() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("错误：{e}");
            std::process::exit(2);
        }
    };
    if cli.help {
        print_help();
        return;
    }
    if cli.version {
        println!("{APP_NAME} {APP_VERSION}");
        return;
    }
    if cli.wol_list {
        println!("{}", wol::format_adapter_list(&wol::local_adapters()));
        if cli.wol_mac.is_none() {
            return;
        }
    }
    if let Some(mac) = cli.wol_mac.as_deref() {
        match wol::run_cli_wake(
            mac,
            cli.wol_broadcast.as_deref(),
            cli.wol_port,
            cli.wol_password.as_deref(),
        ) {
            Ok(summary) => {
                println!("{summary}");
                return;
            }
            Err(e) => {
                eprintln!("错误：{e}");
                std::process::exit(2);
            }
        }
    }

    let data_dir = library::resolve_data_dir(cli.data_dir.clone());
    if let Err(e) = library::ensure_dirs(&data_dir) {
        eprintln!("无法创建数据目录 {}：{e}", data_dir.display());
        std::process::exit(1);
    }
    tracing::info!("data dir: {}", data_dir.display());

    let state = AppState::new(data_dir.clone(), cli.port);
    let requested_port = cli
        .port
        .or(state.cli_port_override)
        .unwrap_or_else(|| state.settings.read().port);

    let (ready_tx, ready_rx) = mpsc::channel::<Result<u16, String>>();
    server::spawn_backend(state.clone(), requested_port, ready_tx);

    let actual_port = match ready_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(port)) => port,
        Ok(Err(e)) => {
            eprintln!("启动串流服务失败：{e}");
            state.capture.shutdown();
            std::process::exit(1);
        }
        Err(_) => {
            eprintln!("等待串流服务启动超时");
            state.capture.shutdown();
            std::process::exit(1);
        }
    };

    if cli.headless {
        let code = state.pairing_code.read().clone();
        let urls = state.urls();
        println!("{APP_NAME} v{APP_VERSION} (headless)");
        println!("Pairing code: {code}");
        for u in &urls {
            println!("LAN URL: {u}");
        }
        println!("Data dir: {}", data_dir.display());
        let _ = std::io::stdout().flush();
        loop {
            std::thread::park();
        }
    } else {
        if let Err(e) = gui::run(state.clone(), actual_port) {
            eprintln!("启动器界面异常退出：{e}");
        }
        // Never leave a pause-on-disconnect game frozen after the launcher itself exits.
        state.resume_paused_for_shutdown();
        state.capture.shutdown();
        state.input.on_client_disconnect();
        // Give background threads a brief moment to release capture resources.
        std::thread::sleep(Duration::from_millis(120));
    }
}