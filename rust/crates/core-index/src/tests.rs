use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use core_fs::{archive_read, journal_read, list_archives, SRC_AGENT, SRC_EXTERNAL, SRC_PORTAL};
use core_i18n::Lang;
use serde_json::json;

use crate::*;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let raw = std::env::temp_dir().join(format!("amnote-core-index-{tag}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&raw);
        fs::create_dir_all(&raw).expect("create temp test dir");
        let real = fs::canonicalize(&raw).expect("canonicalize temp test dir");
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

fn demo_vault_source() -> PathBuf {
    // rust/crates/core-index -> ../../../examples/demo-vault
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("examples")
        .join("demo-vault")
}

fn copy_dir_recursive(src: &Path, dst: &Path, skip_amnote: bool) {
    fs::create_dir_all(dst).expect("mkdir dst");
    for entry in fs::read_dir(src).expect("read_dir src").flatten() {
        let name = entry.file_name();
        if skip_amnote && name == ".amnote" {
            continue;
        }
        let sp = entry.path();
        let dp = dst.join(&name);
        let meta = fs::symlink_metadata(&sp).expect("lstat src");
        if meta.is_dir() {
            copy_dir_recursive(&sp, &dp, skip_amnote);
        } else if meta.is_file() {
            fs::copy(&sp, &dp).expect("copy file");
        }
    }
}

fn mkfifo(path: &Path) {
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
}

fn set_file_mtime(path: &Path, unix_secs: i64) {
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    let ts = [
        libc::timespec {
            tv_sec: unix_secs,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: unix_secs,
            tv_nsec: 0,
        },
    ];
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) };
    assert_eq!(rc, 0, "utimensat failed: {}", std::io::Error::last_os_error());
}

fn make_vault(root: &Path) -> Vault {
    Vault::new(
        secrets_token(),
        root,
        "",
        NB_COLORS[0],
        "",
        false,
        Some(true),
    )
}

// ── 1. 配置默认项、三语校验、规则判定与缓存 ────────────────────────

#[test]
fn test_config_defaults_trilingual_validation_rules_and_cache() {
    let cfg = default_config();
    assert_eq!(cfg.skip_dir_keywords.len(), 11);
    assert_eq!(cfg.noise_dirs.len(), 15);
    // 核对 v5.21/v5.22 新增的 10 条默认噪声目录
    for expected in [
        ".venv",
        "venv",
        "build",
        "target",
        ".next",
        ".cache",
        ".agents",
        ".playwright-mcp",
        ".playwright-cli",
        ".Trash",
    ] {
        assert!(
            cfg.noise_dirs.iter().any(|d| d == expected),
            "missing default noise dir: {expected}"
        );
    }
    assert_eq!(cfg.port_range, [8870, 8900]);
    assert_eq!(cfg.quick_notes_dir, "随手记");
    assert_eq!(EDITABLE.len(), 6);

    // 三语校验（含英文与香港繁体括号 gloss）
    let bad = json!({
        "噪声目录": "not-an-array",
        "端口范围": [9000, 8000],
        "跳过目录关键词": []
    });
    let (c_zh, p_zh) = validate_config(&bad, Lang::ZhHans);
    let (_, p_en) = validate_config(&bad, Lang::En);
    let (_, p_hk) = validate_config(&bad, Lang::ZhHk);

    // 允许清空「跳过目录关键词」，不报错
    assert!(c_zh.skip_dir_keywords.is_empty());
    // 非法项回落默认值
    assert_eq!(c_zh.noise_dirs.len(), 15);
    assert_eq!(c_zh.port_range, [8870, 8900]);
    assert_eq!(p_zh.len(), 2);
    assert_eq!(p_en.len(), 2);
    assert_eq!(p_hk.len(), 2);
    assert!(p_en[0].contains("(ignored folders)"), "got: {}", p_en[0]);
    assert!(p_en[1].contains("(port range)"), "got: {}", p_en[1]);
    assert!(p_hk[0].contains("（忽略的資料夾）"), "got: {}", p_hk[0]);
    assert!(p_hk[1].contains("（連接埠範圍）"), "got: {}", p_hk[1]);

    // 空端口范围单独提示「是空的」
    let (_, p_empty_pr) = validate_config(&json!({"端口范围": []}), Lang::En);
    assert_eq!(p_empty_pr.len(), 1);
    assert!(p_empty_pr[0].contains("is empty"), "got: {}", p_empty_pr[0]);

    // Rules 判定
    let rules = Rules::default();
    assert!(rules.should_skip(".amnote/config.json"));
    assert!(rules.should_skip("项目归档/旧笔记.md"));
    assert!(rules.should_skip("笔记/_草稿.md"));
    assert!(rules.should_skip("笔记/.hidden.md"));
    assert!(!rules.should_skip("笔记/正常.md"));

    assert!(rules.is_noise(".venv/readme.md"));
    assert!(rules.is_noise("sub/target/out.md"));
    assert!(rules.is_noise("笔记/.DS_Store"));
    assert!(rules.is_noise("template.html"));
    assert!(!rules.is_noise("my_target/doc.md")); // 噪声目录整段同名，不是子串

    assert!(rules.is_indexable("笔记/正常.md"));
    assert!(rules.is_indexable("报表/数据.xlsx"));
    assert!(!rules.is_indexable("报表/~$临时.xlsx"));
    assert!(!rules.is_indexable(".md"));
    assert!(!rules.is_indexable("笔记/图.png"));
    assert!(!rules.is_indexable(".venv/a.md"));

    // ConfigCache 按 (mtime_ns, size) 缓存与自动失效 + write_config_patch 保留旧键
    let tmp = TempDir::new("cfg");
    let cfg_path = tmp.path().join(".amnote").join("config.json");
    fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    fs::write(
        &cfg_path,
        r#"{"_说明":"keep me","旧键":123,"随手记目录":"Inbox"}"#,
    )
    .unwrap();

    let mut cache = ConfigCache::new();
    assert_eq!(cache.get_config(&cfg_path).quick_notes_dir, "Inbox");

    let probs = write_config_patch(
        &cfg_path,
        &json!({"随手记目录": "速记", "端口范围": [8880, 8890]}),
        Lang::ZhHans,
    )
    .expect("patch config");
    assert!(probs.is_empty());
    let updated = cache.get_config(&cfg_path);
    assert_eq!(updated.quick_notes_dir, "速记");
    assert_eq!(updated.port_range, [8880, 8890]);
    let raw_saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(raw_saved["_说明"], "keep me");
    assert_eq!(raw_saved["旧键"], 123);

    // config.json 为 FIFO 时不阻塞
    let fifo_cfg = tmp.path().join("fifo.json");
    mkfifo(&fifo_cfg);
    let t0 = Instant::now();
    let (_, fifo_probs) = load_config(&fifo_cfg, Lang::ZhHans);
    assert!(!fifo_probs.is_empty());
    assert!(t0.elapsed() < Duration::from_millis(500));
}

// ── 2. demo-vault 完整同步 + 老 Python 库自动回填 2-gram 表 ─────────

