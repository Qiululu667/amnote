//! AM·Note 本地 HTTP 服务核心（37 条全量路由、安全门禁、macOS FSEvents 实时监听与优雅生命周期）。

pub mod routes_read;
pub mod routes_write;
pub mod security;
pub mod state;

#[cfg(test)]
mod tests;

use std::fs;
use std::future::Future;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post};
use axum::Router;
use core_i18n::Lang;
use core_index::VaultRegistry;
use tokio::net::TcpListener;
use tokio::signal::unix::{signal, SignalKind};

use crate::routes_read::STATIC_ALIASES;
use crate::state::{atomic_write_file, AppState};

/// 服务端启动配置（由 amnote-bin 解析命令行参数与环境变量后传入）
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// `--root`（可多次传入）或环境变量 `AMNOTE_VAULT`
    pub roots: Vec<PathBuf>,
    /// `--token-file` 或环境变量 `AMN_TOKEN_FILE`
    pub token_file: PathBuf,
    /// `--support-dir` 或环境变量 `AMNOTE_SUPPORT_DIR`
    pub support_dir: PathBuf,
    /// `--notebooks-file`（仅传入时持久化 `notebooks.json`）
    pub notebooks_file: Option<PathBuf>,
    /// 静态资源与模板目录（包含 `template.html`、`locales/`、`agent/`、`icon-*.png` 等）
    pub resources_dir: PathBuf,
    /// 可选显式覆盖端口段；为 None 时从主笔记本 `config.json` 的 `端口范围` 读取
    pub port_range: Option<(u16, u16)>,
}

