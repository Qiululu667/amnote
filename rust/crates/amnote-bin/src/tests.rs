//! `amnote-bin` 全面单元测试：
//! - `serve` 参数与环境变量解析及资源目录自动探测
//! - 15 条 CLI 子命令参数解析、`search`/`recent` 的 `-n` 不冲突与用法错误退出码 `1`
//! - 离线纯只读通道端到端覆盖 + 缺库返回退出码 `2` 且绝不建空库
//! - MCP stdio JSON-RPC 2.0 单包与数组批量请求、通知静默与工具调用
//! - 在线 HTTP 发现、中文 Agent 头、读表防冲突、`--rename`、退出码 `2`/`3`/`4`

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use clap::Parser;
use core_index::{sync_vault, Vault};
use reqwest::header::HeaderValue;
use serde_json::{json, Value};

use crate::cli_cmds::{
    dispatch_command, render_links, render_notebooks, render_outline, render_recent, render_search,
    render_status, render_tree, run_cli, Cli, Commands, NO_STAMP_MCP,
};
use crate::client::{discover, OnlineClient};
use crate::common::{
    nb_same, nb_table, stamp_get, stamp_put, vault_hit, CliError, EXIT_CONFLICT, EXIT_OK,
    EXIT_REJECTED, EXIT_UNAVAILABLE, EXIT_USAGE, VERSION,
};
use crate::mcp::{handle_line, mcp_tools, run_mcp_io, SourceProvider, MCP_LATEST};
use crate::offline::OfflineClient;
use crate::serve_cmd::{build_server_config, locate_resources_dir_from, run_serve, ServeArgs};
use crate::source::{make_source, nb_path, new_path, tree_filter_notebook, DataSource};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let base = env::temp_dir().join(format!("amnote-bin-test-{tag}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("create temp dir");
        let real = fs::canonicalize(&base).expect("canonicalize temp dir");
        Self { path: real }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 临时覆写一组环境变量，Drop 时自动恢复原值（配合 `ENV_LOCK` 避免并发测试串味）。
struct EnvGuard {
    saved: Vec<(String, Option<OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&str, Option<&str>)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            saved.push(((*k).to_string(), env::var_os(k)));
            match v {
                Some(val) => env::set_var(k, val),
                None => env::remove_var(k),
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, old) in self.saved.drain(..).rev() {
            match old {
                Some(v) => env::set_var(&k, v),
                None => env::remove_var(&k),
            }
        }
    }
}

/// 在临时目录构建一个包含真实 `.amnote/fulltext.db` 索引的测试笔记库。
fn build_synced_vault(tag: &str) -> TempDir {
    let tmp = TempDir::new(tag);
    let root = tmp.path();
    fs::create_dir_all(root.join("财务")).unwrap();
    fs::create_dir_all(root.join("项目")).unwrap();

    // 1) 超 4000 字长文档：含多级标题、代码块内假标题、路径出链、双链和死链
    let long_padding = "这是一段用于测试超过四千字截断与磁盘全文读取的填充文本。".repeat(220);
    let note_a = format!(
        "# 报销流程指南\n\
         \n\
         财务报销的核心流程如下，参考 [年度预算](../项目/预算.md) 和 [[项目路线图]]，以及 [不存在文档](缺失.md)。\n\
         \n\
         ```bash\n\
         # 这是代码块里的注释，绝不是标题\n\
         echo ok\n\
         ```\n\
         \n\
         ## 发票要求\n\
         发票抬头需完整，电子发票支持 PDF 归档。\n\
         \n\
         ## 审批节点\n\
         部门负责人审核后提交财务。\n\
         {long_padding}\n\
         TAIL_MARKER_END\n"
    );
    fs::write(root.join("财务/报销.md"), note_a).unwrap();

    // 2) 被引用且反向引用报销文档的笔记
    let note_b = "\
# 项目路线图

本季度推进路线图，报销口径见 [报销指南](../财务/报销.md) 与 [[报销流程指南]]。

## 第一阶段
完成核心索引与命令行工具。
";
    fs::write(root.join("项目/预算.md"), note_b).unwrap();

    // 3) 一份 HTML 文档
    let html_c = "<!doctype html><html><head><title>架构说明</title></head><body><h1>架构说明</h1><p>这是一份网页笔记，记录部署流程。</p></body></html>";
    fs::write(root.join("概览.html"), html_c).unwrap();

    let vault = Vault::new("", root, "测试本", "blue", "", false, Some(true));
    sync_vault(&vault).expect("sync temp vault");
    tmp
}

// ── 1. serve 子命令参数解析与资源目录定位测试 ───────────────────────

#[test]
fn test_serve_args_and_env_fallbacks() {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = TempDir::new("serve_cfg");
    let v1 = tmp.path().join("v1");
    let v2 = tmp.path().join("v2");
    let sup = tmp.path().join("support");
    let tok = tmp.path().join("custom.token");
    let nb_file = tmp.path().join("notebooks.json");
    let res_dir = tmp.path().join("res");
    fs::create_dir_all(&res_dir).unwrap();
    fs::write(res_dir.join("template.html"), "<html></html>").unwrap();

    // 1) 完整 CLI 显式传参（含多个 --root 和端口段）
    let parsed = ServeArgs::try_parse_from([
        "amnote-core serve",
        "--root",
        v1.to_str().unwrap(),
        "--root",
        v2.to_str().unwrap(),
        "--token-file",
        tok.to_str().unwrap(),
        "--support-dir",
        sup.to_str().unwrap(),
        "--notebooks-file",
        nb_file.to_str().unwrap(),
        "--resources-dir",
        res_dir.to_str().unwrap(),
        "--port-from",
        "9000",
        "--port-to",
        "9010",
    ])
    .expect("parse serve args");

    let cfg = build_server_config(parsed).expect("build server config");
    assert_eq!(cfg.roots, vec![v1.clone(), v2.clone()]);
    assert_eq!(cfg.token_file, tok);
    assert_eq!(cfg.support_dir, sup);
    assert_eq!(cfg.notebooks_file, Some(nb_file.clone()));
    assert_eq!(cfg.resources_dir, res_dir);
    assert_eq!(cfg.port_range, Some((9000, 9010)));

    // 2) 环境变量回退（AMNOTE_VAULT / AMN_TOKEN_FILE / AMNOTE_SUPPORT_DIR）
    let _env = EnvGuard::set(&[
        ("AMNOTE_VAULT", Some(v1.to_str().unwrap())),
        ("AMNOTE_SUPPORT_DIR", Some(sup.to_str().unwrap())),
        ("AMN_TOKEN_FILE", Some(tok.to_str().unwrap())),
    ]);
    let parsed_env = ServeArgs::try_parse_from(["amnote-core serve"]).unwrap();
    let cfg_env = build_server_config(parsed_env).unwrap();
    assert_eq!(cfg_env.roots, vec![v1.clone()]);
    assert_eq!(cfg_env.support_dir, sup);
    assert_eq!(cfg_env.token_file, tok);
    assert_eq!(cfg_env.notebooks_file, None);
    assert_eq!(cfg_env.port_range, None);

    // 3) 传了 --notebooks-file 且没传 --root 时，不把 AMNOTE_VAULT 强行并入 roots
    let parsed_nb = ServeArgs::try_parse_from([
        "amnote-core serve",
        "--notebooks-file",
        nb_file.to_str().unwrap(),
    ])
    .unwrap();
    let cfg_nb = build_server_config(parsed_nb).unwrap();
    assert!(cfg_nb.roots.is_empty());

    // 4) 端口段只传一端或反序应报参数错
    let bad_half = ServeArgs::try_parse_from(["amnote-core serve", "--port-from", "8880"]).unwrap();
    assert!(build_server_config(bad_half).is_err());

    let bad_rev = ServeArgs::try_parse_from([
        "amnote-core serve",
        "--port-from",
        "8900",
        "--port-to",
        "8870",
    ])
    .unwrap();
    assert!(build_server_config(bad_rev).is_err());

    // 5) 自动定位 template.html（同目录与祖先 src/ 目录）
    let bundle_res = tmp.path().join("App/Contents/Resources");
    let bundle_macos = tmp.path().join("App/Contents/MacOS");
    fs::create_dir_all(&bundle_res).unwrap();
    fs::create_dir_all(&bundle_macos).unwrap();
    fs::write(bundle_res.join("template.html"), "<html></html>").unwrap();
    assert_eq!(locate_resources_dir_from(&bundle_res), bundle_res);
    assert_eq!(locate_resources_dir_from(&bundle_macos), bundle_res);
}

// ── 2. CLI 参数解析、`-n` 不冲突与用法错误退出码 1 测试 ───────────

#[test]
fn test_cli_parsing_and_short_n_disambiguation() {
    // search: `-n` 是 limit 条数，`--notebook` 独立不冲突
    let cli = Cli::try_parse_from([
        "amnote",
        "--vault",
        "/tmp/v",
        "--agent",
        "Codex",
        "--json",
        "search",
        "报销",
        "流程",
        "-n",
        "10",
        "--notebook",
        "工作",
        "--dir",
        "财务",
        "--type",
        "md,pdf",
        "--since",
        "7",
        "--sort",
        "mtime",
        "--offset",
        "3",
    ])
    .expect("parse search");
    assert_eq!(cli.vault.as_deref(), Some("/tmp/v"));
    assert_eq!(cli.agent.as_deref(), Some("Codex"));
    assert!(cli.json);
    match cli.command {
        Some(Commands::Search {
            query,
            notebook,
            limit,
            offset,
            dir,
            doc_type,
            since,
            sort,
        }) => {
            assert_eq!(query, vec!["报销", "流程"]);
            assert_eq!(notebook.as_deref(), Some("工作"));
            assert_eq!(limit, 10);
            assert_eq!(offset, 3);
            assert_eq!(dir.as_deref(), Some("财务"));
            assert_eq!(doc_type.as_deref(), Some("md,pdf"));
            assert_eq!(since.as_deref(), Some("7"));
            assert_eq!(sort.as_deref(), Some("mtime"));
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // search 同样支持 --limit 长写法
    let cli_limit = Cli::try_parse_from(["amnote", "search", "关键词", "--limit", "15"]).unwrap();
    match cli_limit.command {
        Some(Commands::Search { limit, .. }) => assert_eq!(limit, 15),
        other => panic!("unexpected: {other:?}"),
    }

    // recent: `-n` 是 limit 条数，`--notebook` 独立不冲突
    let cli_recent = Cli::try_parse_from([
        "amnote",
        "recent",
        "--days",
        "14",
        "-n",
        "5",
        "--notebook",
        "读书",
        "--type",
        "md",
    ])
    .unwrap();
    match cli_recent.command {
        Some(Commands::Recent {
            notebook,
            days,
            limit,
            doc_type,
        }) => {
            assert_eq!(notebook.as_deref(), Some("读书"));
            assert_eq!(days, 14);
            assert_eq!(limit, 5);
            assert_eq!(doc_type.as_deref(), Some("md"));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // map: `-n` 是 notebook，`--per` 与 `--max` 均支持，`--budget` 透传
    let cli_map = Cli::try_parse_from([
        "amnote", "map", "-n", "工作", "--dir", "项目", "--per", "8", "--depth", "2", "--budget",
        "12000",
    ])
    .unwrap();
    match cli_map.command {
        Some(Commands::Map {
            notebook,
            dir,
            max,
            depth,
            budget,
        }) => {
            assert_eq!(notebook.as_deref(), Some("工作"));
            assert_eq!(dir.as_deref(), Some("项目"));
            assert_eq!(max, Some(8));
            assert_eq!(depth, Some(2));
            assert_eq!(budget, Some(12000));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // tree 及其别名 ls
    let cli_ls = Cli::try_parse_from(["amnote", "ls", "-n", "工作"]).unwrap();
    match cli_ls.command {
        Some(Commands::Tree { notebook }) => assert_eq!(notebook.as_deref(), Some("工作")),
        other => panic!("unexpected: {other:?}"),
    }

    // new 与 save 兼容新旧参数（--body / --file / --body-file / --title / --rename）
    let cli_new = Cli::try_parse_from([
        "amnote",
        "new",
        "会议/周报.md",
        "-n",
        "工作",
        "--body",
        "# 周报",
    ])
    .unwrap();
    assert!(matches!(cli_new.command, Some(Commands::New { .. })));

    let cli_save = Cli::try_parse_from([
        "amnote",
        "save",
        "会议/周报.md",
        "-n",
        "工作",
        "--file",
        "-",
        "--based",
        "2026-09-01 10:00:00",
        "--rename",
        "周报终版.md",
        "--force",
    ])
    .unwrap();
    match cli_save.command {
        Some(Commands::Save {
            path,
            body_file,
            based,
            force,
            rename,
            notebook,
            ..
        }) => {
            assert_eq!(path, "会议/周报.md");
            assert_eq!(body_file.as_deref(), Some("-"));
            assert_eq!(based.as_deref(), Some("2026-09-01 10:00:00"));
            assert!(force);
            assert_eq!(rename.as_deref(), Some("周报终版.md"));
            assert_eq!(notebook.as_deref(), Some("工作"));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 全局参数允许写在子命令之后
    let cli_after = Cli::try_parse_from(["amnote", "status", "--json", "--vault", "工作"]).unwrap();
    assert!(cli_after.json);
    assert_eq!(cli_after.vault.as_deref(), Some("工作"));
}

#[test]
fn test_cli_usage_error_exits_with_code_1_not_2() {
    let to_os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();

    // 无子命令 → 退出码 1
    assert_eq!(run_cli(to_os(&["amnote"])), EXIT_USAGE);
    // 未知参数 → 覆写 clap 默认 2，必须返回 1
    assert_eq!(run_cli(to_os(&["amnote", "--no-such-flag"])), EXIT_USAGE);
    // 缺必填参数 → 返回 1
    assert_eq!(run_cli(to_os(&["amnote", "search"])), EXIT_USAGE);
    // search -n 传了非数字（若被误认成笔记本就会解析通过，这里必须报参数错退出码 1）
    assert_eq!(
        run_cli(to_os(&["amnote", "search", "报销", "-n", "工作"])),
        EXIT_USAGE
    );
    // recent -n 传了非数字 → 返回 1
    assert_eq!(
        run_cli(to_os(&["amnote", "recent", "-n", "工作"])),
        EXIT_USAGE
    );
    // 非法 sort 值 → 返回 1
    assert_eq!(
        run_cli(to_os(&["amnote", "search", "报销", "--sort", "bad"])),
        EXIT_USAGE
    );
    // 非法 mcp-config client → 返回 1
    assert_eq!(
        run_cli(to_os(&["amnote", "mcp-config", "unknown"])),
        EXIT_USAGE
    );
    // --version → 退出码 0
    assert_eq!(run_cli(to_os(&["amnote", "--version"])), EXIT_OK);
}

// ── 3. 离线纯只读通道端到端测试 + 缺库不建空库测试 ─────────────────

#[test]
fn test_offline_readonly_channel_end_to_end() {
    let vault_dir = build_synced_vault("offline_e2e");
    let root_str = vault_dir.path().to_str().unwrap();

    let off = OfflineClient::new(root_str).expect("open offline client");

    // 1) status
    let st = off.status().unwrap();
    assert_eq!(st["ok"], true);
    assert_eq!(st["状态"], "离线");
    assert_eq!(st["离线"], true);
    assert_eq!(st["索引"]["收录"], 3);
    assert!(render_status(&st).contains("状态：离线"));

    // 2) notebooks
    let nbs = off.notebooks().unwrap();
    assert_eq!(nbs["ok"], true);
    assert_eq!(nbs["模式"], "单");
    assert_eq!(nbs["笔记本"][0]["状态"], "本地索引");
    assert_eq!(nbs["笔记本"][0]["收录"], 3);
    assert!(render_notebooks(&nbs).contains("本地索引"));

    // 3) search
    let sr = off
        .search("报销 流程", Some(10), Some(0), None, None, None, Some("score"))
        .unwrap();
    assert_eq!(sr["ok"], true);
    assert!(sr["总命中"].as_u64().unwrap() >= 1);
    let first_hit = &sr["结果"][0];
    assert_eq!(first_hit["路径"], "财务/报销.md");
    assert_eq!(first_hit["标题"], "报销流程指南");
    assert!(render_search(&sr).contains("报销流程指南"));

    // search 非法 since 返回 bad_type
    let bad_since = off
        .search("报销", None, None, None, None, Some("not-a-date"), None)
        .unwrap();
    assert_eq!(bad_since["ok"], false);
    assert_eq!(bad_since["代码"], "bad_type");

    // 4) map（整库 + 子目录）
    let mp = off.map(None, Some(20), Some(0), None).unwrap();
    assert_eq!(mp["ok"], true);
    let map_str = mp["地图"].as_str().unwrap();
    assert!(map_str.contains("财务/"));
    assert!(map_str.contains("报销流程指南"));
    let mp_sub = off.map(Some("财务"), Some(20), Some(0), None).unwrap();
    assert_eq!(mp_sub["篇数"], 1);

    // 5) read（全文超过 4000 字从磁盘现读无截断 + section + lines + 路径穿越拦截）
    let full = off.read("财务/报销.md", None, None).unwrap();
    assert_eq!(full["ok"], true);
    let body = full["正文"].as_str().unwrap();
    assert!(body.contains("TAIL_MARKER_END"));
    assert!(body.chars().count() > 4000);

    let sec = off.read("财务/报销.md", Some("发票要求"), None).unwrap();
    assert_eq!(sec["ok"], true);
    assert!(sec["正文"].as_str().unwrap().contains("发票抬头需完整"));
    assert!(!sec["正文"].as_str().unwrap().contains("部门负责人审核"));

    let lns = off.read("财务/报销.md", None, Some("1-3")).unwrap();
    assert_eq!(lns["ok"], true);
    assert_eq!(lns["行起"], 1);
    assert_eq!(lns["行止"], 3);

    let non_md = off.read("概览.html", None, None).unwrap();
    assert_eq!(non_md["ok"], false);
    assert_eq!(non_md["代码"], "bad_type");

    let escape = off.read("../outside.md", None, None).unwrap();
    assert_eq!(escape["ok"], false);
    assert_eq!(escape["代码"], "gone");

    // 6) outline（跳过代码块里的假标题）
    let ol = off.outline("财务/报销.md").unwrap();
    assert_eq!(ol["ok"], true);
    assert_eq!(ol["标题"], "报销流程指南");
    let heads = ol["大纲"].as_array().unwrap();
    let head_texts: Vec<&str> = heads
        .iter()
        .filter_map(|h| h.get("文本").and_then(Value::as_str))
        .collect();
    assert_eq!(head_texts, vec!["报销流程指南", "发票要求", "审批节点"]);
    assert!(render_outline(&ol).contains("发票要求"));

    // 7) recent
    let rec = off.recent(Some(7), Some(10), Some("md")).unwrap();
    assert_eq!(rec["ok"], true);
    assert_eq!(rec["文档"].as_array().unwrap().len(), 2);
    assert!(render_recent(&rec).contains("财务/报销.md"));

    // 8) links（出链含路径链、双链与死链；反链含项目/预算.md）
    let lnk = off.links("财务/报销.md").unwrap();
    assert_eq!(lnk["ok"], true);
    let outs = lnk["出链"].as_array().unwrap();
    assert!(outs
        .iter()
        .any(|l| l["目标"] == "项目/预算.md" && l["存在"] == true && l["类型"] == "路径"));
    assert!(outs
        .iter()
        .any(|l| l["目标"] == "项目路线图" && l["存在"] == true && l["类型"] == "题名"));
    assert!(outs
        .iter()
        .any(|l| l["目标"] == "财务/缺失.md" && l["存在"] == false && l["类型"] == "路径"));
    let backs = lnk["反链"].as_array().unwrap();
    assert!(backs.iter().any(|b| b["源"] == "项目/预算.md"));
    assert!(render_links(&lnk).contains("← 项目/预算.md"));

    // 9) tree
    let tr = off.tree().unwrap();
    assert_eq!(tr["ok"], true);
    assert_eq!(tr["总数"], 3);
    assert_eq!(tr["根文档"], 1);
    assert!(render_tree(&tr).contains("共 3 篇"));

    // 10) 写操作一律拒绝，返回退出码 2
    match off.refuse_write() {
        Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_UNAVAILABLE),
        other => panic!("expected exit 2, got {other:?}"),
    }
}

#[test]
fn test_offline_missing_db_returns_exit_2_without_creating_empty_db() {
    let _lock = ENV_LOCK.lock().unwrap();
    let empty_dir = TempDir::new("missing_db");
    let sup_dir = TempDir::new("missing_db_sup");
    fs::write(empty_dir.path().join("hello.md"), "# hello\n").unwrap();

    // 确保不会撞上本机可能开着的真实门户服务
    let _env = EnvGuard::set(&[
        ("AMNOTE_PORT", None),
        ("AMNOTE_SUPPORT_DIR", Some(sup_dir.path().to_str().unwrap())),
        ("AMNOTE_PORT_FILE", None),
    ]);

    let root = empty_dir.path().to_str().unwrap();
    let err = make_source(root, "CLI", "search", true).expect_err("must fail without fulltext.db");
    match err {
        CliError::Fail { msg, code } => {
            assert_eq!(code, EXIT_UNAVAILABLE);
            assert!(msg.contains("打开 AM·Note"), "unexpected msg: {msg}");
        }
        other => panic!("expected Fail(2), got {other:?}"),
    }

    // 红线校验：绝不私自建 `.amnote/` 或 `fulltext.db`
    assert!(!empty_dir.path().join(".amnote").exists());
    assert!(!empty_dir.path().join(".amnote/fulltext.db").exists());

    // 写命令同样退出码 2 且不建任何文件
    let write_err = make_source(root, "CLI", "save", true).expect_err("write must fail offline");
    match write_err {
        CliError::Fail { code, .. } => assert_eq!(code, EXIT_UNAVAILABLE),
        other => panic!("expected Fail(2), got {other:?}"),
    }
    assert!(!empty_dir.path().join(".amnote").exists());
}

// ── 4. MCP stdio JSON-RPC 2.0 协议与工具测试 ────────────────────────

struct FixedProvider {
    src: Option<DataSource>,
}

impl SourceProvider for FixedProvider {
    fn get_source(&mut self) -> Result<&mut DataSource, CliError> {
        self.src
            .as_mut()
            .ok_or_else(|| CliError::fail("AM·Note 没在运行。", EXIT_UNAVAILABLE))
    }

    fn invalidate(&mut self) {
        self.src = None;
    }
}

#[test]
fn test_mcp_protocol_single_batch_notifications_and_tools() {
    let _lock = ENV_LOCK.lock().unwrap();
    let vault_dir = build_synced_vault("mcp_test");
    let cache_dir = TempDir::new("mcp_cache");
    let _env = EnvGuard::set(&[("AMNOTE_CACHE_DIR", Some(cache_dir.path().to_str().unwrap()))]);

    let off = OfflineClient::new(vault_dir.path().to_str().unwrap()).unwrap();
    let mut provider = FixedProvider {
        src: Some(DataSource::Offline(off)),
    };

    // 1) 单包：initialize（支持版本协商与回退）、ping、tools/list
    let init_2025 = handle_line(
        &mut provider,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
    )
    .unwrap();
    assert_eq!(init_2025["id"], 1);
    assert_eq!(init_2025["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init_2025["result"]["serverInfo"]["name"], "amnote");
    assert_eq!(init_2025["result"]["serverInfo"]["version"], VERSION);

    let init_fallback = handle_line(
        &mut provider,
        r#"{"jsonrpc":"2.0","id":"req-2","method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
    )
    .unwrap();
    assert_eq!(init_fallback["id"], "req-2");
    assert_eq!(init_fallback["result"]["protocolVersion"], MCP_LATEST);

    let ping = handle_line(&mut provider, r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#).unwrap();
    assert_eq!(ping["result"], json!({}));

    let listed = handle_line(
        &mut provider,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#,
    )
    .unwrap();
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), mcp_tools().as_array().unwrap().len());
    assert_eq!(tools.len(), 9);
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(
        names,
        vec![
            "list_notebooks",
            "search_notes",
            "note_map",
            "read_note",
            "note_outline",
            "recent_notes",
            "note_links",
            "create_note",
            "save_note",
        ]
    );

    // 2) 批量请求：[initialize, notifications/initialized] -> 仅回单元素数组，通知不占位
    let batch = handle_line(
        &mut provider,
        r#"[{"jsonrpc":"2.0","id":10,"method":"initialize","params":{"protocolVersion":"2024-11-05"}},{"jsonrpc":"2.0","method":"notifications/initialized"}]"#,
    )
    .unwrap();
    let arr = batch.as_array().expect("batch response must be array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], 10);
    assert_eq!(arr[0]["result"]["protocolVersion"], "2024-11-05");

    // 3) 纯通知批 -> 不回包（None）
    let notif_only = handle_line(
        &mut provider,
        r#"[{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","method":"notifications/cancelled"}]"#,
    );
    assert!(notif_only.is_none());

    // 4) 空数组 -> Invalid Request (-32600)
    let empty_arr = handle_line(&mut provider, "[]").unwrap();
    assert_eq!(empty_arr["error"]["code"], -32600);

    // 5) 非法 JSON -> Parse error (-32700)
    let bad_json = handle_line(&mut provider, "{broken").unwrap();
    assert_eq!(bad_json["error"]["code"], -32700);

    // 6) 未知方法 -> -32601；未知工具 -> -32602
    let no_method = handle_line(
        &mut provider,
        r#"{"jsonrpc":"2.0","id":11,"method":"unknown/op"}"#,
    )
    .unwrap();
    assert_eq!(no_method["error"]["code"], -32601);

    let no_tool = handle_line(
        &mut provider,
        r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"no_such_tool","arguments":{}}}"#,
    )
    .unwrap();
    assert_eq!(no_tool["error"]["code"], -32602);

    // 7) 通过完整 stdio 循环跑通只读工具 + 读表校验 + 离线写拒
    let input_lines = [
        r#"[{"jsonrpc":"2.0","id":20,"method":"initialize"},{"jsonrpc":"2.0","method":"notifications/initialized"}]"#,
        r#"{"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"list_notebooks","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"search_notes","arguments":{"query":"报销 流程","limit":5}}}"#,
        r#"{"jsonrpc":"2.0","id":23,"method":"tools/call","params":{"name":"note_map","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":24,"method":"tools/call","params":{"name":"save_note","arguments":{"path":"财务/报销.md","body":"覆盖"}}}"#,
        r#"{"jsonrpc":"2.0","id":25,"method":"tools/call","params":{"name":"read_note","arguments":{"path":"财务/报销.md","section":"发票要求"}}}"#,
        r#"{"jsonrpc":"2.0","id":26,"method":"tools/call","params":{"name":"note_outline","arguments":{"path":"财务/报销.md"}}}"#,
        r#"{"jsonrpc":"2.0","id":27,"method":"tools/call","params":{"name":"recent_notes","arguments":{"days":7}}}"#,
        r#"{"jsonrpc":"2.0","id":28,"method":"tools/call","params":{"name":"note_links","arguments":{"path":"财务/报销.md"}}}"#,
        r#"{"jsonrpc":"2.0","id":29,"method":"tools/call","params":{"name":"create_note","arguments":{"title":"新笔记","body":"正文"}}}"#,
    ]
    .join("\n")
        + "\n";

    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    run_mcp_io(
        Cursor::new(input_lines.as_bytes()),
        &mut out_buf,
        &mut err_buf,
        &mut provider,
    );

    let out_str = String::from_utf8(out_buf).unwrap();
    let resp_lines: Vec<Value> = out_str
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("valid json line"))
        .collect();
    assert_eq!(resp_lines.len(), 10);

    // id 20: 批量响应数组
    assert_eq!(resp_lines[0].as_array().unwrap().len(), 1);
    // id 21: list_notebooks
    assert!(resp_lines[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("本地索引"));
    // id 22: search_notes
    assert!(resp_lines[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("报销流程指南"));
    // id 23: note_map
    assert!(resp_lines[3]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("笔记库地图"));
    // id 24: 没读过就 save_note -> 返回 NO_STAMP_MCP + isError=true
    assert_eq!(resp_lines[4]["result"]["isError"], true);
    assert_eq!(
        resp_lines[4]["result"]["content"][0]["text"].as_str().unwrap(),
        NO_STAMP_MCP
    );
    // id 25: read_note -> 返回小节内容并写读表
    assert!(resp_lines[5]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("发票抬头需完整"));
    assert!(!stamp_get(vault_dir.path().to_str().unwrap(), "财务/报销.md").is_empty());
    // id 26: note_outline
    assert!(resp_lines[6]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("审批节点"));
    // id 27: recent_notes
    assert!(resp_lines[7]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("财务/报销.md"));
    // id 28: note_links
    assert!(resp_lines[8]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("← 项目/预算.md"));
    // id 29: 离线 create_note -> isError=true
    assert_eq!(resp_lines[9]["result"]["isError"], true);
    assert!(String::from_utf8(err_buf).unwrap().contains("amnote mcp"));
}

// ── 5. 在线 HTTP 发现、中文 Agent 头、读表与退出码 2/3/4 联调测试 ──

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

/// 启动一个极简本地 Mock HTTP 服务，记录每次请求并按路由返回 JSON。
fn spawn_mock_portal(
    handler: impl Fn(&RecordedReq) -> Value + Send + Sync + 'static,
) -> (u16, Arc<Mutex<Vec<RecordedReq>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock portal");
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let log_bg = Arc::clone(&log);
    let handler = Arc::new(handler);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("GET").to_string();
            let path = parts.next().unwrap_or("/").to_string();

            let mut headers = HashMap::new();
            let mut content_len = 0usize;
            loop {
                let mut hline = String::new();
                if reader.read_line(&mut hline).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = hline.trim_end_matches(&['\r', '\n'][..]);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().to_string();
                    if key == "content-length" {
                        content_len = val.parse().unwrap_or(0);
                    }
                    headers.insert(key, val);
                }
            }

            let mut body_bytes = vec![0u8; content_len];
            if content_len > 0 {
                let _ = reader.read_exact(&mut body_bytes);
            }
            let body = String::from_utf8_lossy(&body_bytes).into_owned();
            let rec = RecordedReq {
                method,
                path,
                headers,
                body,
            };
            let resp_val = handler(&rec);
            log_bg.lock().unwrap().push(rec);

            let resp_json = serde_json::to_vec(&resp_val).unwrap();
            let mut stream = reader.into_inner();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_json.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&resp_json);
            let _ = stream.flush();
        }
    });

    (port, log)
}

#[test]
fn test_online_discovery_headers_stamps_conflict_and_reject_codes() {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = TempDir::new("online_mock");
    let root_a = tmp.path().join("work");
    let root_b = tmp.path().join("reading");
    let sup = tmp.path().join("support");
    let cache = tmp.path().join("cache");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();
    fs::create_dir_all(&sup).unwrap();

    let tok_file = sup.join("portal.token");
    let port_file = sup.join("portal.port");
    fs::write(&tok_file, "secret-token-123\n").unwrap();

    let root_a_str = root_a.to_str().unwrap().to_string();
    let root_b_str = root_b.to_str().unwrap().to_string();
    let ra_clone = root_a_str.clone();
    let rb_clone = root_b_str.clone();

    let (port, log) = spawn_mock_portal(move |req| {
        if req.path.starts_with("/__status") {
            json!({
                "ok": true,
                "状态": "就绪",
                "端口": 8870,
                "库根": ra_clone,
                "索引": {"收录": 5, "状态": "就绪"},
                "随手记目录": "随手记",
                "模式": "多",
                "笔记本": [
                    {"id": "v1", "名字": "工作", "路径": ra_clone, "颜色": "blue", "状态": "就绪", "收录": 3, "随手记目录": "随手记", "默认": true},
                    {"id": "v2", "名字": "读书", "路径": rb_clone, "颜色": "green", "状态": "就绪", "收录": 2, "随手记目录": "摘录", "默认": false}
                ]
            })
        } else if req.path.starts_with("/__raw") {
            json!({
                "ok": true,
                "路径": "工作/会议/周会.md",
                "正文": "# 周会\n内容",
                "字节": 16,
                "改于": "2026-09-01 10:00:00",
                "行起": 1,
                "行止": 2,
                "行数": 2
            })
        } else if req.path.starts_with("/__save") {
            let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
            if body.get("基于").and_then(Value::as_str) == Some("STALE") {
                json!({
                    "ok": false,
                    "代码": "conflict",
                    "需确认": true,
                    "错误": "这份在别处被改过了。"
                })
            } else if body.get("路径").and_then(Value::as_str) == Some("工作/禁写.md") {
                json!({
                    "ok": false,
                    "错误": "这个位置不给写",
                    "代码": "bad_path"
                })
            } else {
                let final_path = body
                    .get("新路径")
                    .and_then(Value::as_str)
                    .or_else(|| body.get("路径").and_then(Value::as_str))
                    .unwrap_or("");
                json!({
                    "ok": true,
                    "路径": final_path,
                    "结果": "已保存",
                    "改于": "2026-09-01 10:05:00"
                })
            }
        } else if req.path.starts_with("/__tree") {
            json!({
                "ok": true,
                "文档": [
                    {"路径": "工作/根.md", "标题": "根", "类型": "md", "改于": 100.0, "本": "工作"},
                    {"路径": "工作/会议/周会.md", "标题": "周会", "类型": "md", "改于": 90.0, "本": "工作"},
                    {"路径": "读书/书单.md", "标题": "书单", "类型": "md", "改于": 80.0, "本": "读书"}
                ],
                "目录": [
                    {"名称": "工作/会议", "显示名": "会议", "份数": 1, "子目录": [], "本": "工作"}
                ],
                "随手记": [],
                "附件": [],
                "笔记本": [
                    {"名字": "工作"},
                    {"名字": "读书"}
                ],
                "总数": 3,
                "根文档": 2
            })
        } else if req.path.starts_with("/__trash") {
            let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
            json!({"ok": true, "路径": body["路径"]})
        } else if req.path.starts_with("/__agent_setup") {
            if req.method == "POST" {
                let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
                if body.get("动作").and_then(Value::as_str) == Some("skill") {
                    json!({"ok": true, "结果": "已安装", "skill": {"路径": "/tmp/skill/SKILL.md"}})
                } else {
                    json!({
                        "ok": true,
                        "结果": "已写入",
                        "agents_md": [
                            {"本": "工作", "路径": "/tmp/work/AGENTS.md", "已存在": true}
                        ]
                    })
                }
            } else {
                json!({
                    "ok": true,
                    "mcp命令": "claude mcp add amnote -- /usr/local/bin/amnote mcp",
                    "codex配置": "[mcp_servers.amnote]\ncommand = \"/usr/local/bin/amnote\"\nargs = [\"mcp\"]\n",
                    "agents_md": [
                        {"本": "工作", "路径": "/tmp/work/AGENTS.md", "已存在": false}
                    ]
                })
            }
        } else {
            json!({"ok": true})
        }
    });

    fs::write(&port_file, format!("{port}\n")).unwrap();
    let port_str = port.to_string();

    // 验证 UTF-8 中文署名作为 HTTP 头值合法
    assert!(HeaderValue::from_bytes("中文助手".as_bytes()).is_ok());

    // 1) AMNOTE_PORT 非数字 -> 退出码 1
    {
        let _env = EnvGuard::set(&[("AMNOTE_PORT", Some("not_a_port"))]);
        match discover("", "CLI") {
            Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_USAGE),
            other => panic!("expected exit 1, got {other:?}"),
        }
    }

    // 2) AMNOTE_PORT 指向不同库 -> 退出码 2
    {
        let _env = EnvGuard::set(&[("AMNOTE_PORT", Some(&port_str))]);
        match discover("/nonexistent/other/vault", "CLI") {
            Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_UNAVAILABLE),
            other => panic!("expected exit 2, got {other:?}"),
        }
    }

    // 3) 通过 portal.port + 笔记本名发现服务，并用中文 Agent 署名完成 read -> save -> rename -> conflict(3) -> reject(4)
    {
        let _env = EnvGuard::set(&[
            ("AMNOTE_PORT", None),
            ("AMNOTE_PORT_FILE", Some(port_file.to_str().unwrap())),
            ("AMN_TOKEN_FILE", Some(tok_file.to_str().unwrap())),
            ("AMNOTE_CACHE_DIR", Some(cache.to_str().unwrap())),
        ]);

        let online = discover("工作", "中文助手")
            .expect("discover ok")
            .expect("found portal via port file");
        assert_eq!(online.port, port);
        assert!(vault_hit(&online.st, "读书"));
        assert!(vault_hit(&online.st, &root_b_str));

        let mut src = DataSource::Online(online);

        // read 后自动写读表（多本路径拆成 `root_a \t 会议/周会.md`）
        dispatch_command(
            &mut src,
            Commands::Read {
                path: "会议/周会.md".to_string(),
                notebook: Some("工作".to_string()),
                section: None,
                lines: None,
            },
            false,
        )
        .expect("online read");
        assert_eq!(
            stamp_get(&root_a_str, "会议/周会.md"),
            "2026-09-01 10:00:00"
        );

        // save 不带 --based 自动命中读表，同时带 --rename 改名并更新读表
        dispatch_command(
            &mut src,
            Commands::Save {
                path: "会议/周会.md".to_string(),
                body: Some("# 新周会\n已更新".to_string()),
                body_file: None,
                based: None,
                force: false,
                rename: Some("周会_终版.md".to_string()),
                notebook: Some("工作".to_string()),
            },
            false,
        )
        .expect("online save with auto stamp and rename");

        // 检查服务端收到的 POST /__save 请求体与头
        {
            let reqs = log.lock().unwrap();
            let save_req = reqs
                .iter()
                .rev()
                .find(|r| r.path == "/__save")
                .expect("save recorded");
            assert_eq!(save_req.method, "POST");
            assert_eq!(
                save_req.headers.get("x-amn-token").map(String::as_str),
                Some("secret-token-123")
            );
            assert_eq!(
                save_req.headers.get("x-amn-agent").map(String::as_str),
                Some("中文助手")
            );
            let sent: Value = serde_json::from_str(&save_req.body).unwrap();
            assert_eq!(sent["路径"], "工作/会议/周会.md");
            assert_eq!(sent["基于"], "2026-09-01 10:00:00");
            assert_eq!(sent["新路径"], "工作/会议/周会_终版.md");
        }
        assert_eq!(
            stamp_get(&root_a_str, "会议/周会_终版.md"),
            "2026-09-01 10:05:00"
        );

        // new / trash / install-skill / agents-md / mcp-config 全量在线命令跑通
        dispatch_command(
            &mut src,
            Commands::New {
                target: Some("会议/新笔记.md".to_string()),
                title: None,
                dir: None,
                body: Some("# 新笔记\n内容".to_string()),
                body_file: None,
                notebook: Some("工作".to_string()),
            },
            false,
        )
        .expect("online new");

        dispatch_command(
            &mut src,
            Commands::Trash {
                path: "会议/新笔记.md".to_string(),
                notebook: Some("工作".to_string()),
            },
            false,
        )
        .expect("online trash");

        dispatch_command(&mut src, Commands::InstallSkill, false).expect("online install-skill");
        dispatch_command(
            &mut src,
            Commands::AgentsMd {
                notebook: Some("工作".to_string()),
                write: false,
            },
            false,
        )
        .expect("online agents-md read");
        dispatch_command(
            &mut src,
            Commands::AgentsMd {
                notebook: Some("工作".to_string()),
                write: true,
            },
            false,
        )
        .expect("online agents-md write");
        dispatch_command(
            &mut src,
            Commands::McpConfig {
                client: "claude".to_string(),
            },
            false,
        )
        .expect("online mcp-config claude");
        dispatch_command(
            &mut src,
            Commands::McpConfig {
                client: "codex".to_string(),
            },
            false,
        )
        .expect("online mcp-config codex");

        // 写冲突（代码 == "conflict" / 需确认 == true）-> 严格返回退出码 3
        let clash = dispatch_command(
            &mut src,
            Commands::Save {
                path: "会议/周会.md".to_string(),
                body: Some("冲突内容".to_string()),
                body_file: None,
                based: Some("STALE".to_string()),
                force: false,
                rename: None,
                notebook: Some("工作".to_string()),
            },
            false,
        );
        match clash {
            Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_CONFLICT),
            other => panic!("expected conflict exit 3, got {other:?}"),
        }

        // 服务端拒绝（ok == false）-> 严格返回退出码 4
        let rej = dispatch_command(
            &mut src,
            Commands::Save {
                path: "禁写.md".to_string(),
                body: Some("拒绝内容".to_string()),
                body_file: None,
                based: Some("2026-09-01 10:00:00".to_string()),
                force: false,
                rename: None,
                notebook: Some("工作".to_string()),
            },
            false,
        );
        match rej {
            Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_REJECTED),
            other => panic!("expected rejected exit 4, got {other:?}"),
        }

        // 多本 tree 本地筛选 `-n 工作`：总数从 3 变为 2，根文档变为 1
        let raw_tree = src.tree().unwrap();
        let (filtered, one) = tree_filter_notebook(&mut src, raw_tree, "工作").unwrap();
        assert!(filtered);
        assert_eq!(one["总数"], 2);
        assert_eq!(one["根文档"], 1);

        // 多本路径前缀补全与 new_path 规则
        assert_eq!(
            nb_path(&mut src, "会议/周会.md", Some("工作")).unwrap(),
            "工作/会议/周会.md"
        );
        assert_eq!(
            nb_path(&mut src, "工作/会议/周会.md", Some("工作")).unwrap(),
            "工作/会议/周会.md"
        );
        assert_eq!(
            new_path(&mut src, "灵感", None, None).unwrap(),
            "工作/随手记/灵感.md"
        );
        assert_eq!(
            new_path(&mut src, "摘录笔记", None, Some("读书")).unwrap(),
            "读书/摘录/摘录笔记.md"
        );
        assert_eq!(
            new_path(&mut src, "书评", Some("读书/文学"), None).unwrap(),
            "读书/文学/书评.md"
        );

        // 缺少口令文件时 POST 返回退出码 2
        let missing_tok = sup.join("missing.token");
        let _env2 = EnvGuard::set(&[("AMN_TOKEN_FILE", Some(missing_tok.to_str().unwrap()))]);
        let mut c2 = OnlineClient::new(port, root_a_str.clone(), "CLI".to_string(), json!({}))
            .unwrap();
        match c2.trash("工作/会议/周会.md") {
            Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_UNAVAILABLE),
            other => panic!("expected exit 2 without token, got {other:?}"),
        }
    }
}

