use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::blocking::Client;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::{prepare_server, serve_prepared, ServerConfig};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TestEnv {
    base: PathBuf,
    vault: PathBuf,
    token_file: PathBuf,
    trash_dir: PathBuf,
    port: u16,
    token: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl TestEnv {
    fn start(port_hint: u16) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let base = std::env::temp_dir().join(format!("amnote-core-server-{pid}-{id}"));
        let _ = fs::remove_dir_all(&base);
        let vault = base.join("vault");
        let support = base.join("support");
        let trash_dir = base.join("trash");
        let resources = base.join("resources");
        fs::create_dir_all(vault.join("随手记")).unwrap();
        fs::create_dir_all(vault.join("资料")).unwrap();
        fs::create_dir_all(&support).unwrap();
        fs::create_dir_all(&trash_dir).unwrap();
        fs::create_dir_all(resources.join("locales")).unwrap();

        fs::write(
            resources.join("template.html"),
            "<!doctype html><meta name=\"amn-token\" content=\"__AMN_TOKEN__\"><body>AMN</body>",
        )
        .unwrap();
        fs::write(resources.join("locales/en.js"), "window.__I18N_EN__={};").unwrap();
        fs::write(
            resources.join("locales/zh-HK.js"),
            "window.__I18N_HK__={};",
        )
        .unwrap();

        fs::write(
            vault.join("资料/测试笔记.md"),
            "# 测试笔记\n\n## 小节一\n\n- [ ] 核对退货话术\n- [x] 已完成事项\n\n参考 [[欢迎]]。\n",
        )
        .unwrap();
        fs::write(
            vault.join("资料/示例页.html"),
            "<!doctype html><html><head><title>看板</title></head><body><p>正文内容</p><template>HIDDEN_SECRET</template></body></html>",
        )
        .unwrap();

        let token_file = support.join("portal.token");
        let cfg = ServerConfig {
            roots: vec![vault.clone()],
            token_file: token_file.clone(),
            support_dir: support.clone(),
            notebooks_file: Some(support.join("notebooks.json")),
            resources_dir: resources,
            port_range: Some((port_hint, port_hint + 15)),
        };

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(u16, String), String>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let home_dir = base.clone();
        let trash_clone = trash_dir.clone();

        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                match prepare_server(cfg, home_dir, Some(trash_clone)).await {
                    Ok(prepared) => {
                        let port = prepared.port;
                        let token = prepared.state.token.clone();
                        let _ = ready_tx.send(Ok((port, token)));
                        let _ = serve_prepared(prepared, false, async move {
                            let _ = shutdown_rx.await;
                        })
                        .await;
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            });
        });

        let (port, token) = ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("server ready timeout")
            .expect("server start failed");

        let env = Self {
            base,
            vault,
            token_file,
            trash_dir,
            port,
            token,
            shutdown_tx: Some(shutdown_tx),
            handle: Some(handle),
        };
        env.wait_ready();
        env
    }

    fn client(&self) -> Client {
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn wait_ready(&self) {
        let cli = self.client();
        for _ in 0..80 {
            if let Ok(resp) = cli.get(self.url("/__status")).send() {
                if let Ok(j) = resp.json::<Value>() {
                    if j.get("状态").and_then(Value::as_str) == Some("就绪") {
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("server did not become 就绪");
    }

    fn stop(mut self) -> PathBuf {
        let tf = self.token_file.clone();
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        tf
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn assert_no_cors(headers: &reqwest::header::HeaderMap) {
    for k in headers.keys() {
        assert!(
            !k.as_str().to_ascii_lowercase().starts_with("access-control-"),
            "unexpected CORS header: {k}"
        );
    }
}

#[test]
fn test_security_gates_portal_html_csp_and_read_routes() {
    let env = TestEnv::start(9020);
    let cli = env.client();

    // 1. /portal 注入真实 token，无占位符，无 CORS
    let r = cli.get(env.url("/portal")).send().unwrap();
    assert_eq!(r.status(), 200);
    assert_no_cors(r.headers());
    let html = r.text().unwrap();
    assert!(html.contains(&env.token));
    assert!(!html.contains("__AMN_TOKEN__"));

    // 2. /__pulse 精确双键契约
    let pulse: Value = cli.get(env.url("/__pulse")).send().unwrap().json().unwrap();
    let obj = pulse.as_object().unwrap();
    assert_eq!(obj.len(), 2);
    assert!(obj.contains_key("文件数"));
    assert!(obj.contains_key("最新改动"));

    // 3. 库内 HTML 强制 CSP sandbox allow-scripts 与 nosniff
    let hr = cli
        .get(env.url("/%E8%B5%84%E6%96%99/%E7%A4%BA%E4%BE%8B%E9%A1%B5.html"))
        .send()
        .unwrap();
    assert_eq!(hr.status(), 200);
    assert_no_cors(hr.headers());
    let csp = hr
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("sandbox allow-scripts"), "csp={csp}");

    // 4. 安全门禁：Origin: null 403、GET /__rescan 405、无 token POST 403
    let r_orig = cli
        .get(env.url("/__status"))
        .header("Origin", "null")
        .send()
        .unwrap();
    assert_eq!(r_orig.status(), 403);

    let r_405 = cli.get(env.url("/__rescan")).send().unwrap();
    assert_eq!(r_405.status(), 405);

    let r_no_tok = cli.post(env.url("/__rescan")).json(&json!({})).send().unwrap();
    assert_eq!(r_no_tok.status(), 403);

    // 5. 搜索两字中文并忽略 HTML <template>
    let sr: Value = cli
        .get(env.url("/__search?q=%E9%80%80%E8%B4%A7"))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(sr["总命中"].as_u64(), Some(1));
    let sr_tpl: Value = cli
        .get(env.url("/__search?q=HIDDEN_SECRET"))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(sr_tpl["总命中"].as_u64(), Some(0));

    // 6. 优雅退出自动清理 token 文件
    assert!(Path::new(&env.token_file).exists());
    let tf = env.stop();
    assert!(!tf.exists(), "token file should be removed on graceful shutdown");
}

#[test]
fn test_write_new_save_conflict_task_and_trash_untrash() {
    let env = TestEnv::start(9030);
    let cli = env.client();

    // 1. 新建随手记
    let r_new: Value = cli
        .post(env.url("/__save"))
        .header("X-AMN-Token", &env.token)
        .json(&json!({
            "新建": true,
            "路径": "随手记/新建验证.md",
            "正文": "# 新建验证\n\n第一段\n"
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(r_new["ok"], json!(true));
    assert!(env.vault.join("随手记/新建验证.md").exists());

    // 2. 拒绝写入 .amnote
    let r_bad: Value = cli
        .post(env.url("/__save"))
        .header("X-AMN-Token", &env.token)
        .json(&json!({"路径": ".amnote/bad.md", "正文": "x"}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(r_bad["ok"], json!(false));

    // 3. 保存与冲突检测
    let based = r_new["改于"].as_str().unwrap().to_string();
    let r_save: Value = cli
        .post(env.url("/__save"))
        .header("X-AMN-Token", &env.token)
        .json(&json!({
            "路径": "随手记/新建验证.md",
            "正文": "# 新建验证\n\n第二段\n",
            "基于": based
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(r_save["ok"], json!(true));

    // 用过期时间戳触发冲突
    let r_conf: Value = cli
        .post(env.url("/__save"))
        .header("X-AMN-Token", &env.token)
        .json(&json!({
            "路径": "随手记/新建验证.md",
            "正文": "# 冲突内容\n",
            "基于": "2000-01-01 00:00:00"
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(r_conf["ok"], json!(false));
    assert_eq!(r_conf["代码"], json!("conflict"));
    assert_eq!(r_conf["需确认"], json!(true));

    // 4. 行级 /__task 勾选翻转
    let raw: Value = cli
        .get(env.url("/__raw?path=%E8%B5%84%E6%96%99/%E6%B5%8B%E8%AF%95%E7%AC%94%E8%AE%B0.md"))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let mt = raw["改于"].as_str().unwrap();
    let r_task: Value = cli
        .post(env.url("/__task"))
        .header("X-AMN-Token", &env.token)
        .json(&json!({
            "路径": "资料/测试笔记.md",
            "行": 4,
            "勾": true,
            "基于": mt
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(r_task["ok"], json!(true), "r_task={r_task}");
    assert_eq!(r_task["现在"], json!("x"));
    let on_disk = fs::read_to_string(env.vault.join("资料/测试笔记.md")).unwrap();
    assert!(on_disk.contains("- [x] 核对退货话术"));

    // 5. 移入隔离废纸篓并撤销恢复
    let r_tr: Value = cli
        .post(env.url("/__trash"))
        .header("X-AMN-Token", &env.token)
        .json(&json!({"路径": "随手记/新建验证.md"}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(r_tr["ok"], json!(true));
    assert!(!env.vault.join("随手记/新建验证.md").exists());
    assert!(fs::read_dir(&env.trash_dir).unwrap().next().is_some());

    let r_un: Value = cli
        .post(env.url("/__untrash"))
        .header("X-AMN-Token", &env.token)
        .json(&json!({"路径": "随手记/新建验证.md"}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(r_un["ok"], json!(true));
    assert!(env.vault.join("随手记/新建验证.md").exists());
}

#[test]
fn test_default_account_name_concurrent_thread_safe() {
    use std::sync::{Arc, Barrier};

    let barrier = Arc::new(Barrier::new(16));
    let mut handles = Vec::new();
    for _ in 0..16 {
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            let first = crate::state::default_account_name();
            for _ in 0..50 {
                assert_eq!(crate::state::default_account_name(), first);
            }
            first
        }));
    }
    let names: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for n in &names[1..] {
        assert_eq!(n, &names[0]);
    }

    // 并发请求 /__status 与 /__profile 确认多线程 spawn_blocking 调用无竞争
    let env = TestEnv::start(9040);
    let b2 = Arc::new(Barrier::new(8));
    let mut req_handles = Vec::new();
    for i in 0..8 {
        let b = Arc::clone(&b2);
        let url = if i % 2 == 0 {
            env.url("/__status")
        } else {
            env.url("/__profile")
        };
        let cli = env.client();
        req_handles.push(std::thread::spawn(move || {
            b.wait();
            let resp = cli.get(&url).send().unwrap();
            assert_eq!(resp.status(), 200);
            let j: Value = resp.json().unwrap();
            assert_eq!(j["ok"], json!(true));
        }));
    }
    for h in req_handles {
        h.join().unwrap();
    }
}

#[test]
fn test_read_routes_block_hidden_amnote_dotdot_and_internal_symlinks() {
    use std::os::unix::fs::symlink;

    let env = TestEnv::start(9050);
    let cli = env.client();

    // 准备内部/隐藏目录及库内指向内部/隐藏目录的软链
    fs::create_dir_all(env.vault.join(".amnote")).unwrap();
    fs::create_dir_all(env.vault.join(".hidden")).unwrap();
    fs::create_dir_all(env.vault.join("sub")).unwrap();
    fs::create_dir_all(env.vault.join("_编辑备份")).unwrap();
    fs::create_dir_all(env.vault.join("__pycache__")).unwrap();

    fs::write(
        env.vault.join(".amnote/secret.md"),
        "# AMNOTE_SECRET_TOKEN\nsecret body\n",
    )
    .unwrap();
    fs::write(
        env.vault.join(".hidden/secret.md"),
        "# HIDDEN_SECRET_TOKEN\nsecret body\n",
    )
    .unwrap();
    fs::write(
        env.vault.join("_编辑备份/old.md"),
        "# BACKUP_SECRET\nold body\n",
    )
    .unwrap();
    fs::write(
        env.vault.join("__pycache__/cache.md"),
        "# PYCACHE_SECRET\ncache body\n",
    )
    .unwrap();

    symlink(
        env.vault.join(".amnote/secret.md"),
        env.vault.join("资料/link_to_amnote.md"),
    )
    .unwrap();
    symlink(
        env.vault.join(".hidden/secret.md"),
        env.vault.join("资料/link_to_hidden.md"),
    )
    .unwrap();

    let blocked_paths = [
        ".amnote/secret.md",
        ".hidden/secret.md",
        "sub/../.hidden/secret.md",
        "sub/../资料/测试笔记.md",
        "./资料/测试笔记.md",
        "资料//测试笔记.md",
        "资料%5C测试笔记.md",
        "_编辑备份/old.md",
        "__pycache__/cache.md",
        "资料/link_to_amnote.md",
        "资料/link_to_hidden.md",
    ];
    let endpoints = ["/__raw", "/__meta", "/__outline", "/__links"];

    for ep in endpoints {
        for bad in blocked_paths {
            let url = env.url(&format!("{ep}?path={bad}"));
            let resp = cli.get(&url).send().unwrap();
            assert_eq!(resp.status(), 200, "ep={ep} bad={bad}");
            let body_text = resp.text().unwrap();
            assert!(
                !body_text.contains("SECRET"),
                "leaked secret on {ep}?path={bad}: {body_text}"
            );
            let j: Value = serde_json::from_str(&body_text).unwrap();
            assert_eq!(
                j["ok"],
                json!(false),
                "expected ok=false for {ep}?path={bad}, got {j}"
            );
            assert_eq!(
                j["代码"],
                json!("bad_path"),
                "expected bad_path for {ep}?path={bad}, got {j}"
            );
        }

        // 对照：正常文档路径必须放行
        let ok_url = env.url(&format!(
            "{ep}?path=%E8%B5%84%E6%96%99/%E6%B5%8B%E8%AF%95%E7%AC%94%E8%AE%B0.md"
        ));
        let ok_j: Value = cli.get(&ok_url).send().unwrap().json().unwrap();
        assert_eq!(ok_j["ok"], json!(true), "normal path failed on {ep}: {ok_j}");
    }
}

#[test]
fn test_static_and_font_streaming_get_head_and_security_headers() {
    let env = TestEnv::start(9060);
    let cli = env.client();

    // 1. 超过多个 64 KiB 分块的大二进制静态文件（320 KiB）
    let mut big_bin = Vec::with_capacity(320 * 1024);
    for i in 0..(320 * 1024) {
        big_bin.push(((i * 31 + 7) & 0xff) as u8);
    }
    fs::write(env.vault.join("资料/large_asset.bin"), &big_bin).unwrap();

    // 2. 跨多块的 HTML 静态文件（~150 KiB），验证沙箱 CSP、nosniff、no-store 与无 CORS 不变
    let big_html = format!(
        "<!doctype html><html><body>{}</body></html>",
        "<p>streaming-html-chunk-payload</p>".repeat(4500)
    );
    fs::write(env.vault.join("资料/large_page.html"), big_html.as_bytes()).unwrap();

    // 3. 0 字节空文件
    fs::write(env.vault.join("资料/empty.txt"), b"").unwrap();

    // GET 大二进制文件
    let r_bin = cli
        .get(env.url("/%E8%B5%84%E6%96%99/large_asset.bin"))
        .send()
        .unwrap();
    assert_eq!(r_bin.status(), 200);
    assert_no_cors(r_bin.headers());
    assert_eq!(
        r_bin
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok()),
        Some(big_bin.len().to_string().as_str())
    );
    assert_eq!(
        r_bin
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let got_bin = r_bin.bytes().unwrap();
    assert_eq!(got_bin.as_ref(), big_bin.as_slice());

    // HEAD 大二进制文件：仅发头不读体
    let r_bin_head = cli
        .head(env.url("/%E8%B5%84%E6%96%99/large_asset.bin"))
        .send()
        .unwrap();
    assert_eq!(r_bin_head.status(), 200);
    assert_no_cors(r_bin_head.headers());
    assert_eq!(
        r_bin_head
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok()),
        Some(big_bin.len().to_string().as_str())
    );
    assert!(r_bin_head.bytes().unwrap().is_empty());

    // GET 大 HTML 文件：保留全部安全头
    let r_html = cli
        .get(env.url("/%E8%B5%84%E6%96%99/large_page.html"))
        .send()
        .unwrap();
    assert_eq!(r_html.status(), 200);
    assert_no_cors(r_html.headers());
    assert_eq!(
        r_html
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        r_html
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let csp = r_html
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("sandbox allow-scripts"), "csp={csp}");
    assert_eq!(r_html.text().unwrap(), big_html);

    // HEAD 大 HTML 文件：同样保留沙箱 CSP 与 Content-Length，body 为空
    let r_html_head = cli
        .head(env.url("/%E8%B5%84%E6%96%99/large_page.html"))
        .send()
        .unwrap();
    assert_eq!(r_html_head.status(), 200);
    assert_no_cors(r_html_head.headers());
    assert_eq!(
        r_html_head
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok()),
        Some(big_html.len().to_string().as_str())
    );
    assert!(r_html_head
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .contains("sandbox allow-scripts"));
    assert!(r_html_head.bytes().unwrap().is_empty());

    // GET 0 字节文件
    let r_empty = cli
        .get(env.url("/%E8%B5%84%E6%96%99/empty.txt"))
        .send()
        .unwrap();
    assert_eq!(r_empty.status(), 200);
    assert_eq!(
        r_empty
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok()),
        Some("0")
    );
    assert!(r_empty.bytes().unwrap().is_empty());

    // /__font/pmingliu：HEAD 与 GET 头保持一致且无 CORS
    let r_font_head = cli.head(env.url("/__font/pmingliu")).send().unwrap();
    assert_no_cors(r_font_head.headers());
    if r_font_head.status() == 200 {
        let cl: usize = r_font_head
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
            .unwrap();
        assert_eq!(
            r_font_head
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("font/ttf")
        );
        assert_eq!(
            r_font_head
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("private, max-age=86400")
        );
        assert_eq!(
            r_font_head
                .headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert!(r_font_head.bytes().unwrap().is_empty());

        let r_font_get = cli.get(env.url("/__font/pmingliu")).send().unwrap();
        assert_eq!(r_font_get.status(), 200);
        assert_no_cors(r_font_get.headers());
        assert_eq!(r_font_get.bytes().unwrap().len(), cl);
    } else {
        assert_eq!(r_font_head.status(), 404);
    }

    // 直接测试 stream_file_body 提前丢弃接收端不会阻塞或泄漏
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let f = fs::File::open(env.vault.join("资料/large_asset.bin")).unwrap();
        let body = crate::routes_read::stream_file_body(f, big_bin.len() as u64);
        drop(body);
    });
}

#[test]
fn test_post_rescan_body_size_limit_and_empty_body() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let env = TestEnv::start(9070);
    let cli = env.client();

    // 1. 空请求体（0 字节）允许按 {} 正常返回 200
    let r_empty = cli
        .post(env.url("/__rescan"))
        .header("X-AMN-Token", &env.token)
        .send()
        .unwrap();
    assert_eq!(r_empty.status(), 200);
    let j_empty: Value = r_empty.json().unwrap();
    assert_eq!(j_empty["ok"], json!(true));

    // 2. 空对象 `{}` 正常返回 200
    let r_obj = cli
        .post(env.url("/__rescan"))
        .header("X-AMN-Token", &env.token)
        .json(&json!({}))
        .send()
        .unwrap();
    assert_eq!(r_obj.status(), 200);
    let j_obj: Value = r_obj.json().unwrap();
    assert_eq!(j_obj["ok"], json!(true));

    // 3. 超 1 MB 负载（带 Content-Length）必须返回 413 且 ok: false, 代码: too_big
    let huge = format!("{{\"pad\":\"{}\"}}", "x".repeat(1_050_000));
    let r_big = cli
        .post(env.url("/__rescan"))
        .header("X-AMN-Token", &env.token)
        .header("Content-Type", "application/json")
        .body(huge)
        .send()
        .unwrap();
    assert_eq!(r_big.status(), 413);
    assert_no_cors(r_big.headers());
    let j_big: Value = r_big.json().unwrap();
    assert_eq!(j_big["ok"], json!(false));
    assert_eq!(j_big["代码"], json!("too_big"));

    // 4. 超 1 MB 负载（chunked 流式无 Content-Length）同样必须立刻截断并返回 413
    let mut stream = TcpStream::connect(("127.0.0.1", env.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let head = format!(
        "POST /__rescan HTTP/1.1\r\n\
         Host: 127.0.0.1:{}\r\n\
         X-AMN-Token: {}\r\n\
         Content-Type: application/json\r\n\
         Transfer-Encoding: chunked\r\n\
         Connection: close\r\n\r\n",
        env.port, env.token
    );
    stream.write_all(head.as_bytes()).unwrap();
    let chunk_data = vec![b'x'; 64 * 1024];
    let chunk_hdr = format!("{:x}\r\n", chunk_data.len());
    for _ in 0..18 {
        if stream.write_all(chunk_hdr.as_bytes()).is_err()
            || stream.write_all(&chunk_data).is_err()
            || stream.write_all(b"\r\n").is_err()
        {
            break;
        }
    }
    let _ = stream.write_all(b"0\r\n\r\n");
    let _ = stream.flush();

    let mut raw_resp = Vec::new();
    let _ = stream.read_to_end(&mut raw_resp);
    let resp_str = String::from_utf8_lossy(&raw_resp);
    let (resp_head, resp_body) = resp_str
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("invalid http response: {resp_str:?}"));
    assert!(
        resp_head.starts_with("HTTP/1.1 413"),
        "expected HTTP/1.1 413, got head={resp_head:?}"
    );
    let j_chunked: Value = serde_json::from_str(resp_body).unwrap();
    assert_eq!(j_chunked["ok"], json!(false));
    assert_eq!(j_chunked["代码"], json!("too_big"));

    // 5. 非法 JSON 与非对象 JSON 不得静默吞错返 ok: true
    let r_bad_json = cli
        .post(env.url("/__rescan"))
        .header("X-AMN-Token", &env.token)
        .body("{broken")
        .send()
        .unwrap();
    let j_bad_json: Value = r_bad_json.json().unwrap();
    assert_eq!(j_bad_json["ok"], json!(false));
    assert_eq!(j_bad_json["代码"], json!("bad_type"));

    let r_arr = cli
        .post(env.url("/__rescan"))
        .header("X-AMN-Token", &env.token)
        .body("[1, 2, 3]")
        .send()
        .unwrap();
    let j_arr: Value = r_arr.json().unwrap();
    assert_eq!(j_arr["ok"], json!(false));
    assert_eq!(j_arr["代码"], json!("bad_type"));
}