/// 根据 `AMNOTE_HOME`（优先）或 `HOME` 解析接入向导家目录。
pub(crate) fn resolve_home_dir() -> PathBuf {
    std::env::var_os("AMNOTE_HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// 组装全部 37 条路由、库内静态文件回落与安全中间件。
pub fn build_router(state: Arc<AppState>) -> Router {
    let mut router = Router::new()
        // 门户页
        .route("/portal", get(routes_read::get_portal))
        .route("/portal/", get(routes_read::get_portal))
        // 只读 GET 接口
        .route("/__pulse", get(routes_read::get_pulse))
        .route(
            "/__rescan",
            get(routes_read::get_rescan_405).post(routes_write::post_rescan),
        )
        .route("/__status", get(routes_read::get_status))
        .route(
            "/__notebooks",
            get(routes_read::get_notebooks).post(routes_write::post_notebooks),
        )
        .route("/__tree", get(routes_read::get_tree))
        .route("/__search", get(routes_read::get_search))
        .route("/__raw", get(routes_read::get_raw))
        .route("/__outline", get(routes_read::get_outline))
        .route("/__map", get(routes_read::get_map))
        .route("/__links", get(routes_read::get_links))
        .route("/__recent", get(routes_read::get_recent))
        .route("/__meta", get(routes_read::get_meta))
        .route("/__changes", get(routes_read::get_changes))
        .route("/__archives", get(routes_read::get_archives))
        .route("/__archive", get(routes_read::get_archive))
        .route("/__locate", get(routes_read::get_locate))
        .route("/__current", get(routes_read::get_current))
        .route(
            "/__config",
            get(routes_read::get_config).post(routes_write::post_config),
        )
        .route(
            "/__profile",
            get(routes_read::get_profile).post(routes_write::post_profile),
        )
        .route("/__avatar", get(routes_read::get_avatar))
        .route(
            "/__agent_setup",
            get(routes_read::get_agent_setup).post(routes_write::post_agent_setup),
        )
        .route("/__fonts", get(routes_read::get_fonts))
        .route("/__font/pmingliu", get(routes_read::get_font_pmingliu))
        .route("/__extdoc", get(routes_read::get_extdoc))
        .route("/__extasset", get(routes_read::get_extasset))
        // 纯写 / 触发类 POST 接口
        .route("/__save", post(routes_write::post_save))
        .route("/__task", post(routes_write::post_task))
        .route("/__trash", post(routes_write::post_trash))
        .route("/__untrash", post(routes_write::post_untrash))
        .route("/__state", post(routes_write::post_state))
        .route("/__reveal", post(routes_write::post_reveal))
        .route("/__external", post(routes_write::post_external))
        .route("/__extopen", post(routes_write::post_extopen));

    // 全部静态别名（ALIAS）
    for &(route_path, _, _) in STATIC_ALIASES {
        router = router.route(route_path, get(routes_read::get_alias));
    }

    router
        .fallback(routes_read::fallback_handler)
        .method_not_allowed_fallback(routes_read::method_not_allowed_handler)
        .layer(DefaultBodyLimit::disable())
        .layer(from_fn_with_state(
            Arc::clone(&state),
            security::gate_middleware,
        ))
        .with_state(state)
}

/// 退出清理守卫：无论正常优雅停机还是异常返回，始终停止 `VaultWatcher` 并删除口令文件。
struct CleanupGuard {
    state: Arc<AppState>,
    token_file: PathBuf,
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        self.state.stop_watcher();
        let _ = fs::remove_file(&self.token_file);
    }
}

pub(crate) struct PreparedServer {
    pub state: Arc<AppState>,
    pub listener: TcpListener,
    pub port: u16,
    pub router: Router,
    token_file: PathBuf,
}

pub(crate) async fn prepare_server(
    cfg: ServerConfig,
    home_dir: PathBuf,
    trash_dir_override: Option<PathBuf>,
) -> Result<PreparedServer, String> {
    if cfg.roots.is_empty() && cfg.notebooks_file.is_none() {
        return Err("没有可用的笔记本。请用 --root 指定一个文件夹。".to_string());
    }

    let registry = VaultRegistry::boot(
        &cfg.roots,
        Some(cfg.support_dir.clone()),
        cfg.notebooks_file.clone(),
        false,
        Lang::ZhHans,
    )
    .map_err(|m| m.text)?;

    let main_vault = registry
        .main_vault()
        .ok_or_else(|| "没有可用的笔记本。请用 --root 指定一个文件夹。".to_string())?;

    let (port_from, port_to) = cfg.port_range.unwrap_or_else(|| {
        let pr = main_vault.config().port_range;
        (pr[0], pr[1])
    });
    if port_from == 0 || port_from > port_to {
        return Err("端口范围不合法".to_string());
    }

    let mut bound: Option<(TcpListener, u16)> = None;
    for port in port_from..=port_to {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => {
                bound = Some((listener, port));
                break;
            }
            Err(_) => continue,
        }
    }
    let (listener, port) = bound.ok_or_else(|| "没有可用端口".to_string())?;

    let state = Arc::new(AppState::new(
        Arc::new(registry),
        cfg.support_dir,
        cfg.resources_dir,
        home_dir,
        trash_dir_override,
    ));
    state.set_port(port);

    atomic_write_file(&cfg.token_file, state.token.as_bytes(), 0o600)
        .map_err(|e| format!("口令文件写不了（{}）：{e}", cfg.token_file.display()))?;

    state.start_watcher();
    state.kick_sync(None);

    let router = build_router(Arc::clone(&state));
    Ok(PreparedServer {
        state,
        listener,
        port,
        router,
        token_file: cfg.token_file,
    })
}

pub(crate) async fn serve_prepared<F>(
    prepared: PreparedServer,
    announce_stdout: bool,
    shutdown: F,
) -> Result<(), String>
where
    F: Future<Output = ()> + Send + 'static,
{
    let _cleanup = CleanupGuard {
        state: Arc::clone(&prepared.state),
        token_file: prepared.token_file,
    };

    if announce_stdout {
        println!("{}", prepared.port);
        let _ = std::io::stdout().flush();
    }

    axum::serve(prepared.listener, prepared.router)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|e| format!("服务异常退出：{e}"))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let terminate = async {
        match signal(SignalKind::terminate()) {
            Ok(mut sig) => {
                let _ = sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

pub async fn run_server(cfg: ServerConfig) -> Result<(), String> {
    let home_dir = resolve_home_dir();
    let prepared = prepare_server(cfg, home_dir, None).await?;
    serve_prepared(prepared, true, shutdown_signal()).await
}