#[test]
fn test_common_helpers_unicode_table_and_stamps() {
    let _lock = ENV_LOCK.lock().unwrap();
    let cache = TempDir::new("stamps_only");
    let _env = EnvGuard::set(&[("AMNOTE_CACHE_DIR", Some(cache.path().to_str().unwrap()))]);

    // NFC + 大小写无关比较（NFD "e\u{0301}" == NFC "\u{00e9}"）
    assert!(nb_same("Cafe\u{0301}", "caf\u{00e9}"));
    assert!(!nb_same("", ""));

    // nb_table 中英文列宽对齐
    let rows = vec![
        json!({"名字": "工作", "颜色": "blue", "状态": "就绪", "收录": 120, "默认": true, "路径": "/tmp/a"}),
        json!({"名字": "Notes", "颜色": "green", "状态": "就绪", "收录": 5, "默认": false, "路径": "/tmp/b"}),
    ];
    let lines = nb_table(&rows);
    assert_eq!(lines.len(), 3);
    assert!(lines[1].contains("✓"));
    assert!(lines[2].contains("Notes"));

    // 读表写入、更新与读取
    stamp_put("/tmp/demo", "a.md", "2026-09-01 08:00:00");
    assert_eq!(stamp_get("/tmp/demo", "a.md"), "2026-09-01 08:00:00");
    stamp_put("/tmp/demo", "a.md", "2026-09-01 09:00:00");
    assert_eq!(stamp_get("/tmp/demo", "a.md"), "2026-09-01 09:00:00");
}

