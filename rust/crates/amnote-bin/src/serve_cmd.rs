//! `amnote-core serve` 服务端入口子命令：解析参数、合并环境变量、定位静态资源并调用 `core_server::run_server`。

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use clap::{ArgAction, Parser};
use core_server::ServerConfig;

use crate::common::{abs_path, expand_tilde, support_dir, EXIT_OK, EXIT_USAGE};

/// `amnote-core serve` 命令行参数（与 `src/portal_server.py` 兼容，另补 `--resources-dir` / `--port-from` / `--port-to`）。
#[derive(Debug, Parser)]
#[command(
    name = "amnote-core serve",
    about = "启动 AM·Note 本机门户 HTTP 服务",
    disable_version_flag = true
)]
pub struct ServeArgs {
    /// 笔记本文件夹根路径（可重复传入多次以挂载多本；未传时回落 `AMNOTE_VAULT`）
    #[arg(long = "root", value_name = "DIR", action = ArgAction::Append)]
    pub roots: Vec<PathBuf>,

    /// 口令文件路径（默认读取 `AMN_TOKEN_FILE`，否则落在 `<support-dir>/portal.token`）
    #[arg(long = "token-file", value_name = "FILE")]
    pub token_file: Option<PathBuf>,

    /// 支撑目录（个人资料、端口文件、口令默认落点；默认读取 `AMNOTE_SUPPORT_DIR`）
    #[arg(long = "support-dir", value_name = "DIR")]
    pub support_dir: Option<PathBuf>,

    /// 笔记本列表持久化文件路径（仅传入时落盘 `notebooks.json`）
    #[arg(long = "notebooks-file", value_name = "FILE")]
    pub notebooks_file: Option<PathBuf>,

    /// 静态资源与模板目录（包含 `template.html`、`locales/`、`agent/` 等）
    #[arg(long = "resources-dir", value_name = "DIR")]
    pub resources_dir: Option<PathBuf>,

    /// 显式覆盖监听端口段起点（需与 `--port-to` 成对传入）
    #[arg(long = "port-from", value_name = "PORT")]
    pub port_from: Option<u16>,

    /// 显式覆盖监听端口段终点（需与 `--port-from` 成对传入）
    #[arg(long = "port-to", value_name = "PORT")]
    pub port_to: Option<u16>,
}

/// 展开 `~` 并规范化为绝对路径。
fn normalize_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    abs_path(&expand_tilde(&s))
}

/// 从可执行文件位置自动定位包含 `template.html` 的资源目录。
pub fn locate_resources_dir() -> PathBuf {
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(&p).ok().or(Some(p)))
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    locate_resources_dir_from(&exe_dir)
}

/// 从指定起始目录向上及相邻位置探测 `template.html` 所在目录。
pub fn locate_resources_dir_from(exe_dir: &Path) -> PathBuf {
    let mut candidates: Vec<PathBuf> = vec![
        exe_dir.to_path_buf(),
        exe_dir.join("Resources"),
        exe_dir.join("src"),
    ];
    if let Some(parent) = exe_dir.parent() {
        candidates.push(parent.join("Resources"));
        candidates.push(parent.join("src"));
    }
    // 开发构建（如 target/debug/amnote-core）沿祖先查找 <repo>/src/template.html
    let mut ancestor = Some(exe_dir);
    for _ in 0..6 {
        let Some(dir) = ancestor else {
            break;
        };
        candidates.push(dir.join("src"));
        ancestor = dir.parent();
    }
    if let Ok(cwd) = env::current_dir() {
        candidates.push(cwd.clone());
        candidates.push(cwd.join("src"));
    }

    for cand in candidates {
        if cand.join("template.html").is_file() {
            return abs_path(&cand);
        }
    }
    abs_path(exe_dir)
}

/// 将解析后的 `ServeArgs` 与环境变量整合为 `ServerConfig`。
pub fn build_server_config(args: ServeArgs) -> Result<ServerConfig, String> {
    let support = match args.support_dir {
        Some(p) => normalize_path(&p),
        None => abs_path(&support_dir()),
    };

    let token_file = match args.token_file {
        Some(p) => normalize_path(&p),
        None => {
            let env_tok = env::var("AMN_TOKEN_FILE").unwrap_or_default();
            if !env_tok.trim().is_empty() {
                abs_path(&expand_tilde(&env_tok))
            } else {
                support.join("portal.token")
            }
        }
    };

    let notebooks_file = args.notebooks_file.map(|p| normalize_path(&p));

    let mut roots: Vec<PathBuf> = args
        .roots
        .into_iter()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| normalize_path(&p))
        .collect();

    // 未显式传 `--root` 且未传 `--notebooks-file` 时，回落 `AMNOTE_VAULT`
    if roots.is_empty() && notebooks_file.is_none() {
        if let Ok(env_vault) = env::var("AMNOTE_VAULT") {
            let trimmed = env_vault.trim();
            if !trimmed.is_empty() {
                roots.push(abs_path(&expand_tilde(trimmed)));
            }
        }
    }

    let resources_dir = match args.resources_dir {
        Some(p) => normalize_path(&p),
        None => locate_resources_dir(),
    };

    let port_range = match (args.port_from, args.port_to) {
        (Some(from), Some(to)) => {
            if from == 0 || from > to {
                return Err(format!(
                    "端口范围不合法：--port-from ({from}) 到 --port-to ({to}) 需满足 1 <= from <= to"
                ));
            }
            Some((from, to))
        }
        (None, None) => None,
        _ => {
            return Err("--port-from 与 --port-to 需要成对传入。".to_string());
        }
    };

    Ok(ServerConfig {
        roots,
        token_file,
        support_dir: support,
        notebooks_file,
        resources_dir,
        port_range,
    })
}

/// 解析 `serve` 后的参数并启动 `core_server::run_server`。
pub fn run_serve(raw_args: &[OsString]) -> i32 {
    let mut argv = Vec::with_capacity(raw_args.len() + 1);
    argv.push(OsString::from("amnote-core serve"));
    argv.extend(raw_args.iter().cloned());

    let parsed = match ServeArgs::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let code = match e.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
                    let _ = e.print();
                    EXIT_OK
                }
                _ => {
                    let _ = e.print();
                    EXIT_USAGE
                }
            };
            return code;
        }
    };

    let cfg = match build_server_config(parsed) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("{msg}");
            return EXIT_USAGE;
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("创建异步运行时失败：{e}");
            return EXIT_USAGE;
        }
    };

    match rt.block_on(core_server::run_server(cfg)) {
        Ok(()) => EXIT_OK,
        Err(msg) => {
            eprintln!("{msg}");
            EXIT_USAGE
        }
    }
}