#[test]
fn test_demo_vault_sync_and_legacy_python_db_bigram_backfill() {
    let src = demo_vault_source();
    assert!(src.is_dir(), "demo-vault not found at {}", src.display());

    // 场景 A：全新无 .amnote 拷贝 demo-vault，完整建库落盘
    let tmp_fresh = TempDir::new("demo-fresh");
    copy_dir_recursive(&src, tmp_fresh.path(), true);
    let v_fresh = make_vault(tmp_fresh.path());

    let rep = sync_vault(&v_fresh).expect("sync demo-vault fresh");
    assert!(rep.ok);
    assert!(rep.first_run);
    assert_eq!(rep.indexed, 4);
    assert_eq!(rep.added, 4);
    assert_eq!(rep.journal_written, 0); // 首次建库不写流水

    let con = connect_ro(&v_fresh).expect("open ro after sync");
    assert!(is_bigram_index_ready(&con), "2-gram table must be ready");
    let n_docs: i64 = con
        .query_row("SELECT COUNT(*) FROM 文档", [], |r| r.get(0))
        .unwrap();
    let n_ids: i64 = con
        .query_row("SELECT COUNT(*) FROM 文档_id", [], |r| r.get(0))
        .unwrap();
    let n_bi: i64 = con
        .query_row("SELECT COUNT(*) FROM 文档_bi", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n_docs, 4);
    assert_eq!(n_ids, 4);
    assert!(n_bi > 20);
    assert!(!meta_get(&con, "上次同步", "").is_empty());
    assert!(!meta_get(&con, "基线时间", "").is_empty());
    assert_eq!(meta_get(&con, "树版本", ""), "1");
    drop(con);

    // 验证搜索 demo-vault 内容
    let r = search(
        &v_fresh,
        &SearchOptions {
            query: "整理书桌".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.total, 1);
    assert_eq!(r.results[0].path, "笔记/周末计划.md");

    // 场景 B：带原 Python 版 fulltext.db 的 demo-vault（无 文档_bi 表）
    let tmp_legacy = TempDir::new("demo-legacy");
    copy_dir_recursive(&src, tmp_legacy.path(), false);
    let v_legacy = make_vault(tmp_legacy.path());
    if v_legacy.db_path().exists() {
        // 同步前只读搜索应优雅回落 LIKE，不报错也不改库
        let ro_con = connect_ro(&v_legacy).expect("ro open legacy python db");
        assert!(!is_bigram_index_ready(&ro_con));
        drop(ro_con);

        let before = search(
            &v_legacy,
            &SearchOptions {
                query: "周末计划".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(before.total, 1);

        // 首次可写同步自动创建并回填 文档_id / 文档_bi
        let rep2 = sync_vault(&v_legacy).expect("sync legacy db");
        assert!(rep2.ok);
        let ro_after = connect_ro(&v_legacy).unwrap();
        assert!(
            is_bigram_index_ready(&ro_after),
            "legacy db must auto-backfill 2-gram table on first writable sync"
        );
        drop(ro_after);

        let after_bi = search(
            &v_legacy,
            &SearchOptions {
                query: "周末计划".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let after_like = search_like_only(
            &v_legacy,
            &SearchOptions {
                query: "周末计划".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(after_bi.results, after_like.results);
    }
}

// ── 3. 中文 2-gram 精准搜索、两档排序、<template> 剔除、与 LIKE 100% 一致 ──

#[test]
fn test_search_chinese_2gram_tier1_template_strip_and_exact_like_parity() {
    let tmp = TempDir::new("search");
    let root = tmp.path();
    fs::create_dir_all(root.join("客服")).unwrap();
    fs::create_dir_all(root.join("网页")).unwrap();
    fs::create_dir_all(root.join("notes")).unwrap();

    // Note A：文件名包含全部两词（退货 + 话术）→ 第一档优先
    let p_a = root.join("退货话术指南.md");
    fs::write(&p_a, "# 简短指南\n\n基本说明。\n").unwrap();

    // Note B：正文高频出现 30 次「退货」和「话术」，但文件名不包含 → 第二档
    let p_b = root.join("客服").join("详细流程.md");
    let repeated = "客户咨询退货与话术标准流程。\n".repeat(30);
    fs::write(&p_b, format!("# 客服流程\n\n## 处理要点\n{repeated}")).unwrap();

    // Note C：只含「退货」，不含「话术」
    let p_c = root.join("客服").join("仅退货.md");
    fs::write(&p_c, "# 仅退货\n\n这里只讨论退货条件，不涉及沟通脚本。\n").unwrap();

    // Note D：故意拼凑分散的 2-gram（退货 + 货话 + 话术 拆散）验证搜索「退货话术」0 假阳性！
    let p_d = root.join("客服").join("拆散词.md");
    fs::write(&p_d, "# 边界测试\n\n前半段是退货，中间写货话，末尾写话术。\n").unwrap();

    // Note E：HTML 含 <template>、<script>、大段 base64，校验彻底剔除
    let p_e = root.join("网页").join("政策页.html");
    let b64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        .repeat(40);
    fs::write(
        &p_e,
        format!(
            "<!doctype html><html><head><title>退货政策页</title>\
             <script>const secret = '脚本密文不可搜';</script></head>\
             <body><template><p>隐藏模板口令不可搜</p></template>\
             <main><p>正文包含退货流程与{b64}结束。</p></main></body></html>"
        ),
    )
    .unwrap();

    // Note F：ASCII 大小写不敏感
    let p_f = root.join("notes").join("Creative_Day_Plan.md");
    fs::write(&p_f, "# Launch\n\nPrepare assets for review.\n").unwrap();

    // 写入明确 mtime 便于验证第一档与 sort=mtime
    set_file_mtime(&p_a, 1_750_000_100);
    set_file_mtime(&p_b, 1_750_000_500);
    set_file_mtime(&p_c, 1_750_000_200);
    set_file_mtime(&p_d, 1_750_000_300);
    set_file_mtime(&p_e, 1_750_000_400);
    set_file_mtime(&p_f, 1_750_000_600);

    let vault = make_vault(root);
    let rep = sync_vault(&vault).expect("sync search vault");
    assert_eq!(rep.indexed, 6);

    // 1) 确认 2-gram 表已就绪
    let ro = connect_ro(&vault).unwrap();
    assert!(is_bigram_index_ready(&ro));
    drop(ro);

    // 2) 两字中文「退货」
    let r_tuihuo = search(
        &vault,
        &SearchOptions {
            query: "退货".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_tuihuo.total, 5); // A, B, C, D, E

    // 3) 多词 AND「退货 话术」：Note A 必须排第一档且压过正文出现 30 次的 Note B！
    let r_and = search(
        &vault,
        &SearchOptions {
            query: "退货 话术".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_and.total, 3); // A, B, D（C 和 E 不含「话术」）
    assert_eq!(r_and.results[0].path, "退货话术指南.md");
    assert_eq!(r_and.results[0].tier, 1);
    assert!(r_and.results[0].score > 10.0);
    assert_eq!(r_and.results[1].path, "客服/详细流程.md");
    assert_eq!(r_and.results[1].tier, 2);
    // 验证片段附带小节标题
    assert!(
        r_and.results[1]
            .snippets
            .iter()
            .any(|s| s.section.as_deref() == Some("处理要点")),
        "expected snippet section heading"
    );

    // 4) 连续四字「退货话术」：Note D 拥有「退货」「货话」「话术」全部 2-gram，
    //    但内存精确校验必须淘汰它（0 假阳性），只命中 Note A！
    let r_exact4 = search(
        &vault,
        &SearchOptions {
            query: "退货话术".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_exact4.total, 1);
    assert_eq!(r_exact4.results[0].path, "退货话术指南.md");

    // 5) <template> 与 <script> 必须彻底剔除
    for forbidden in ["隐藏模板口令", "脚本密文"] {
        let rf = search(
            &vault,
            &SearchOptions {
                query: forbidden.into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rf.total, 0, "{forbidden} must not be indexed");
    }
    let r_html = search(
        &vault,
        &SearchOptions {
            query: "退货政策页".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r_html.total, 1);
    assert_eq!(r_html.results[0].path, "网页/政策页.html");

    // 6) 全量对照：2-gram 加速查询与传统 SQLite LIKE 100% 逐条一致！
    let cases = [
        SearchOptions {
            query: "退货".into(),
            ..Default::default()
        },
        SearchOptions {
            query: "退货 话术".into(),
            ..Default::default()
        },
        SearchOptions {
            query: "退货话术".into(),
            ..Default::default()
        },
        SearchOptions {
            query: "退货".into(),
            subdir: "客服".into(),
            ..Default::default()
        },
        SearchOptions {
            query: "退货".into(),
            types: vec!["html".into()],
            ..Default::default()
        },
        SearchOptions {
            query: "退货".into(),
            sort: "mtime".into(),
            limit: 3,
            offset: 1,
            ..Default::default()
        },
        SearchOptions {
            query: "creative_day".into(),
            ..Default::default()
        },
        SearchOptions {
            query: "退".into(), // 单字回落 LIKE
            ..Default::default()
        },
        SearchOptions {
            query: "退货 流程".into(),
            since: Some("2025-01-01".into()),
            ..Default::default()
        },
    ];
    for opts in &cases {
        let fast = search(&vault, opts).expect("2-gram search");
        let slow = search_like_only(&vault, opts).expect("LIKE search");
        assert_eq!(fast.total, slow.total, "total mismatch for {:?}", opts.query);
        assert_eq!(
            fast.results.len(),
            slow.results.len(),
            "len mismatch for {:?}",
            opts.query
        );
        for (a, b) in fast.results.iter().zip(slow.results.iter()) {
            assert_eq!(a.path, b.path, "path mismatch for {:?}", opts.query);
            assert_eq!(a.tier, b.tier);
            assert_eq!(a.hits, b.hits);
            assert_eq!(a.modified_at, b.modified_at);
            assert_eq!(a.snippets, b.snippets);
            assert!((a.score - b.score).abs() <= 0.01);
        }
    }
}

// ── 4. 只读绝不建空库 + FIFO -journal 守卫 + 扫盘跳过符号链接/FIFO ──

#[test]
fn test_readonly_never_creates_empty_db_and_guards_special_files() {
    let tmp = TempDir::new("ro-guard");
    let root = tmp.path();
    fs::write(root.join("note.md"), "# 标题\n\n正文内容。\n").unwrap();

    let vault = make_vault(root);

    // 1) 库不存在时：connect_ro 立刻返回 NotFound，绝不建 .amnote 或空库
    assert!(matches!(connect_ro(&vault), Err(DbError::NotFound(_))));
    assert!(!root.join(".amnote").exists());

    let st = index_status(&vault, false);
    assert_eq!(st.status, "未建库");
    assert_eq!(st.count, 0);
    assert!(!root.join(".amnote").exists());

    let empty_search = search(
        &vault,
        &SearchOptions {
            query: "正文".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(empty_search.total, 0);
    assert_eq!(empty_search.status.status, "未建库");
    assert!(!root.join(".amnote").exists());

    // 2) 扫盘跳过符号链接、FIFO、噪声目录
    let outside = TempDir::new("outside");
    fs::write(outside.path().join("leak.md"), "secret").unwrap();
    symlink(outside.path().join("leak.md"), root.join("sym.md")).unwrap();
    symlink(outside.path(), root.join("sym_dir")).unwrap();
    mkfifo(&root.join("trap.md"));
    fs::create_dir_all(root.join(".venv")).unwrap();
    fs::write(root.join(".venv").join("ignored.md"), "ignored").unwrap();

    let t0 = Instant::now();
    let (files_opt, fp1) = scan_files_and_fp(&vault, true);
    assert!(t0.elapsed() < Duration::from_millis(500));
    let files = files_opt.unwrap();
    assert_eq!(files.len(), 1);
    assert!(files.contains_key("note.md"));
    assert_eq!(fp1.count, 1);

    // 修改文件后指纹立刻变化
    fs::write(root.join("note.md"), "# 标题\n\n正文内容已修改加长。\n").unwrap();
    let (_, fp2) = scan_files_and_fp(&vault, false);
    assert!(!fp1.same_as(&fp2));
    assert_ne!(fp1.fp_mtime.to_bits(), fp2.fp_mtime.to_bits());

    // 3) 建库后在 fulltext.db-journal 放置 FIFO：只读立刻报错不卡，可写自动清理后打开
    sync_vault(&vault).expect("initial sync");
    let mut jp_os = vault.db_path().as_os_str().to_os_string();
    jp_os.push("-journal");
    let journal_trap = PathBuf::from(jp_os);
    mkfifo(&journal_trap);

    let t1 = Instant::now();
    assert!(connect_ro(&vault).is_err(), "ro must reject FIFO -journal");
    assert!(t1.elapsed() < Duration::from_millis(500));

    let rw_con = connect_rw(&vault).expect("rw must unlink FIFO -journal and open");
    assert!(!journal_trap.exists());
    drop(rw_con);
}

// ── 5. 真实 macOS FSEvents 实时监听：写盘 1 秒内自动入库可搜到 ────

#[test]
fn test_fsevents_realtime_watcher_indexes_new_md_within_1s() {
    let tmp = TempDir::new("fsevents");
    let root = tmp.path();
    fs::write(root.join("init.md"), "# 初始文档\n\n基线内容。\n").unwrap();

    let vault = Arc::new(make_vault(root));
    let init_rep = sync_vault(&vault).expect("init sync");
    assert_eq!(init_rep.indexed, 1);

    let sync_hits = Arc::new(AtomicUsize::new(0));
    let cb_hits = Arc::clone(&sync_hits);
    let watcher = VaultWatcher::with_config(WatcherConfig {
        debounce: Duration::from_millis(150),
        auto_sync: true,
        on_sync: Some(Arc::new(move |_v, res| {
            if res.is_ok() {
                cb_hits.fetch_add(1, Ordering::SeqCst);
            }
        })),
    });
    watcher
        .watch_vault(Arc::clone(&vault))
        .expect("mount FSEvents watcher");
    assert_eq!(watcher.watched_count(), 1);
    assert!(watcher.is_watching(&vault.vid));

    // 稍等 FSEvents 流就绪，同时预热缓存指纹验证之后会被失效
    let fp_before = vault_fingerprint(&vault, false);
    assert_eq!(fp_before.count, 1);
    thread::sleep(Duration::from_millis(120));

    // 不做任何手动轮询或 sync_vault：直接往磁盘写一份新 .md
    let write_start = Instant::now();
    fs::write(
        root.join("实时感知测试.md"),
        "# 实时感知\n\n触发星际跃迁密语入库验证。\n",
    )
    .unwrap();

    let mut found = false;
    let mut elapsed = Duration::ZERO;
    let deadline = write_start + Duration::from_secs(1);
    while Instant::now() < deadline {
        if let Ok(res) = search(
            &vault,
            &SearchOptions {
                query: "星际跃迁".into(),
                ..Default::default()
            },
        ) {
            if res.total == 1 && res.results[0].path == "实时感知测试.md" {
                found = true;
                elapsed = write_start.elapsed();
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }

    assert!(
        found,
        "FSEvents watcher failed to index newly written .md within 1s (sync_hits={})",
        sync_hits.load(Ordering::SeqCst)
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "indexing took too long: {elapsed:?}"
    );

    // 验证 .amnote/ 自身写库事件不会触发无限自激同步循环
    let settled_count = sync_hits.load(Ordering::SeqCst);
    thread::sleep(Duration::from_millis(450));
    let after_idle_count = sync_hits.load(Ordering::SeqCst);
    assert!(
        after_idle_count <= settled_count + 1,
        "watcher self-triggered loop: settled={settled_count}, after_idle={after_idle_count}"
    );

    // 动态卸载
    assert!(watcher.unwatch_vault(&vault.vid));
    assert_eq!(watcher.watched_count(), 0);
}

// ── 6. 外部修改留档 + 门户/Agent 写入活表与流水来源判定 ───────────

#[test]
fn test_external_vs_portal_vs_agent_backup_and_journal_sources() {
    let tmp = TempDir::new("journal-bak");
    let root = tmp.path();
    fs::write(root.join("ext.md"), "# 外部\n\nv1 外部原文\n").unwrap();
    fs::write(root.join("portal.md"), "# 门户\n\nv1 门户原文\n").unwrap();
    fs::write(root.join("agent.md"), "# 代理\n\nv1 代理原文\n").unwrap();

    let vault = make_vault(root);
    let r0 = sync_vault(&vault).expect("first sync");
    assert!(r0.first_run);
    assert_eq!(r0.journal_written, 0);

    // 1) 外部直接修改 ext.md（不调 note_portal_write）
    fs::write(root.join("ext.md"), "# 外部\n\nv2 外部新内容较长\n").unwrap();

    // 2) 门户保存 portal.md（先调 note_portal_write(None)）
    note_portal_write(&vault, "portal.md", None);
    fs::write(root.join("portal.md"), "# 门户\n\nv2 门户新内容较长\n").unwrap();

    // 3) Agent 保存 agent.md（先调 note_portal_write(Some("CLI-Bot"))）
    note_portal_write(&vault, "agent.md", Some("CLI-Bot"));
    fs::write(root.join("agent.md"), "# 代理\n\nv2 代理新内容较长\n").unwrap();

    let r1 = sync_vault(&vault).expect("second sync");
    assert!(!r1.first_run);
    assert_eq!(r1.changed, 3);
    assert_eq!(r1.journal_written, 3);

    // 外部修改必须自动生成 .amnote/backups/ 留档，内容为旧版原文
    let ext_archives = list_archives(&vault.real_root(), "ext.md", &vault.name());
    assert_eq!(ext_archives.len(), 1);
    let archived_body =
        archive_read(&vault.real_root(), &ext_archives[0].name).expect("read archive");
    assert_eq!(archived_body, "# 外部\n\nv1 外部原文\n");

    // 门户和 Agent 修改不应由 sync 重复补留档
    assert!(list_archives(&vault.real_root(), "portal.md", &vault.name()).is_empty());
    assert!(list_archives(&vault.real_root(), "agent.md", &vault.name()).is_empty());

    // 校验 changes.jsonl 中三条记录的来源与留档字段
    let entries = journal_read(&vault.journal_path(), 0, 50).expect("read journal");
    assert_eq!(entries.len(), 3);
    let by_path: std::collections::HashMap<_, _> =
        entries.iter().map(|e| (e.path.as_str(), e)).collect();

    assert_eq!(by_path["ext.md"].source, SRC_EXTERNAL);
    assert_eq!(by_path["ext.md"].event, "修改");
    assert_eq!(
        by_path["ext.md"].archive.as_deref(),
        Some(ext_archives[0].name.as_str())
    );
    assert!(by_path["ext.md"].agent.is_none());

    assert_eq!(by_path["portal.md"].source, SRC_PORTAL);
    assert_eq!(by_path["portal.md"].archive.as_deref(), Some(""));
    assert!(by_path["portal.md"].agent.is_none());

    assert_eq!(by_path["agent.md"].source, SRC_AGENT);
    assert_eq!(by_path["agent.md"].agent.as_deref(), Some("CLI-Bot"));

    // agent_marks 仅认出 agent.md
    let marks = agent_marks(&vault);
    assert_eq!(marks.get("agent.md").map(String::as_str), Some("CLI-Bot"));
    assert!(!marks.contains_key("ext.md"));
    assert!(!marks.contains_key("portal.md"));

    // 4) 门户删除 portal.md：先 note_portal_move 再删文件 → 来源记「门户」且仍自动留档
    note_portal_move(&vault, "portal.md", None);
    fs::remove_file(root.join("portal.md")).unwrap();
    let r2 = sync_vault(&vault).expect("third sync after delete");
    assert_eq!(r2.removed, 1);

    let del_archives = list_archives(&vault.real_root(), "portal.md", &vault.name());
    assert_eq!(del_archives.len(), 1);
    assert_eq!(
        archive_read(&vault.real_root(), &del_archives[0].name).as_deref(),
        Some("# 门户\n\nv2 门户新内容较长\n")
    );
    let latest = journal_read(&vault.journal_path(), 3, 10).unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].event, "删除");
    assert_eq!(latest[0].source, SRC_PORTAL);
    assert_eq!(
        latest[0].archive.as_deref(),
        Some(del_archives[0].name.as_str())
    );
}

// ── 7. 地图、树、反链、死链、最近改动、since_ts、瘦身与多本注册表 ──

#[test]
fn test_map_tree_links_recent_since_compact_and_multivault_registry() {
    let tmp = TempDir::new("map-multi");
    let sup = tmp.path().join("support");
    let nb_json = sup.join("notebooks.json");
    let v1_dir = tmp.path().join("工作");
    let v2_dir = tmp.path().join("读书");
    let v2_relocated = tmp.path().join("阅读新址");
    fs::create_dir_all(v1_dir.join("项目")).unwrap();
    fs::create_dir_all(v1_dir.join("随手记")).unwrap();
    fs::create_dir_all(v2_dir.join("书评")).unwrap();
    fs::create_dir_all(&v2_relocated).unwrap();

    fs::write(
        v1_dir.join("索引.md"),
        "# 总览\n\n参见 [计划](项目/计划.md)、[[目标笔记]] 和 [缺失](项目/不存在.md)。\n",
    )
    .unwrap();
    fs::write(
        v1_dir.join("项目").join("计划.md"),
        "# 季度计划\n\n第一段介绍核心目标与交付里程碑，确保超过二十四个字便于生成摘要。\n",
    )
    .unwrap();
    fs::write(
        v1_dir.join("项目").join("目标笔记.md"),
        "# 目标笔记\n\n包含共同关键词：复盘。\n",
    )
    .unwrap();
    fs::write(
        v1_dir.join("随手记").join("灵感.md"),
        "# 随手灵感\n\n今天想到一个新点子。\n",
    )
    .unwrap();
    fs::write(
        v1_dir.join("数据.csv"),
        "产品,说明\nA款,复盘数据表\n",
    )
    .unwrap();
    fs::write(v1_dir.join("AGENTS.md"), "# 说明书\n\n不进地图。\n").unwrap();

    fs::write(
        v2_dir.join("书评").join("思考快与慢.md"),
        "# 思考快与慢\n\n读书复盘与双系统认知笔记。\n",
    )
    .unwrap();

    // since_ts 测试
    assert!(since_ts(None).unwrap().is_none());
    assert!(since_ts(Some("  ")).unwrap().is_none());
    let seven_days = since_ts(Some("7")).unwrap().unwrap();
    assert!(seven_days > 0.0);
    let d1 = since_ts(Some("2026-09-01")).unwrap().unwrap();
    let d2 = since_ts(Some("20260901")).unwrap().unwrap();
    assert!((d1 - d2).abs() < 1.0);
    assert!(since_ts(Some("2026090199")).is_err());
    assert!(since_ts(Some("not-a-date")).is_err());

    // 启动单本注册表（带 notebooks.json 持久化）
    let reg = VaultRegistry::boot(
        std::slice::from_ref(&v1_dir),
        Some(sup.clone()),
        Some(nb_json.clone()),
        false,
        Lang::ZhHans,
    )
    .expect("boot single vault");
    assert!(!reg.is_multi());
    assert_eq!(reg.mode_str(), "单");
    assert!(reg.is_persistent());

    let v1 = reg.main_vault().unwrap();
    assert_eq!(reg.out_path(&v1, "项目/计划.md"), "项目/计划.md");
    let (_, rel_single) = reg.resolve_path("项目/计划.md", Lang::ZhHans).unwrap();
    assert_eq!(rel_single, "项目/计划.md");

    sync_vault(&v1).expect("sync v1");

    // index_status: fast=false vs fast=true
    let st_full = index_status(&v1, false);
    assert_eq!(st_full.status, "就绪");
    assert_eq!(st_full.count, 6);
    assert_eq!(st_full.no_text_layer, Some(0));
    assert!(st_full.tree_version.is_none());

    let st_fast = index_status(&v1, true);
    assert_eq!(st_fast.status, "就绪");
    assert!(st_fast.no_text_layer.is_none());
    assert_eq!(st_fast.tree_version.as_deref(), Some("1"));

    // 反链、死链与 links_for_doc
    assert_eq!(backlinks(&v1, "项目/计划.md", "季度计划", "计划"), vec!["索引.md"]);
    assert_eq!(
        backlinks(&v1, "项目/目标笔记.md", "目标笔记", "目标笔记"),
        vec!["索引.md"]
    );
    let dl = deadlinks(&v1);
    assert_eq!(dl.len(), 1);
    assert_eq!(dl[0].source, "索引.md");
    assert_eq!(dl[0].target, "项目/不存在.md");
    assert_eq!(dl[0].text, "缺失");

    let (outs, backs) = links_for_doc(&v1, "索引.md").unwrap();
    assert_eq!(outs.len(), 3);
    assert!(backs.is_empty());
    assert!(outs.iter().any(|o| o.target == "项目/计划.md" && o.exists));
    assert!(outs.iter().any(|o| o.target == "目标笔记" && o.exists));
    assert!(outs.iter().any(|o| o.target == "项目/不存在.md" && !o.exists));

    // map_rows / map_text / vault_map
    let map_res = vault_map(&v1, false, "", MAP_MAX, 0, MAP_BUDGET).unwrap();
    assert!(map_res.ok);
    assert!(!map_res.truncated);
    assert!(map_res.map.contains("# 笔记库地图 · 工作"));
    assert!(map_res.map.contains("## 最近改动"));
    assert!(map_res.map.contains("## 目录"));
    assert!(map_res.map.contains("项目/（2 篇）"));
    assert!(!map_res.map.contains("AGENTS.md")); // MAP_SKIP 排除
    assert_eq!(map_res.doc_count, 5); // 6 篇减去 AGENTS.md

    // tree_rows 与 recent_docs
    let tree = tree_rows(&v1).unwrap();
    assert!(tree.ok);
    assert_eq!(tree.quick_notes.len(), 1);
    assert_eq!(tree.quick_notes[0].title, "随手灵感");
    assert!(tree.dirs.iter().any(|d| d.name == "项目" && d.count == 2));

    let recent_md = recent_docs(&v1, 7, 10, &["md".into()]).unwrap();
    assert!(!recent_md.is_empty());
    assert!(recent_md.iter().all(|d| d.kind == "md"));

    // compact_vault（重抽 CSV、清理重复原文、VACUUM 且不污染流水）
    {
        let con = connect_rw(&v1).unwrap();
        con.execute("UPDATE 文档 SET 原文 = 正文 WHERE 路径 = '索引.md'", [])
            .unwrap();
    }
    let crep = compact_vault(&v1).expect("compact");
    assert!(crep.ok);
    assert_eq!(crep.reextracted, 1);
    assert_eq!(crep.deduped_raw, 1);
    // compact 后 2-gram 搜索 CSV 依然正常命中
    let csv_hit = search(
        &v1,
        &SearchOptions {
            query: "复盘数据表".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(csv_hit.total, 1);
    assert_eq!(csv_hit.results[0].path, "数据.csv");

    // 添加第二本 → 切换多本模式 + 持久化 notebooks.json（0600 权限）
    // 先验证嵌套与 support_dir 冲突被拒
    assert!(reg.add(&v1_dir.join("项目"), None, Lang::ZhHans).is_err());
    assert!(reg.add(&sup, None, Lang::ZhHans).is_err());

    let v2 = reg.add(&v2_dir, None, Lang::ZhHans).expect("add second vault");
    assert!(reg.is_multi());
    assert_eq!(reg.mode_str(), "多");
    assert_eq!(
        fs::metadata(&nb_json).unwrap().permissions().mode() & 0o777,
        0o600
    );
    sync_vault(&v2).expect("sync v2");

    // 多本路径前缀与解析
    assert_eq!(reg.out_path(&v1, "项目/计划.md"), "工作/项目/计划.md");
    assert_eq!(reg.out_path(&v2, "书评/思考快与慢.md"), "读书/书评/思考快与慢.md");
    let (rv, rrel) = reg.resolve_path("读书/书评/思考快与慢.md", Lang::ZhHans).unwrap();
    assert_eq!(rv.vid, v2.vid);
    assert_eq!(rrel, "书评/思考快与慢.md");
    // 无前缀路径在多本下直接报错，绝不回落默认本
    assert!(reg.resolve_path("项目/计划.md", Lang::ZhHans).is_err());

    // 跨多本聚合搜索 & 最近改动
    let all_hits = search_all(
        &reg,
        &SearchAllOptions {
            query: "复盘".into(),
            ..Default::default()
        },
        Lang::ZhHans,
    )
    .unwrap();
    assert_eq!(all_hits.total, 3); // 工作/项目/目标笔记.md + 工作/数据.csv + 读书/书评/思考快与慢.md
    assert!(all_hits.results.iter().any(|h| h.notebook.as_deref() == Some("读书")));
    assert!(all_hits.results.iter().any(|h| h.notebook.as_deref() == Some("工作")));
    assert!(all_hits.results.iter().all(|h| h.title.is_some()));

    let all_recent = recent_docs_all(&reg, 7, 20, &[], "").unwrap();
    assert!(all_recent.iter().any(|d| d.notebook.as_deref() == Some("读书")));

    // 改名、换色、设默认、重新定位、离线检测与恢复、移除
    let (old_n, new_n) = reg.rename(&v2.vid, "阅读", Lang::ZhHans).unwrap();
    assert_eq!((old_n.as_str(), new_n.as_str()), ("读书", "阅读"));
    reg.set_color(&v2.vid, "rose", Lang::ZhHans).unwrap();
    reg.set_default(&v2.vid, Lang::ZhHans).unwrap();
    assert_eq!(reg.default_vault().unwrap().vid, v2.vid);

    reg.relocate(&v2.vid, &v2_relocated, Lang::ZhHans).unwrap();
    assert_eq!(v2.root(), v2_relocated);

    // 离线检测与恢复
    fs::remove_dir_all(&v2_relocated).unwrap();
    assert!(reg.recheck_offline().is_empty());
    assert!(!v2.is_online());
    fs::create_dir_all(&v2_relocated).unwrap();
    let recovered = reg.recheck_offline();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].vid, v2.vid);
    assert!(v2.is_online());

    // 从 notebooks.json 重新加载验证持久化一致
    let reloaded = VaultRegistry::boot(
        &[],
        Some(sup.clone()),
        Some(nb_json.clone()),
        false,
        Lang::ZhHans,
    )
    .expect("reload from notebooks.json");
    assert_eq!(reloaded.len(), 2);
    assert_eq!(reloaded.default_vault().unwrap().name(), "阅读");
    assert_eq!(reloaded.default_vault().unwrap().color(), "rose");

    // 移除一本后恢复单本模式，再移除最后一本被拒绝
    reg.remove(&v2.vid, Lang::ZhHans).unwrap();
    assert!(!reg.is_multi());
    assert!(reg.remove(&v1.vid, Lang::ZhHans).is_err());

    // 损坏的 notebooks.json 自动改名留证 `.bad-*`
    fs::write(&nb_json, "not valid json {{{").unwrap();
    let (bad_rows, _) = VaultRegistry::load_notebooks_file(&nb_json);
    assert!(bad_rows.is_empty());
    let has_bad_backup = fs::read_dir(&sup)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("notebooks.json.bad-"));
    assert!(has_bad_backup, "corrupt notebooks.json must be renamed to .bad-*");
}

// ── 8. 2-gram 搜索性能实测（200 篇中文笔记毫秒级检索） ───────────

#[test]
fn test_bigram_search_performance_on_200_chinese_docs() {
    let tmp = TempDir::new("perf-200");
    let root = tmp.path();
    fs::create_dir_all(root.join("知识库")).unwrap();

    for i in 0..200 {
        let content = if i == 137 {
            format!("# 专项报告 {i}\n\n这里记录了极光引擎与星云调度器的退货话术复盘。\n{}", "普通业务记录与日常沟通内容。".repeat(40))
        } else {
            format!("# 日常笔记 {i}\n\n{}", "这是普通的项目会议记录和待办安排事项。".repeat(40))
        };
        fs::write(root.join("知识库").join(format!("doc_{i:03}.md")), content).unwrap();
    }

    let vault = make_vault(root);
    let rep = sync_vault(&vault).expect("sync 200 docs");
    assert_eq!(rep.indexed, 200);

    let t0 = Instant::now();
    let hit = search(
        &vault,
        &SearchOptions {
            query: "极光 退货".into(),
            ..Default::default()
        },
    )
    .expect("2-gram query");
    let dt = t0.elapsed();

    assert_eq!(hit.total, 1);
    assert_eq!(hit.results[0].path, "知识库/doc_137.md");

    // 确认与 LIKE 100% 一致
    let like_hit = search_like_only(
        &vault,
        &SearchOptions {
            query: "极光 退货".into(),
            ..Default::default()
        },
    )
    .expect("LIKE query");
    assert_eq!(hit.results, like_hit.results);
    // 即便在 debug 未优化构建下，200 篇文档的 2-gram 查询也应远快于 50ms
    assert!(dt < Duration::from_millis(200), "2-gram search too slow: {dt:?}");
    let t1 = Instant::now();
    let _ = search_like_only(
        &vault,
        &SearchOptions {
            query: "极光 退货".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let dt_like = t1.elapsed();
    eprintln!(
        "[bench 200 docs] 2-gram={:.2}ms vs LIKE={:.2}ms",
        dt.as_secs_f64() * 1000.0,
        dt_like.as_secs_f64() * 1000.0
    );
}

// ── 9. 2-gram 增量改删无孤儿 + 外部改库自动回落 LIKE + 溢出哨兵 ───

#[test]
fn test_bigram_incremental_diff_no_orphans_stale_fallback_and_overflow_sentinel() {
    let tmp = TempDir::new("bi-inc");
    let root = tmp.path();
    let doc_p = root.join("动态笔记.md");
    fs::write(&doc_p, "# 动态笔记\n\n第一版包含退货话术。\n").unwrap();

    let vault = make_vault(root);
    sync_vault(&vault).unwrap();

    assert_eq!(
        search(&vault, &SearchOptions { query: "退货话术".into(), ..Default::default() })
            .unwrap()
            .total,
        1
    );

    // 增量修改：移除「退货话术」，换为「客服标准」
    fs::write(&doc_p, "# 动态笔记\n\n第二版改写为客服标准说明。\n").unwrap();
    sync_vault(&vault).unwrap();

    assert_eq!(
        search(&vault, &SearchOptions { query: "退货话术".into(), ..Default::default() })
            .unwrap()
            .total,
        0
    );
    assert_eq!(
        search(&vault, &SearchOptions { query: "客服标准".into(), ..Default::default() })
            .unwrap()
            .total,
        1
    );
    // 确认旧 2-gram 已被精准清除（无孤儿条目）
    {
        let con = connect_ro(&vault).unwrap();
        let stale_cnt: i64 = con
            .query_row("SELECT COUNT(*) FROM 文档_bi WHERE 词='退货'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stale_cnt, 0, "stale bigram must be deleted on incremental update");
    }

    // 溢出哨兵测试：模拟某篇文档超上限写入 '' 哨兵且缺少某词的 bigram，查询仍绝不漏检
    {
        let con = connect_rw(&vault).unwrap();
        let doc_id: i64 = con
            .query_row("SELECT id FROM 文档_id WHERE 路径='动态笔记.md'", [], |r| r.get(0))
            .unwrap();
        con.execute("DELETE FROM 文档_bi WHERE 词='客服' AND id=?1", [doc_id])
            .unwrap();
        con.execute("INSERT OR IGNORE INTO 文档_bi(词, id) VALUES('', ?1)", [doc_id])
            .unwrap();
    }
    assert_eq!(
        search(&vault, &SearchOptions { query: "客服标准".into(), ..Default::default() })
            .unwrap()
            .total,
        1,
        "overflow sentinel must guarantee zero false negatives"
    );

    // 模拟老版 Python 在外部直接改写 文档 与 上次同步（未动 文档_bi）：
    // 只读 search 自动探测过期并回落 LIKE，不漏查；下次 sync_vault 自动重建 文档_bi
    {
        let con = connect_rw(&vault).unwrap();
        con.execute(
            "INSERT INTO 文档(路径,类型,mtime,大小,正文,原文,备注,骨架) \
             VALUES('外写.md','md',1750000999.0,30,'# 外写\n\n神秘电报词。',NULL,'','hp')",
            [],
        )
        .unwrap();
        meta_set(&con, "上次同步", "2099-01-01 00:00:00").unwrap();
    }
    {
        let ro = connect_ro(&vault).unwrap();
        assert!(!is_bigram_index_ready(&ro));
    }
    assert_eq!(
        search(&vault, &SearchOptions { query: "神秘电报".into(), ..Default::default() })
            .unwrap()
            .total,
        1
    );

    // 删除文档后 文档_id 与 文档_bi 全清空、无残留
    fs::remove_file(&doc_p).unwrap();
    sync_vault(&vault).unwrap();
    {
        let con = connect_ro(&vault).unwrap();
        assert!(is_bigram_index_ready(&con));
        let n_ids: i64 = con
            .query_row("SELECT COUNT(*) FROM 文档_id", [], |r| r.get(0))
            .unwrap();
        let n_bi: i64 = con
            .query_row("SELECT COUNT(*) FROM 文档_bi", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n_ids, 0);
        assert_eq!(n_bi, 0);
    }
}

// ── 10. 默认 250ms 防抖 FSEvents + sync_with_registry 动态增删本 ──

#[test]
fn test_fsevents_default_250ms_and_dynamic_registry_sync() {
    let tmp = TempDir::new("fsevents-dyn");
    let v1_dir = tmp.path().join("本一");
    let v2_dir = tmp.path().join("本二");
    fs::create_dir_all(&v1_dir).unwrap();
    fs::create_dir_all(&v2_dir).unwrap();
    fs::write(v1_dir.join("a.md"), "# 本一初始\n\n基线。\n").unwrap();
    fs::write(v2_dir.join("b.md"), "# 本二初始\n\n基线。\n").unwrap();

    let reg = VaultRegistry::single(&v1_dir, false, Lang::ZhHans).unwrap();
    let v1 = reg.main_vault().unwrap();
    sync_vault(&v1).unwrap();

    let watcher = VaultWatcher::new(); // 使用真实默认 250ms 防抖
    watcher.sync_with_registry(&reg).unwrap();
    assert_eq!(watcher.watched_count(), 1);

    // 动态添加第二本并同步 watcher
    let v2 = reg.add(&v2_dir, None, Lang::ZhHans).unwrap();
    sync_vault(&v2).unwrap();
    watcher.sync_with_registry(&reg).unwrap();
    assert_eq!(watcher.watched_count(), 2);
    assert!(watcher.is_watching(&v2.vid));

    thread::sleep(Duration::from_millis(120));

    // 在动态挂载的第二本中写盘，验证默认 250ms 防抖下 1 秒内自动入库可搜
    let t0 = Instant::now();
    fs::write(
        v2_dir.join("动态新增.md"),
        "# 动态新增\n\n热挂载监听量子纠缠词条。\n",
    )
    .unwrap();

    let mut elapsed = None;
    let deadline = t0 + Duration::from_secs(1);
    while Instant::now() < deadline {
        if let Ok(r) = search(
            &v2,
            &SearchOptions {
                query: "量子纠缠".into(),
                ..Default::default()
            },
        ) {
            if r.total == 1 {
                elapsed = Some(t0.elapsed());
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    let dt = elapsed.expect("default 250ms FSEvents watcher must index dynamically added vault within 1s");
    eprintln!(
        "[fsevents 250ms default] indexed new md in {:.0}ms",
        dt.as_secs_f64() * 1000.0
    );
    assert!(dt < Duration::from_secs(1));

    // 动态移除第一本，sync_with_registry 自动卸载其 watcher
    reg.remove(&v1.vid, Lang::ZhHans).unwrap();
    watcher.sync_with_registry(&reg).unwrap();
    assert_eq!(watcher.watched_count(), 1);
    assert!(!watcher.is_watching(&v1.vid));
    assert!(watcher.is_watching(&v2.vid));
}

// ── 11. 门户写入队列多次消费与 NFC/大小写不敏感本名解析 ──────────

#[test]
fn test_portal_write_queue_and_nfc_notebook_resolution() {
    let tmp = TempDir::new("pw-nfc");
    let v1_dir = tmp.path().join("Main");
    let v2_dir = tmp.path().join("cafe\u{0301}"); // NFD 文件夹名
    fs::create_dir_all(&v1_dir).unwrap();
    fs::create_dir_all(&v2_dir).unwrap();

    let reg = VaultRegistry::single(&v1_dir, false, Lang::ZhHans).unwrap();
    let v2 = reg.add(&v2_dir, None, Lang::ZhHans).unwrap();
    assert_eq!(v2.name(), "caf\u{00e9}"); // 归一化为 NFC

    // 使用不同大小写与 NFD/NFC 都能准确解析到同一本
    let (hit_nfc, rel1) = reg.resolve_path("CAF\u{00c9}/note.md", Lang::ZhHans).unwrap();
    let (hit_nfd, rel2) = reg
        .resolve_path("cafe\u{0301}/note.md", Lang::ZhHans)
        .unwrap();
    assert_eq!(hit_nfc.vid, v2.vid);
    assert_eq!(hit_nfd.vid, v2.vid);
    assert_eq!(rel1, "note.md");
    assert_eq!(rel2, "note.md");

    // 同一文件连写 2 笔门户写入 → 依次认领 2 次，第 3 次落空为外部
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    note_portal_write(&v2, "note.md", None);
    note_portal_write(&v2, "note.md", Some("Helper"));
    let c1 = take_portal_write(&v2, "note.md", now);
    let c2 = take_portal_write(&v2, "note.md", now);
    let c3 = take_portal_write(&v2, "note.md", now);
    assert!(c1.0 && c2.0 && !c3.0);
    // 门户署名与 Agent 署名各消费一次
    let agents: Vec<&str> = vec![c1.1.as_str(), c2.1.as_str()];
    assert!(agents.contains(&""));
    assert!(agents.contains(&"Helper"));
}

// ── 12. 性能优化正确性回归：快速片段/标题等价性 + 同 mtime 稳定排序 ──

#[test]
fn test_fast_snippets_parity_in_memory_titles_and_tiebreak_order() {
    use core_extract::markdown::{md_headings, snippets};

    // 1) 快速片段提取与 core_extract::markdown::snippets + md_headings 100% 逐字段一致
    let tricky_md = "\
---
title: Frontmatter 方案 不应算标题
# 假标题
---
# 总方案 ###

开头出现方案两字，紧接着继续写复盘。
```rust
# 代码块里的假标题
fn test_case() { let s = \"API_Key\"; }
```
~~~
## 另一个假标题
~~~
## 正式小节 #1 ###

这里填充一段超过四十二个字的中文业务描述，用来校验前后省略号与半径截断逻辑完全一致，确保方案与复盘都能精准对齐小节标题。

#   

空标题之后的复盘与 API_KEY 匹配应当不再归属上一小节。
";
    let cases: &[(&[&str], bool, bool)] = &[
        (&["方案", "复盘"], true, false),
        (&["方案", "复盘"], false, false),
        (&["api_key"], true, true),
        (&["api_key", "复盘"], true, true),
        (&["不存在的词"], true, false),
    ];
    for &(needles, is_md, ascii_ci) in cases {
        let heads = if is_md {
            Some(md_headings(tricky_md))
        } else {
            None
        };
        let expected = snippets(tricky_md, needles, 2, 42, heads.as_deref());
        let actual = crate::search::extract_snippets_fast(tricky_md, needles, is_md, ascii_ci);
        assert_eq!(
            actual, expected,
            "fast snippets mismatch for needles={needles:?}, is_md={is_md}, ascii_ci={ascii_ci}"
        );
    }

    // 2) search_all 内存抽标题（含 md / html / csv / 通用名消歧）与同 mtime 确定排序
    let tmp = TempDir::new("tiebreak-title");
    let root = tmp.path();
    fs::create_dir_all(root.join("财务")).unwrap();

    let p_c = root.join("财务").join("c_台账.csv");
    let p_a = root.join("财务").join("a_说明.md");
    let p_b = root.join("财务").join("b_报表.html");
    let p_g = root.join("财务").join("README.md");

    fs::write(&p_c, "列1,列2\n方案,复盘\n").unwrap();
    fs::write(&p_a, "# 财务核算方案\n\n详细复盘说明。\n").unwrap();
    fs::write(
        &p_b,
        "<!doctype html><html><head><title>季度财务报表</title></head><body><p>方案与复盘</p></body></html>",
    )
    .unwrap();
    fs::write(&p_g, "# README\n\n财务方案与复盘总索引。\n").unwrap();

    // 故意设为完全相同的 mtime（同秒）验证稳定次级排序 路径 ASC
    let same_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - 60;
    for p in [&p_c, &p_a, &p_b, &p_g] {
        set_file_mtime(p, same_ts);
    }

    let reg = VaultRegistry::single(root, false, Lang::ZhHans).unwrap();
    let v = reg.main_vault().unwrap();
    sync_vault(&v).unwrap();

    // map_rows 同 mtime 必须严格按 路径 ASC
    let con = connect_ro(&v).unwrap();
    let mrows = map_rows(&con, "").unwrap();
    let mpaths: Vec<&str> = mrows.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        mpaths,
        vec![
            "财务/README.md",
            "财务/a_说明.md",
            "财务/b_报表.html",
            "财务/c_台账.csv",
        ]
    );
    drop(con);

    // recent_docs 同 mtime 必须严格按 路径 ASC
    let rec = recent_docs(&v, 7, 10, &[]).unwrap();
    let rpaths: Vec<&str> = rec.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        rpaths,
        vec![
            "财务/README.md",
            "财务/a_说明.md",
            "财务/b_报表.html",
            "财务/c_台账.csv",
        ]
    );

    // search_all 内存抽标题（md / html / csv / generic disambiguate）+ offset 切片
    let res = search_all(
        &reg,
        &SearchAllOptions {
            query: "方案 复盘".into(),
            limit: 10,
            offset: 0,
            ..Default::default()
        },
        Lang::ZhHans,
    )
    .unwrap();
    assert_eq!(res.total, 4);
    let titles: std::collections::HashMap<&str, &str> = res
        .results
        .iter()
        .map(|h| (h.path.as_str(), h.title.as_deref().unwrap_or("")))
        .collect();
    assert_eq!(titles["财务/a_说明.md"], "财务核算方案");
    assert_eq!(titles["财务/b_报表.html"], "季度财务报表");
    assert_eq!(titles["财务/c_台账.csv"], "c 台账");
    assert_eq!(titles["财务/README.md"], "财务 · README");

    let page2 = search_all(
        &reg,
        &SearchAllOptions {
            query: "方案 复盘".into(),
            limit: 2,
            offset: 1,
            ..Default::default()
        },
        Lang::ZhHans,
    )
    .unwrap();
    assert_eq!(page2.total, 4);
    assert_eq!(page2.offset, 1);
    assert_eq!(page2.results.len(), 2);
    assert_eq!(page2.results[0].path, res.results[1].path);
    assert_eq!(page2.results[1].path, res.results[2].path);
}

// ── 13. [P0-1] fulltext.db 为 FIFO / 软链 / 目录与异常 -wal/-shm 零阻塞回归 ──

#[test]
fn test_fulltext_db_fifo_symlink_and_sidecar_never_block() {
    let tmp = TempDir::new("db-fifo-guard");
    let root = tmp.path().join("vault");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(root.join(".amnote")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(root.join("hello.md"), "# Hello\n\nBody text.\n").unwrap();

    let vault = make_vault(&root);
    let db_path = vault.db_path();

    // 1) .amnote/fulltext.db 设为真实 mkfifo：
    //    connect_ro_path / connect_rw / sync_vault / search / search_all 全部在 200ms 内快速报错/降级
    mkfifo(&db_path);
    let budget = Duration::from_millis(200);

    let t0 = Instant::now();
    assert!(
        connect_ro_path(&db_path).is_err(),
        "connect_ro_path must reject FIFO db"
    );
    assert!(
        t0.elapsed() < budget,
        "connect_ro_path blocked on FIFO: {:?}",
        t0.elapsed()
    );

    let t1 = Instant::now();
    assert!(connect_rw(&vault).is_err(), "connect_rw must reject FIFO db");
    assert!(
        t1.elapsed() < budget,
        "connect_rw blocked on FIFO: {:?}",
        t1.elapsed()
    );

    let t2 = Instant::now();
    assert!(sync_vault(&vault).is_err(), "sync_vault must fail on FIFO db");
    assert!(
        t2.elapsed() < budget,
        "sync_vault blocked on FIFO: {:?}",
        t2.elapsed()
    );
    assert!(
        !vault.sync_state().running,
        "sync state must not stay stuck running after error"
    );

    let t3 = Instant::now();
    assert!(
        search(
            &vault,
            &SearchOptions {
                query: "Hello".into(),
                ..Default::default()
            }
        )
        .is_err(),
        "search must fail fast on FIFO db"
    );
    assert!(
        t3.elapsed() < budget,
        "search blocked on FIFO: {:?}",
        t3.elapsed()
    );

    let reg = VaultRegistry::single(&root, false, Lang::ZhHans).unwrap();
    let t4 = Instant::now();
    let degraded = search_all(
        &reg,
        &SearchAllOptions {
            query: "Hello".into(),
            ..Default::default()
        },
        Lang::ZhHans,
    )
    .expect("search_all should degrade gracefully on broken db");
    assert_eq!(degraded.total, 0);
    assert_eq!(degraded.status.status, "异常");
    assert!(
        t4.elapsed() < budget,
        "search_all blocked on FIFO: {:?}",
        t4.elapsed()
    );
    // FIFO 本身不应被篡改或误删
    assert!(fs::symlink_metadata(&db_path).is_ok());

    // 2) .amnote/fulltext.db 设为指向库外普通文件的符号链接：必须全部拒绝且不修改库外文件
    fs::remove_file(&db_path).unwrap();
    let outside_db = outside.join("victim.db");
    fs::write(&outside_db, b"DO_NOT_TOUCH_OUTSIDE_DB").unwrap();
    symlink(&outside_db, &db_path).unwrap();

    assert!(connect_ro_path(&db_path).is_err());
    assert!(connect_rw(&vault).is_err());
    assert!(sync_vault(&vault).is_err());
    assert!(search(
        &vault,
        &SearchOptions {
            query: "Hello".into(),
            ..Default::default()
        }
    )
    .is_err());
    assert_eq!(fs::read(&outside_db).unwrap(), b"DO_NOT_TOUCH_OUTSIDE_DB");
    assert!(fs::symlink_metadata(&db_path)
        .unwrap()
        .file_type()
        .is_symlink());

    // 3) .amnote/fulltext.db 为目录：必须全部拒绝
    fs::remove_file(&db_path).unwrap();
    fs::create_dir(&db_path).unwrap();
    assert!(connect_ro_path(&db_path).is_err());
    assert!(connect_rw(&vault).is_err());
    fs::remove_dir(&db_path).unwrap();

    // 4) 正常建库后，-wal / -shm 为 FIFO 或软链：只读拒开不删，可写安全移除非目录残余后正常打开
    sync_vault(&vault).expect("clean sync after removing bad db");
    let outside_side = outside.join("side_target");
    fs::write(&outside_side, b"keep-side-target").unwrap();

    for suffix in ["-wal", "-shm"] {
        let mut s = db_path.as_os_str().to_os_string();
        s.push(suffix);
        let side_path = PathBuf::from(s);
        let _ = fs::remove_file(&side_path);
        mkfifo(&side_path);

        let ts = Instant::now();
        assert!(
            connect_ro_path(&db_path).is_err(),
            "ro must reject FIFO {suffix}"
        );
        assert!(ts.elapsed() < budget);
        assert!(
            fs::symlink_metadata(&side_path).is_ok(),
            "ro must not delete {suffix}"
        );

        let rw = connect_rw(&vault).expect("rw should remove FIFO sidecar and open");
        drop(rw);

        // 软链伴随文件：只读拒开，可写仅移除软链不动库外目标
        let _ = fs::remove_file(&side_path);
        symlink(&outside_side, &side_path).unwrap();
        assert!(connect_ro_path(&db_path).is_err());
        let rw2 = connect_rw(&vault).expect("rw should unlink symlink sidecar and open");
        drop(rw2);
        assert_eq!(fs::read(&outside_side).unwrap(), b"keep-side-target");

        // 目录伴随文件：读写均拒绝且不删目录
        let _ = fs::remove_file(&side_path);
        fs::create_dir(&side_path).unwrap();
        assert!(connect_ro_path(&db_path).is_err());
        assert!(connect_rw(&vault).is_err());
        assert!(side_path.is_dir());
        fs::remove_dir(&side_path).unwrap();
    }
}

// ── 14. [P1-2] 非 ASCII 大小写不敏感检索回归（café -> CAFÉ, über -> ÜBER）──

#[test]
fn test_search_non_ascii_case_insensitive_unicode() {
    let tmp = TempDir::new("unicode-ci-search");
    let root = tmp.path();
    fs::write(
        root.join("cafe.md"),
        "# CAFÉ\n\nThis note mentions CAFÉ and Résumé in Parisian 中文笔记.\n",
    )
    .unwrap();
    fs::write(
        root.join("uber.md"),
        "# ÜBER\n\nEin Überblick über moderne Architektur.\n",
    )
    .unwrap();
    fs::write(
        root.join("plain.md"),
        "# Ordinary Note\n\nJust regular ASCII and 中文内容 without accents.\n",
    )
    .unwrap();

    let vault = make_vault(root);
    let rep = sync_vault(&vault).expect("sync unicode vault");
    assert_eq!(rep.indexed, 3);

    // 确认 2-gram 索引处于就绪态，确保测试真实覆盖了“FullUnicode 跳过 2-gram 预裁剪”路径
    {
        let con = connect_ro(&vault).unwrap();
        assert!(is_bigram_index_ready(&con));
    }

    for (q, expected_path) in [
        ("café", "cafe.md"),
        ("CAFÉ", "cafe.md"),
        ("résumé", "cafe.md"),
        ("RÉSUMÉ", "cafe.md"),
        ("café résumé", "cafe.md"),
        ("café 中文", "cafe.md"),
        ("über", "uber.md"),
        ("ÜBER", "uber.md"),
        ("überblick", "uber.md"),
    ] {
        let opts = SearchOptions {
            query: q.into(),
            ..Default::default()
        };
        let r = search(&vault, &opts).expect("unicode search");
        let r_like = search_like_only(&vault, &opts).expect("unicode search_like_only");
        assert_eq!(r.total, 1, "query {q:?} expected 1 hit, got {}", r.total);
        assert_eq!(r.results[0].path, expected_path, "query {q:?} wrong path");
        assert!(
            !r.results[0].snippets.is_empty(),
            "query {q:?} expected non-empty snippets"
        );
        assert_eq!(
            r.results, r_like.results,
            "search and search_like_only mismatch for {q:?}"
        );
    }

    // 确认不存在的非 ASCII 词不产生假阳性
    let miss = search(
        &vault,
        &SearchOptions {
            query: "naïve".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(miss.total, 0);
}

// ── 15. [P2-3] config.json 原子写盘与符号链接/FIFO 防护 ──────────────

#[test]
fn test_config_atomic_write_and_symlink_fifo_defense() {
    let tmp = TempDir::new("cfg-atomic");
    let amdir = tmp.path().join("vault").join(".amnote");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&amdir).unwrap();
    fs::create_dir_all(&outside).unwrap();

    // 1) 正常原子写入：保留旧权限且目录内不残留任何 .amnote-tmp 临时文件
    let cfg_path = amdir.join("config.json");
    fs::write(&cfg_path, r#"{"随手记目录":"Old"}"#).unwrap();
    fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o640)).unwrap();

    let probs = write_config_patch(&cfg_path, &json!({"随手记目录": "NewInbox"}), Lang::ZhHans)
        .expect("atomic config write");
    assert!(probs.is_empty());
    let (loaded, _) = load_config(&cfg_path, Lang::ZhHans);
    assert_eq!(loaded.quick_notes_dir, "NewInbox");
    assert_eq!(
        fs::symlink_metadata(&cfg_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    let leftover_tmps: Vec<String> = fs::read_dir(&amdir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".amnote-tmp"))
        .collect();
    assert!(
        leftover_tmps.is_empty(),
        "unexpected leftover tmp files: {leftover_tmps:?}"
    );

    // 2) config.json 为指向库外文件的符号链接：必须拒绝且不修改外部目标
    let victim = outside.join("victim.json");
    fs::write(&victim, r#"{"secret":"keep"}"#).unwrap();
    fs::remove_file(&cfg_path).unwrap();
    symlink(&victim, &cfg_path).unwrap();

    assert!(
        write_config_patch(&cfg_path, &json!({"随手记目录": "Pwned"}), Lang::ZhHans).is_err(),
        "write_config_patch must reject symlink config.json"
    );
    assert_eq!(fs::read_to_string(&victim).unwrap(), r#"{"secret":"keep"}"#);
    assert!(fs::symlink_metadata(&cfg_path)
        .unwrap()
        .file_type()
        .is_symlink());

    // 3) config.json 为 FIFO：必须立即报错且不阻塞
    fs::remove_file(&cfg_path).unwrap();
    mkfifo(&cfg_path);
    let t0 = Instant::now();
    assert!(
        write_config_patch(&cfg_path, &json!({"随手记目录": "Blocked"}), Lang::ZhHans).is_err(),
        "write_config_patch must reject FIFO config.json"
    );
    assert!(t0.elapsed() < Duration::from_millis(200));
}

// ── 16. [P2-4] & [P2-6] watcher_active 15s 指纹缓存 + 单本监听失败容错 ──

#[test]
fn test_watcher_active_15s_fp_ttl_and_partial_failure_isolation() {
    let tmp = TempDir::new("watcher-ttl-fault");
    let v1_dir = tmp.path().join("本A");
    let v2_dir = tmp.path().join("本B");
    let v3_dir = tmp.path().join("本C");
    fs::create_dir_all(&v1_dir).unwrap();
    fs::create_dir_all(&v2_dir).unwrap();
    fs::create_dir_all(&v3_dir).unwrap();
    fs::write(v1_dir.join("a.md"), "# A\n").unwrap();
    fs::write(v2_dir.join("b.md"), "# B\n").unwrap();
    fs::write(v3_dir.join("c.md"), "# C\n").unwrap();

    let reg = VaultRegistry::single(&v1_dir, false, Lang::ZhHans).unwrap();
    let v1 = reg.main_vault().unwrap();
    let v2 = reg.add(&v2_dir, None, Lang::ZhHans).unwrap();
    let v3 = reg.add(&v3_dir, None, Lang::ZhHans).unwrap();

    // 初始状态均未挂载监听
    assert!(!v1.is_watcher_active());
    assert!(!v2.is_watcher_active());
    assert!(!v3.is_watcher_active());

    // [P2-6] 注入 v2 挂载失败，sync_with_registry 不得早退中断，v1 与 v3 仍须成功挂载！
    let watcher = VaultWatcher::with_config(WatcherConfig {
        debounce: Duration::from_millis(120),
        auto_sync: false,
        on_sync: None,
    });
    watcher.set_fail_vid_for_test(Some(v2.vid.clone()));
    watcher
        .sync_with_registry(&reg)
        .expect("sync_with_registry must tolerate single-vault error");

    assert!(watcher.is_watching(&v1.vid));
    assert!(!watcher.is_watching(&v2.vid));
    assert!(watcher.is_watching(&v3.vid));
    assert!(v1.is_watcher_active());
    assert!(!v2.is_watcher_active());
    assert!(v3.is_watcher_active());

    // [P2-4] 验证 15s TTL vs 未挂 watcher 2s TTL：
    // 先分别计算一次基准指纹，再把 cached_at 人工拨回 5 秒前（介于 2s 与 15s 之间），
    // 并伪造一个极短的 duration_secs=0.001；同时在盘上放一个不会发事件的新缓存值对比。
    let fp1_base = vault_fingerprint(&v1, true);
    let fp2_base = vault_fingerprint(&v2, true);
    assert_eq!(fp1_base.count, 1);
    assert_eq!(fp2_base.count, 1);

    // 构造带明显特征计数 999 的 5 秒前缓存，检测 vault_fingerprint(false) 是否命中缓存
    let sentinel_fp = Fingerprint::from_parts(999, 1_700_000_000.0, 42);
    let five_secs_ago = Instant::now() - Duration::from_secs(5);
    *v1.fp_cache.lock().unwrap() = Some(CachedFingerprint {
        fp: sentinel_fp,
        cached_at: five_secs_ago,
        duration_secs: 0.001,
    });
    *v2.fp_cache.lock().unwrap() = Some(CachedFingerprint {
        fp: sentinel_fp,
        cached_at: five_secs_ago,
        duration_secs: 0.001,
    });

    // v1 已开 watcher（下限 15s）：5 秒前缓存仍然命中，绝不重复扫盘！
    assert_eq!(vault_fingerprint(&v1, false).count, 999);
    // force=true 依然立刻扫盘刷新
    assert_eq!(vault_fingerprint(&v1, true).count, 1);

    // v2 未开 watcher（维持 2s 下限）：5 秒前缓存已过期，自动重扫盘！
    assert_eq!(vault_fingerprint(&v2, false).count, 1);

    // 超过 15s 后即便开了 watcher 也会过期重扫（兜底外置盘掉线）
    let sixteen_secs_ago = Instant::now() - Duration::from_secs(16);
    *v1.fp_cache.lock().unwrap() = Some(CachedFingerprint {
        fp: sentinel_fp,
        cached_at: sixteen_secs_ago,
        duration_secs: 0.001,
    });
    assert_eq!(vault_fingerprint(&v1, false).count, 1);

    // 真实 FSEvents 变更到达时立即失效缓存（不等 15s TTL）
    thread::sleep(Duration::from_millis(120));
    *v1.fp_cache.lock().unwrap() = Some(CachedFingerprint {
        fp: sentinel_fp,
        cached_at: Instant::now(),
        duration_secs: 0.001,
    });
    fs::write(v1_dir.join("added_by_fs.md"), "# Fresh\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut observed_fresh = false;
    while Instant::now() < deadline {
        if vault_fingerprint(&v1, false).count == 2 {
            observed_fresh = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        observed_fresh,
        "FSEvents change must invalidate fp cache immediately without waiting for 15s TTL"
    );

    // 卸载与 Drop 自动复位 watcher_active
    assert!(watcher.unwatch_vault(&v1.vid));
    assert!(!v1.is_watcher_active());
    assert!(v3.is_watcher_active());
    drop(watcher);
    assert!(!v3.is_watcher_active());
}