#[test]
fn test_serve_entrypoint_dispatch_codes() {
    let to_os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
    assert_eq!(run_serve(&to_os(&["--help"])), EXIT_OK);
    assert_eq!(run_serve(&to_os(&["--unknown-serve-flag"])), EXIT_USAGE);
    assert_eq!(run_serve(&to_os(&["--port-from", "8880"])), EXIT_USAGE);
    assert_eq!(
        run_serve(&to_os(&["--port-from", "8900", "--port-to", "8870"])),
        EXIT_USAGE
    );
}

#[test]
fn test_json_conflict_missing_stamp_and_new_validation() {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = TempDir::new("json_edge");
    let sup = tmp.path().join("sup");
    let cache = tmp.path().join("cache");
    fs::create_dir_all(&sup).unwrap();
    let tok = sup.join("portal.token");
    fs::write(&tok, "tok-edge\n").unwrap();
    let root_str = tmp.path().to_str().unwrap().to_string();
    let root_bg = root_str.clone();

    let (port, log) = spawn_mock_portal(move |req| {
        if req.path.starts_with("/__status") {
            json!({
                "ok": true,
                "状态": "就绪",
                "库根": root_bg,
                "随手记目录": "随手记",
                "模式": "单",
                "笔记本": []
            })
        } else if req.path.starts_with("/__raw") {
            json!({
                "ok": true,
                "路径": "a.md",
                "正文": "line1\nline2",
                "字节": 11,
                "改于": "2026-09-01 12:00:00",
                "行起": 1,
                "行止": 2,
                "行数": 2
            })
        } else if req.path.starts_with("/__save") {
            // 仅返回 需确认: true（老门户冲突形状），不带 代码: conflict，也必须识别为退出码 3
            json!({
                "ok": false,
                "需确认": true,
                "错误": "外部改动冲突"
            })
        } else {
            json!({"ok": true})
        }
    });

    let _env = EnvGuard::set(&[
        ("AMN_TOKEN_FILE", Some(tok.to_str().unwrap())),
        ("AMNOTE_CACHE_DIR", Some(cache.to_str().unwrap())),
    ]);

    let online = OnlineClient::new(port, root_str, "CLI".to_string(), json!({})).unwrap();
    let mut src = DataSource::Online(online);

    // 1) 未读过且无 --based/--force 时 --json 返回退出码 1
    let no_stamp = dispatch_command(
        &mut src,
        Commands::Save {
            path: "a.md".to_string(),
            body: Some("x".to_string()),
            body_file: None,
            based: None,
            force: false,
            rename: None,
            notebook: None,
        },
        true,
    );
    match no_stamp {
        Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_USAGE),
        other => panic!("expected exit 1 for missing stamp, got {other:?}"),
    }

    // 2) --json 模式下老冲突形状（仅 需确认: true）也必须严格返回退出码 3
    let json_clash = dispatch_command(
        &mut src,
        Commands::Save {
            path: "a.md".to_string(),
            body: Some("x".to_string()),
            body_file: None,
            based: Some("2026-09-01 11:00:00".to_string()),
            force: false,
            rename: None,
            notebook: None,
        },
        true,
    );
    match json_clash {
        Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_CONFLICT),
        other => panic!("expected exit 3 for json conflict, got {other:?}"),
    }

    // 3) new 空正文与带斜杠标题配合 --dir 均返回退出码 1
    let empty_body = dispatch_command(
        &mut src,
        Commands::New {
            target: Some("标题".to_string()),
            title: None,
            dir: None,
            body: Some("   \n\t ".to_string()),
            body_file: None,
            notebook: None,
        },
        false,
    );
    match empty_body {
        Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_USAGE),
        other => panic!("expected exit 1 for empty body, got {other:?}"),
    }

    let slash_title = dispatch_command(
        &mut src,
        Commands::New {
            target: Some("a/b".to_string()),
            title: None,
            dir: Some("会议".to_string()),
            body: Some("正文".to_string()),
            body_file: None,
            notebook: None,
        },
        false,
    );
    match slash_title {
        Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_USAGE),
        other => panic!("expected exit 1 for slash title with --dir, got {other:?}"),
    }

    // 4) read 同时给 --section 与 --lines 时，只发 lines 不发 section
    dispatch_command(
        &mut src,
        Commands::Read {
            path: "a.md".to_string(),
            notebook: None,
            section: Some("标题".to_string()),
            lines: Some("1-2".to_string()),
        },
        false,
    )
    .expect("read with both section and lines");
    let reqs = log.lock().unwrap();
    let raw_req = reqs
        .iter()
        .rev()
        .find(|r| r.path.starts_with("/__raw"))
        .expect("raw request recorded");
    assert!(raw_req.path.contains("lines=1-2"));
    assert!(!raw_req.path.contains("section="));
}

#[test]
fn test_offline_blocks_hidden_amnote_dotdot_and_symlinks() {
    use std::os::unix::fs::symlink;

    let _lock = ENV_LOCK.lock().unwrap();
    let vault_dir = build_synced_vault("offline_block_hidden");
    let sup_dir = TempDir::new("offline_block_sup");
    let root = vault_dir.path();
    let root_str = root.to_str().unwrap();

    // 在库内放置 .amnote、隐藏目录、工具保留目录以及库内指向它们的符号链接
    fs::create_dir_all(root.join(".amnote")).unwrap();
    fs::create_dir_all(root.join(".hidden")).unwrap();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::create_dir_all(root.join("_编辑备份")).unwrap();
    fs::create_dir_all(root.join("__pycache__")).unwrap();

    fs::write(root.join(".amnote/secret.md"), "# AMNOTE_SECRET\nsecret\n").unwrap();
    fs::write(root.join(".hidden/secret.md"), "# HIDDEN_SECRET\nsecret\n").unwrap();
    fs::write(root.join("_编辑备份/old.md"), "# BACKUP_SECRET\nsecret\n").unwrap();
    fs::write(root.join("__pycache__/cache.md"), "# PYCACHE_SECRET\nsecret\n").unwrap();

    symlink(
        root.join(".amnote/secret.md"),
        root.join("项目/link_to_amnote.md"),
    )
    .unwrap();
    symlink(
        root.join(".hidden/secret.md"),
        root.join("项目/link_to_hidden.md"),
    )
    .unwrap();

    let off = OfflineClient::new(root_str).expect("open offline client");
    let blocked_paths = [
        ".amnote/secret.md",
        ".hidden/secret.md",
        "sub/../.hidden/secret.md",
        "sub/../财务/报销.md",
        "./财务/报销.md",
        "财务//报销.md",
        "财务\\报销.md",
        "_编辑备份/old.md",
        "__pycache__/cache.md",
        "项目/link_to_amnote.md",
        "项目/link_to_hidden.md",
    ];

    for bad in blocked_paths {
        let r_read = off.read(bad, None, None).unwrap();
        assert_eq!(r_read["ok"], false, "offline read must reject {bad}: {r_read}");
        assert!(!r_read.to_string().contains("SECRET"));

        let r_out = off.outline(bad).unwrap();
        assert_eq!(r_out["ok"], false, "offline outline must reject {bad}: {r_out}");
        assert!(!r_out.to_string().contains("SECRET"));

        let r_lnk = off.links(bad).unwrap();
        assert_eq!(r_lnk["ok"], false, "offline links must reject {bad}: {r_lnk}");
        assert!(!r_lnk.to_string().contains("SECRET"));
    }

    // 经由 dispatch_command 与完整离线 CLI（run_cli）同样必须返回非 0 退出码
    let mut src = DataSource::Offline(off);
    for bad in [
        ".amnote/secret.md",
        ".hidden/secret.md",
        "sub/../.hidden/secret.md",
        "项目/link_to_amnote.md",
    ] {
        let err_read = dispatch_command(
            &mut src,
            Commands::Read {
                path: bad.to_string(),
                notebook: None,
                section: None,
                lines: None,
            },
            false,
        );
        match err_read {
            Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_REJECTED),
            other => panic!("expected EXIT_REJECTED for offline read {bad}, got {other:?}"),
        }

        let err_out = dispatch_command(
            &mut src,
            Commands::Outline {
                path: bad.to_string(),
                notebook: None,
            },
            false,
        );
        match err_out {
            Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_REJECTED),
            other => panic!("expected EXIT_REJECTED for offline outline {bad}, got {other:?}"),
        }

        let err_lnk = dispatch_command(
            &mut src,
            Commands::Links {
                path: bad.to_string(),
                notebook: None,
            },
            false,
        );
        match err_lnk {
            Err(CliError::Fail { code, .. }) => assert_eq!(code, EXIT_REJECTED),
            other => panic!("expected EXIT_REJECTED for offline links {bad}, got {other:?}"),
        }
    }

    // 屏蔽本机可能运行中的门户，端到端验证 run_cli 离线退出码
    let _env = EnvGuard::set(&[
        ("AMNOTE_PORT", None),
        ("AMNOTE_SUPPORT_DIR", Some(sup_dir.path().to_str().unwrap())),
        ("AMNOTE_PORT_FILE", None),
    ]);
    let to_os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
    for bad in [
        ".amnote/secret.md",
        ".hidden/secret.md",
        "sub/../.hidden/secret.md",
    ] {
        let code = run_cli(to_os(&["amnote", "--vault", root_str, "read", bad]));
        assert_ne!(code, EXIT_OK, "run_cli offline read {bad} must fail");
        assert_eq!(code, EXIT_REJECTED);
    }

    // 对照：正常文档路径离线 CLI 正常退出码 0
    assert_eq!(
        run_cli(to_os(&["amnote", "--vault", root_str, "read", "财务/报销.md"])),
        EXIT_OK
    );
}
