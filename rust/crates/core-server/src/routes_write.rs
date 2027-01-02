//! 全部 13 条 POST 路由实现：
//! `/__rescan`、`/__save`（贴图 / 新建 / 覆写 + 改名）、`/__task`（行级单字节勾选）、
//! `/__trash`、`/__untrash`、`/__config`、`/__notebooks`、`/__profile`、`/__state`、
//! `/__reveal`、`/__external`、`/__extopen`、`/__agent_setup`。

use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body};
use axum::extract::{OriginalUri, State};
use axum::http::header::CONTENT_LENGTH;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::Local;
use core_extract::lark_img::{fetch_img_url, sniff_img, IMG_MAX};
use core_extract::markdown::{task_match, task_text_of, task_toggle_char};
use core_fs::{
    default_trash_dir, fold, is_strictly_within, portal_backup, read_regular_bytes, realpath_lex,
    resolve_edit_path, Place, TrashError,
};
use core_i18n::{bad_json, t, tf, Lang, Msg};
use core_index::{
    sync_vault, vault_needs_rescan, write_config_patch, Vault, MAP_BUDGET, MAP_FILE, MAP_MAX,
    MAP_NOTE,
};
use serde_json::{json, Map, Value};

use crate::routes_read::view_full;
use crate::security::{
    deny_json, extract_agent_header, json_bad, json_err_str, json_ok, json_raw_str, json_truthy,
    read_post_json, require_token, resolve_lang, QueryParams, CAP_DEFAULT, CAP_PROFILE, CAP_SAVE,
};
use crate::state::{
    atomic_write_file, nfc_str, now_iso_str, now_unix_secs, shell_quote, AppState, AGENTS_FILE,
    AVATAR_MAX, EXT_MAX, SKILL_MARK, SKILL_MARK_LINES,
};

const IMG_SUB: &str = "_图";
const NEW_MD_MAX_BYTES: usize = 1_000_000;
const SAVE_MD_MAX_BYTES: usize = 8_000_000;

fn edit_full(v: &Vault, rel: &str, must_exist: bool, lang: Lang) -> Result<PathBuf, Msg> {
    let full =
        resolve_edit_path(&v.root(), &v.real_root(), rel, true).map_err(|k| t(lang, k))?;
    if must_exist {
        let is_file = fs::metadata(&full).map(|m| m.is_file()).unwrap_or(false);
        if !is_file {
            return Err(t(lang, "文件不在了"));
        }
    } else if fs::symlink_metadata(&full).is_ok() || full.exists() {
        return Err(t(lang, "同名文件已经有了"));
    }
    Ok(full)
}

fn dir_of_rel(rel: &str) -> &str {
    match rel.rsplit_once('/') {
        Some((head, _)) => head,
        None => "",
    }
}

fn mtime_of_real(v: &Vault, full: &Path) -> String {
    Place::open(&v.real_root(), full, false)
        .and_then(|pl| pl.mtime_str())
        .unwrap_or_default()
}

fn map_img_err(lang: Lang, err_str: &str) -> Msg {
    let max_mb = (IMG_MAX / 1024 / 1024).to_string();
    if err_str.starts_with("这张超过 ") && err_str.ends_with(" MB 了") {
        return tf(lang, "这张超过 {m} MB 了", &[("m", &max_mb)]);
    }
    if let Some(rest) = err_str.strip_prefix("这张 ") {
        if let Some((n_str, _)) = rest.split_once(" MB，上限 ") {
            return tf(
                lang,
                "这张 {n} MB，上限 {m} MB",
                &[("n", n_str), ("m", &max_mb)],
            );
        }
    }
    t(lang, err_str)
}

fn map_trash_err(lang: Lang, err: TrashError) -> Msg {
    if let Some(io_err) = err.source {
        let es = io_err.to_string();
        if err.message.starts_with("打不开废纸篓：") {
            return tf(lang, "打不开废纸篓：{e}", &[("e", &es)]);
        }
        if err.message.starts_with("挪不进废纸篓：") {
            return tf(lang, "挪不进废纸篓：{e}", &[("e", &es)]);
        }
        if err.message.starts_with("挪不回去：") {
            return tf(lang, "挪不回去：{e}", &[("e", &es)]);
        }
    }
    t(lang, &err.message)
}

// ── 1. POST /__rescan ────────────────────────────────────────────────

pub async fn post_rescan(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }

    if let Some(cl_hdr) = headers.get(CONTENT_LENGTH) {
        if let Ok(s) = cl_hdr.to_str() {
            if let Ok(n) = s.trim().parse::<usize>() {
                if n > CAP_DEFAULT {
                    return deny_json(StatusCode::PAYLOAD_TOO_LARGE, &t(lang, "请求体为空或过大"));
                }
            }
        }
    }

    let raw_bytes = match to_bytes(body, CAP_DEFAULT).await {
        Ok(b) => b,
        Err(_) => {
            return deny_json(StatusCode::PAYLOAD_TOO_LARGE, &t(lang, "请求体为空或过大"));
        }
    };
    let mut req_obj = if raw_bytes.is_empty() {
        Map::new()
    } else {
        let text = match std::str::from_utf8(&raw_bytes) {
            Ok(s) => s,
            Err(e) => {
                let es = e.to_string();
                return json_bad(&tf(
                    lang,
                    "请求不是合法 JSON：{e}",
                    &[("e", &es)],
                ));
            }
        };
        let val: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => {
                let es = e.to_string();
                return json_bad(&tf(
                    lang,
                    "请求不是合法 JSON：{e}",
                    &[("e", &es)],
                ));
            }
        };
        match val.as_object() {
            Some(obj) => obj.clone(),
            None => return json_bad(&t(lang, "配置得是一个对象")),
        }
    };
    if !req_obj.get("nb").is_some_and(|v| json_truthy(Some(v))) {
        let nbq = query.get_or_empty("nb").trim();
        if !nbq.is_empty() {
            req_obj.insert("nb".to_string(), Value::String(nbq.to_string()));
        }
    }

    let out = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let nb_name = req_obj
            .get("nb")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let force_all = json_truthy(req_obj.get("强制")) || json_truthy(req_obj.get("全部"));
        let one = if !nb_name.is_empty() {
            state.registry.get_by_name(nb_name)
        } else {
            None
        };

        let which: Vec<Arc<Vault>> = if let Some(v) = one {
            vec![v]
        } else if force_all {
            state.registry.online()
        } else {
            state
                .registry
                .online()
                .into_iter()
                .filter(|v| vault_needs_rescan(v))
                .collect()
        };

        for v in which {
            let res = sync_vault(&v);
            state.invalidate_vault_caches(&v.vid);
            if let Err(e) = res {
                return Err(e.to_string());
            }
        }
        Ok(state.tree_view_json(lang))
    })
    .await;

    match out {
        Ok(Ok(raw_json)) => json_raw_str(raw_json),
        Ok(Err(e)) => json_err_str(e),
        Err(e) => json_err_str(e.to_string()),
    }
}

// ── 2. POST /__save（贴图 / 新建 / 覆写 + 改名） ─────────────────────

pub async fn post_save(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let agent = extract_agent_header(&headers);
    let req_val = match read_post_json(&headers, &query, body, CAP_SAVE, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let state_bg = Arc::clone(&state);
    let res = tokio::task::spawn_blocking(move || {
        save_route_sync(&state_bg, &req_val, &agent, lang)
    })
    .await;

    match res {
        Ok((val, sync_vault_opt)) => {
            if let Some(v) = sync_vault_opt {
                state.kick_sync(Some(v));
            }
            json_ok(&val)
        }
        Err(e) => json_err_str(e.to_string()),
    }
}

fn save_route_sync(
    state: &AppState,
    req_val: &Value,
    agent: &str,
    lang: Lang,
) -> (Value, Option<Arc<Vault>>) {
    let Some(req) = req_val.as_object() else {
        return (bad_json(&t(lang, "配置得是一个对象")), None);
    };
    let raw_path = req
        .get("路径")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let (v, rel) = match state.registry.resolve_path(raw_path, lang) {
        Ok(pair) => pair,
        Err(m) => return (bad_json(&m), None),
    };
    if let Err(k) = resolve_edit_path(&v.root(), &v.real_root(), &rel, true) {
        return (bad_json(&t(lang, k)), None);
    }

    let mut new_rel = req
        .get("新路径")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !new_rel.is_empty() && state.registry.is_multi() {
        let Some((seg, rest)) = new_rel.split_once('/') else {
            return (bad_json(&t(lang, "只能改文件名")), None);
        };
        if fold(seg) != fold(&v.name()) || rest.is_empty() {
            return (bad_json(&t(lang, "只能改文件名")), None);
        }
        new_rel = rest.to_string();
    }

    let agent_opt = if agent.is_empty() { None } else { Some(agent) };

    if json_truthy(req.get("图片")) {
        let val = save_img_sync(&v, &rel, req.get("图片"), lang);
        let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
        return (val, if ok { Some(v) } else { None });
    }

    let mut val = if json_truthy(req.get("新建")) {
        new_md_sync(state, &v, &rel, req, agent_opt, lang)
    } else {
        save_md_sync(state, &v, &rel, &new_rel, req, agent_opt, lang)
    };

    if let Some(obj) = val.as_object_mut() {
        if let Some(p) = obj
            .get("路径")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        {
            obj.insert(
                "路径".to_string(),
                Value::String(state.registry.out_path(&v, &p)),
            );
        }
    }

    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let unchanged = val.get("未改").and_then(Value::as_bool).unwrap_or(false);
    let kick = if ok && !unchanged { Some(v) } else { None };
    (val, kick)
}

fn decode_img_b64_localized(raw64: &str, lang: Lang) -> Result<(Vec<u8>, &'static str), Msg> {
    if raw64.is_empty() {
        return Err(t(lang, "图片数据不对"));
    }
    let max_mb = (IMG_MAX / 1024 / 1024).to_string();
    if raw64.len() > IMG_MAX * 4 / 3 + 1024 {
        return Err(tf(lang, "这张超过 {m} MB 了", &[("m", &max_mb)]));
    }
    let blob = STANDARD
        .decode(raw64)
        .map_err(|_| t(lang, "图片数据不对"))?;
    if blob.is_empty() {
        return Err(t(lang, "图片是空的"));
    }
    if blob.len() > IMG_MAX {
        let n_mb = (blob.len() / 1024 / 1024).to_string();
        return Err(tf(
            lang,
            "这张 {n} MB，上限 {m} MB",
            &[("n", &n_mb), ("m", &max_mb)],
        ));
    }
    let ext = sniff_img(&blob).ok_or_else(|| t(lang, "只收 png / jpg / gif / webp"))?;
    Ok((blob, ext))
}

fn read_local_img_localized(raw_path: &str, lang: Lang) -> Result<(Vec<u8>, &'static str), Msg> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(t(lang, "路径不合法"));
    }
    let expanded = if trimmed == "~" {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(trimmed))
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|| PathBuf::from(trimmed))
    } else {
        PathBuf::from(trimmed)
    };
    if !expanded.is_absolute() {
        return Err(t(lang, "路径不合法"));
    }
    let full = realpath_lex(&expanded).map_err(|_| t(lang, "路径不合法"))?;
    let meta = fs::metadata(&full).map_err(|_| t(lang, "这个文件不是图片"))?;
    if !meta.is_file() {
        return Err(t(lang, "这个文件不是图片"));
    }
    let max_mb = (IMG_MAX / 1024 / 1024).to_string();
    if meta.len() > IMG_MAX as u64 {
        return Err(tf(lang, "这张超过 {m} MB 了", &[("m", &max_mb)]));
    }
    if meta.len() == 0 {
        return Err(t(lang, "图片是空的"));
    }
    let blob = read_regular_bytes(&full).map_err(|e| {
        let es = e.to_string();
        tf(lang, "读不了这张图：{e}", &[("e", &es)])
    })?;
    if blob.is_empty() {
        return Err(t(lang, "图片是空的"));
    }
    let ext = sniff_img(&blob).ok_or_else(|| t(lang, "只收 png / jpg / gif / webp"))?;
    Ok((blob, ext))
}

fn save_img_sync(v: &Vault, rel: &str, img_val: Option<&Value>, lang: Lang) -> Value {
    let Some(img) = img_val.and_then(Value::as_object) else {
        return bad_json(&t(lang, "图片数据不对"));
    };
    let md_full = match edit_full(v, rel, true, lang) {
        Ok(f) => f,
        Err(m) => return bad_json(&m),
    };

    let raw64 = img.get("数据").and_then(Value::as_str).unwrap_or("");
    let url = img.get("网址").and_then(Value::as_str).unwrap_or("").trim();
    let fpath = img.get("文件").and_then(Value::as_str).unwrap_or("").trim();

    let fetched = if !raw64.is_empty() {
        decode_img_b64_localized(raw64, lang)
    } else if !url.is_empty() {
        fetch_img_url(url).map_err(|es| map_img_err(lang, &es))
    } else if !fpath.is_empty() {
        read_local_img_localized(fpath, lang)
    } else {
        Err(t(lang, "图片数据不对"))
    };

    let (blob, ext) = match fetched {
        Ok(pair) => pair,
        Err(m) => return bad_json(&m),
    };

    let md_parent = match md_full.parent() {
        Some(p) => p,
        None => return bad_json(&t(lang, "这个位置不给写")),
    };
    let img_dir = match realpath_lex(&md_parent.join(IMG_SUB)) {
        Ok(d) => d,
        Err(_) => return bad_json(&t(lang, "这个位置不给写")),
    };
    let real_root = v.real_root();
    if !is_strictly_within(&img_dir, &real_root) {
        return bad_json(&t(lang, "这个位置不给写"));
    }

    let pl = match Place::open(&real_root, &img_dir.join("x"), true) {
        Ok(p) => p,
        Err(e) => {
            let es = e.to_string();
            return bad_json(&tf(lang, "图片写不进去：{e}", &[("e", &es)]));
        }
    };

    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    for i in 0..32u32 {
        let now = Local::now();
        let ms = now.timestamp_subsec_millis() % 1000;
        let stem = format!("{}-{:03}", now.format("%Y%m%d-%H%M%S"), ms);
        let name = if i == 0 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem}-{i:02}.{ext}")
        };
        let Ok(c_name) = CString::new(name.as_bytes()) else {
            continue;
        };
        let fd = unsafe { libc::openat(pl.dir_fd(), c_name.as_ptr(), flags, 0o666 as libc::c_uint) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            let es = err.to_string();
            return bad_json(&tf(lang, "图片写不进去：{e}", &[("e", &es)]));
        }
        let mut f = unsafe { fs::File::from_raw_fd(fd) };
        if let Err(e) = f.write_all(&blob).and_then(|_| f.flush()) {
            drop(f);
            unsafe {
                libc::unlinkat(pl.dir_fd(), c_name.as_ptr(), 0);
            }
            let es = e.to_string();
            return bad_json(&tf(lang, "图片写不进去：{e}", &[("e", &es)]));
        }
        return json!({
            "ok": true,
            "相对路径": format!("{IMG_SUB}/{name}"),
            "字节": blob.len(),
        });
    }

    bad_json(&tf(lang, "图片写不进去：{e}", &[("e", "exists")]))
}

fn new_md_sync(
    state: &AppState,
    v: &Vault,
    rel: &str,
    req: &Map<String, Value>,
    agent_opt: Option<&str>,
    lang: Lang,
) -> Value {
    if !rel.ends_with(".md") {
        return bad_json(&t(lang, "只能新建 md"));
    }
    let Some(body) = req.get("正文").and_then(Value::as_str) else {
        return bad_json(&t(lang, "正文不能是空的"));
    };
    if body.trim().is_empty() {
        return bad_json(&t(lang, "正文不能是空的"));
    }
    if body.len() > NEW_MD_MAX_BYTES {
        return bad_json(&t(lang, "新建时正文别超过 1 MB"));
    }
    let full = match edit_full(v, rel, false, lang) {
        Ok(f) => f,
        Err(m) => return bad_json(&m),
    };
    let parent_exists = full.parent().is_some_and(Path::is_dir);
    if !parent_exists {
        let nd_prefix = format!("{}/", v.config().effective_quick_notes_dir());
        if !rel.starts_with(&nd_prefix) {
            return bad_json(&t(lang, "这个文件夹还不存在，先在访达里建好"));
        }
    }

    let _guard = state.locks.lock_one(&full);
    let pl = match Place::open(&v.real_root(), &full, true) {
        Ok(p) => p,
        Err(e) => {
            let es = e.to_string();
            return bad_json(&tf(lang, "写不进去：{e}", &[("e", &es)]));
        }
    };
    v.note_portal_write(rel, agent_opt);
    if let Err(e) = pl.create_excl(body.as_bytes()) {
        if e.raw_os_error() == Some(libc::EEXIST) {
            return bad_json(&t(lang, "同名文件刚被建走了，换个标题"));
        }
        let es = e.to_string();
        return bad_json(&tf(lang, "写不进去：{e}", &[("e", &es)]));
    }
    let stamp = pl.mtime_str().unwrap_or_default();
    json!({
        "ok": true,
        "路径": rel,
        "字节": body.len(),
        "改于": stamp,
    })
}

fn rename_md_locked(
    v: &Vault,
    rel: &str,
    new_rel: &str,
    agent_opt: Option<&str>,
    lang: Lang,
) -> Result<String, Msg> {
    let new_rel = new_rel.trim();
    if new_rel.is_empty() || new_rel == rel {
        return Ok(rel.to_string());
    }
    if dir_of_rel(new_rel) != dir_of_rel(rel) {
        return Err(t(lang, "只能改文件名"));
    }
    if fold(new_rel) == fold(rel) {
        return Err(t(lang, "同名文件已经有了"));
    }
    let dest = edit_full(v, new_rel, false, lang)?;
    let src = edit_full(v, rel, true, lang)?;

    let real_root = v.real_root();
    let a = Place::open(&real_root, &src, false).map_err(|e| {
        let es = e.to_string();
        tf(lang, "改名失败：{e}", &[("e", &es)])
    })?;
    let b = Place::open(&real_root, &dest, false).map_err(|e| {
        let es = e.to_string();
        tf(lang, "改名失败：{e}", &[("e", &es)])
    })?;

    if b.lstat().is_ok() {
        return Err(t(lang, "同名文件已经有了"));
    }

    v.note_portal_write(new_rel, agent_opt);
    v.note_portal_move(rel, agent_opt);
    v.note_portal_move(new_rel, agent_opt);
    if let Err(e) = a.rename_to(&b) {
        let _ = v.take_portal_move(rel);
        let _ = v.take_portal_move(new_rel);
        let es = e.to_string();
        return Err(tf(lang, "改名失败：{e}", &[("e", &es)]));
    }
    v.invalidate_fp_cache();
    Ok(new_rel.to_string())
}

fn save_md_sync(
    state: &AppState,
    v: &Vault,
    rel: &str,
    new_rel: &str,
    req: &Map<String, Value>,
    agent_opt: Option<&str>,
    lang: Lang,
) -> Value {
    let force = json_truthy(req.get("强制"));
    let pure_rename = json_truthy(req.get("纯改名"));

    let full = match edit_full(v, rel, true, lang) {
        Ok(f) => f,
        Err(m) => return bad_json(&m),
    };
    let Some(body) = req.get("正文").and_then(Value::as_str) else {
        return bad_json(&t(lang, "正文得是文本"));
    };
    if body.len() > SAVE_MD_MAX_BYTES {
        return bad_json(&t(lang, "这份太大了（超过 8 MB），别在门户里改"));
    }

    let rename_dest = if !new_rel.is_empty() && new_rel != rel {
        resolve_edit_path(&v.root(), &v.real_root(), new_rel, true).ok()
    } else {
        None
    };

    let mut lock_targets = vec![full.clone()];
    if let Some(ref rd) = rename_dest {
        lock_targets.push(rd.clone());
    }
    let _guard = state.locks.lock_paths(&lock_targets);

    let pl = match Place::open(&v.real_root(), &full, false) {
        Ok(p) => p,
        Err(e) => {
            let es = e.to_string();
            return bad_json(&tf(lang, "读不了原文：{e}", &[("e", &es)]));
        }
    };
    let old = match pl.read_to_string() {
        Ok(s) => s,
        Err(e) => {
            let es = e.to_string();
            return bad_json(&tf(lang, "读不了原文：{e}", &[("e", &es)]));
        }
    };

    let based = req
        .get("基于")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let now = pl.mtime_str().unwrap_or_default();
    let clash = !based.is_empty() && based != now;

    if pure_rename || old == body {
        let nbytes = old.len();
        if new_rel.is_empty() || new_rel == rel {
            return json!({
                "ok": true,
                "结果": t(lang, "没有改动").text,
                "路径": rel,
                "字节": {"写前": nbytes, "写后": nbytes},
                "改于": now,
                "未改": true,
            });
        }
        if clash && !force {
            return conflict_json(lang, &now);
        }
        let renamed = match rename_md_locked(v, rel, new_rel, agent_opt, lang) {
            Ok(r) => r,
            Err(m) => return bad_json(&m),
        };
        let new_full = resolve_edit_path(&v.root(), &v.real_root(), &renamed, true)
            .unwrap_or_else(|_| realpath_lex(&v.root().join(&renamed)).unwrap_or_else(|_| full.clone()));
        return json!({
            "ok": true,
            "结果": t(lang, "已保存").text,
            "路径": renamed,
            "字节": {"写前": nbytes, "写后": nbytes},
            "备份": ".amnote/backups",
            "留档": "",
            "改于": mtime_of_real(v, &new_full),
        });
    }

    if clash && !force {
        return conflict_json(lang, &now);
    }

    let bak = portal_backup(&v.real_root(), rel, &old, clash);
    let rel_for_cb = rel.to_string();
    let before = |_tmp: &str, _st: &libc::stat| {
        v.note_portal_write(&rel_for_cb, agent_opt);
    };
    if let Err(e) = pl.swap_in(body.as_bytes(), Some(&before), true) {
        let es = e.to_string();
        return bad_json(&tf(lang, "写失败：{e}", &[("e", &es)]));
    }

    let mut final_rel = rel.to_string();
    let mut final_full = full.clone();
    if !new_rel.is_empty() {
        if let Ok(renamed) = rename_md_locked(v, rel, new_rel, agent_opt, lang) {
            final_rel = renamed;
            final_full = resolve_edit_path(&v.root(), &v.real_root(), &final_rel, true)
                .unwrap_or_else(|_| {
                    realpath_lex(&v.root().join(&final_rel)).unwrap_or_else(|_| full.clone())
                });
        }
    }

    let final_mtime = if final_full == full {
        pl.mtime_str().unwrap_or_default()
    } else {
        mtime_of_real(v, &final_full)
    };

    json!({
        "ok": true,
        "结果": t(lang, "已保存").text,
        "路径": final_rel,
        "字节": {"写前": old.len(), "写后": body.len()},
        "备份": ".amnote/backups",
        "留档": bak,
        "改于": final_mtime,
    })
}

fn conflict_json(lang: Lang, now: &str) -> Value {
    let mut out = bad_json(&tf(
        lang,
        "你打开编辑之后，这份在别处被改过（{now}）。继续保存会盖掉那次改动。",
        &[("now", now)],
    ));
    if let Some(obj) = out.as_object_mut() {
        obj.insert("需确认".to_string(), Value::Bool(true));
    }
    out
}

fn task_stale_json(lang: Lang, now: &str) -> Value {
    let mut out = conflict_json(lang, now);
    if let Some(obj) = out.as_object_mut() {
        obj.insert("代码".to_string(), Value::String("conflict".to_string()));
        obj.insert("改于".to_string(), Value::String(now.to_string()));
    }
    out
}

// ── 3. POST /__task（行级单字节切换 [ ] ↔ [x]） ─────────────────────

pub async fn post_task(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let agent = extract_agent_header(&headers);
    let req_val = match read_post_json(&headers, &query, body, CAP_DEFAULT, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let state_bg = Arc::clone(&state);
    let res = tokio::task::spawn_blocking(move || {
        task_toggle_sync(&state_bg, &req_val, &agent, lang)
    })
    .await;

    match res {
        Ok((val, kick_v)) => {
            if let Some(v) = kick_v {
                state.kick_sync(Some(v));
            }
            json_ok(&val)
        }
        Err(e) => json_err_str(e.to_string()),
    }
}

fn task_toggle_sync(
    state: &AppState,
    req_val: &Value,
    agent: &str,
    lang: Lang,
) -> (Value, Option<Arc<Vault>>) {
    let Some(req) = req_val.as_object() else {
        return (bad_json(&t(lang, "配置得是一个对象")), None);
    };
    if req.contains_key("文") {
        return (bad_json(&t(lang, "这个接口只支持勾选")), None);
    }
    let raw_path = req
        .get("路径")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let (v, rel) = match state.registry.resolve_path(raw_path, lang) {
        Ok(pair) => pair,
        Err(m) => return (bad_json(&m), None),
    };
    let full = match edit_full(&v, &rel, true, lang) {
        Ok(f) => f,
        Err(m) => return (bad_json(&m), None),
    };
    let want = json_truthy(req.get("勾"));
    let Some(n_u64) = req
        .get("行")
        .and_then(|v| if v.is_i64() { v.as_i64() } else { None })
        .filter(|&i| i >= 0)
        .map(|i| i as usize)
    else {
        return (bad_json(&t(lang, "行号超出这份的范围")), None);
    };

    let _guard = state.locks.lock_one(&full);
    let pl = match Place::open(&v.real_root(), &full, false) {
        Ok(p) => p,
        Err(e) => {
            let es = e.to_string();
            return (bad_json(&tf(lang, "读不了原文：{e}", &[("e", &es)])), None);
        }
    };
    let raw_bytes = match pl.read_bytes() {
        Ok(b) => b,
        Err(e) => {
            let es = e.to_string();
            return (bad_json(&tf(lang, "读不了原文：{e}", &[("e", &es)])), None);
        }
    };
    let old = match String::from_utf8(raw_bytes) {
        Ok(s) => s,
        Err(e) => {
            let es = e.to_string();
            return (bad_json(&tf(lang, "读不了原文：{e}", &[("e", &es)])), None);
        }
    };

    let mut lines: Vec<String> = old.split('\n').map(String::from).collect();
    let now = pl.mtime_str().unwrap_or_default();
    let based = req
        .get("基于")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if based.is_empty() || based != now {
        return (task_stale_json(lang, &now), None);
    }
    if n_u64 >= lines.len() {
        return (bad_json(&t(lang, "行号超出这份的范围")), None);
    }

    let Some((_, cur_ch)) = task_match(&lines[n_u64]) else {
        return (task_stale_json(lang, &now), None);
    };
    if (cur_ch == ' ') != want {
        return (task_stale_json(lang, &now), None);
    }

    if let Some(exp_val) = req.get("期望") {
        let Some(expect_str) = exp_val.as_str() else {
            return (task_stale_json(lang, &now), None);
        };
        if task_text_of(&lines[n_u64]).as_deref() != Some(expect_str) {
            return (task_stale_json(lang, &now), None);
        }
    }

    let Some(toggled_line) = task_toggle_char(&lines[n_u64], want) else {
        return (task_stale_json(lang, &now), None);
    };
    lines[n_u64] = toggled_line;
    let body = lines.join("\n");

    let bak = portal_backup(&v.real_root(), &rel, &old, false);
    let agent_opt = if agent.is_empty() { None } else { Some(agent) };
    let rel_cb = rel.clone();
    let before = |_tmp: &str, _st: &libc::stat| {
        v.note_portal_write(&rel_cb, agent_opt);
    };
    if let Err(e) = pl.swap_in(body.as_bytes(), Some(&before), true) {
        let es = e.to_string();
        return (bad_json(&tf(lang, "写失败：{e}", &[("e", &es)])), None);
    }

    let ch = if want { "x" } else { " " };
    let new_mtime = pl.mtime_str().unwrap_or_default();
    let val = json!({
        "ok": true,
        "路径": state.registry.out_path(&v, &rel),
        "行": n_u64,
        "现在": ch,
        "行文": lines[n_u64],
        "留档": bak,
        "改于": new_mtime,
    });
    (val, Some(v))
}

// ── 4. POST /__trash 与 POST /__untrash ──────────────────────────────

pub async fn post_trash(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let agent = extract_agent_header(&headers);
    let req_val = match read_post_json(&headers, &query, body, CAP_DEFAULT, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let state_bg = Arc::clone(&state);
    let res = tokio::task::spawn_blocking(move || -> (Value, Option<Arc<Vault>>) {
        let raw_path = req_val
            .get("路径")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let (v, rel) = match state_bg.registry.resolve_path(raw_path, lang) {
            Ok(pair) => pair,
            Err(m) => return (bad_json(&m), None),
        };
        let trash_dir = match state_bg.trash_dir_override.clone() {
            Some(d) => d,
            None => match default_trash_dir() {
                Ok(d) => d,
                Err(e) => {
                    let es = e.to_string();
                    return (bad_json(&tf(lang, "打不开废纸篓：{e}", &[("e", &es)])), None);
                }
            },
        };
        let agent_opt = if agent.is_empty() {
            None
        } else {
            Some(agent.as_str())
        };
        let on_before = |r: &str| v.note_portal_move(r, agent_opt);
        let on_fail = |r: &str| {
            let _ = v.take_portal_move(r);
        };
        match state_bg.trash.trash(
            &state_bg.locks,
            &v.vid,
            &v.root(),
            &v.real_root(),
            &rel,
            &trash_dir,
            Some(&on_before),
            Some(&on_fail),
        ) {
            Ok(tr) => (
                json!({
                    "ok": true,
                    "路径": state_bg.registry.out_path(&v, &tr.rel),
                    "废纸篓": tr.trash_path.to_string_lossy(),
                }),
                Some(v),
            ),
            Err(e) => (bad_json(&map_trash_err(lang, e)), None),
        }
    })
    .await;

    match res {
        Ok((val, kick_v)) => {
            if let Some(v) = kick_v {
                state.kick_sync(Some(v));
            }
            json_ok(&val)
        }
        Err(e) => json_err_str(e.to_string()),
    }
}

pub async fn post_untrash(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let agent = extract_agent_header(&headers);
    let req_val = match read_post_json(&headers, &query, body, CAP_DEFAULT, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let state_bg = Arc::clone(&state);
    let res = tokio::task::spawn_blocking(move || -> (Value, Option<Arc<Vault>>) {
        let raw_path = req_val
            .get("路径")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let (v, rel) = match state_bg.registry.resolve_path(raw_path, lang) {
            Ok(pair) => pair,
            Err(m) => return (bad_json(&m), None),
        };
        let agent_opt = if agent.is_empty() {
            None
        } else {
            Some(agent.as_str())
        };
        let on_before = |r: &str| v.note_portal_move(r, agent_opt);
        let on_fail = |r: &str| {
            let _ = v.take_portal_move(r);
        };
        match state_bg.trash.untrash(
            &state_bg.locks,
            &v.vid,
            &v.root(),
            &v.real_root(),
            &rel,
            Some(&on_before),
            Some(&on_fail),
        ) {
            Ok(ur) => (
                json!({
                    "ok": true,
                    "路径": state_bg.registry.out_path(&v, &ur.rel),
                }),
                Some(v),
            ),
            Err(e) => (bad_json(&map_trash_err(lang, e)), None),
        }
    })
    .await;

    match res {
        Ok((val, kick_v)) => {
            if let Some(v) = kick_v {
                state.kick_sync(Some(v));
            }
            json_ok(&val)
        }
        Err(e) => json_err_str(e.to_string()),
    }
}

// ── 5. POST /__config ────────────────────────────────────────────────

pub async fn post_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let req_val = match read_post_json(&headers, &query, body, CAP_DEFAULT, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let Some(obj) = req_val.as_object() else {
            return Err(t(lang, "配置得是一个对象"));
        };
        let nb = obj
            .get("nb")
            .or_else(|| obj.get("笔记本"))
            .and_then(Value::as_str);
        let v = state.registry.resolve_nb_arg(nb, lang)?;
        let problems = write_config_patch(&v.config_path(), &req_val, lang)?;
        v.invalidate_rules_cache();
        state.invalidate_vault_caches(&v.vid);
        Ok(json!({
            "ok": true,
            "问题": problems,
            "笔记本": v.name(),
        }))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_err_str(e.to_string()),
    }
}

// ── 6. POST /__notebooks（含 VaultWatcher 热更新） ───────────────────

pub async fn post_notebooks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let req_val = match read_post_json(&headers, &query, body, CAP_DEFAULT, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let state_bg = Arc::clone(&state);
    let out = tokio::task::spawn_blocking(move || -> (Value, Vec<Arc<Vault>>) {
        notebooks_do_sync(&state_bg, &req_val, lang)
    })
    .await;

    match out {
        Ok((val, kick_list)) => {
            for v in kick_list {
                state.kick_sync(Some(v));
            }
            json_ok(&val)
        }
        Err(e) => json_err_str(e.to_string()),
    }
}

fn nb_result(state: &AppState, before: &str, extra: Option<Map<String, Value>>) -> Value {
    state.invalidate_merged_tree();
    let mut r = state.notebooks_view_json();
    let main_name = state
        .registry
        .main_vault()
        .map(|v| v.name())
        .unwrap_or_default();
    let mut ch = Map::new();
    ch.insert("从".to_string(), Value::String(before.to_string()));
    ch.insert(
        "到".to_string(),
        Value::String(state.registry.mode_str().to_string()),
    );
    ch.insert("主名".to_string(), Value::String(main_name));
    if let Some(ex) = extra {
        for (k, v) in ex {
            ch.insert(k, v);
        }
    }
    if let Some(obj) = r.as_object_mut() {
        obj.insert("变化".to_string(), Value::Object(ch));
    }
    r
}

fn notebooks_do_sync(
    state: &AppState,
    req_val: &Value,
    lang: Lang,
) -> (Value, Vec<Arc<Vault>>) {
    let Some(req) = req_val.as_object() else {
        return (bad_json(&t(lang, "配置得是一个对象")), Vec::new());
    };
    let act_raw = req.get("动作").and_then(Value::as_str).unwrap_or("");
    let act = nfc_str(act_raw).trim().to_string();
    let _nb_guard = state.nb_lock.lock().unwrap_or_else(|e| e.into_inner());
    let before = state.registry.mode_str().to_string();

    if act == "添加" {
        let paths: Vec<String> = match req.get("路径") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(arr)) => arr
                .iter()
                .take(20)
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        if paths.is_empty() {
            return (bad_json(&t(lang, "要一个文件夹的路径")), Vec::new());
        }

        // 先整体预校验批次内每条路径（含与现有笔记本及批次内互相嵌套冲突），避免部分添加
        let mut added_vaults: Vec<Arc<Vault>> = Vec::new();
        let mut rollback_vids: Vec<String> = Vec::new();
        for p in &paths {
            match state.registry.add(Path::new(p), None, lang) {
                Ok(v) => {
                    rollback_vids.push(v.vid.clone());
                    added_vaults.push(v);
                }
                Err(m) => {
                    // 回滚本批已登记项，保持“一条不合法整批不动”
                    for vid in rollback_vids.into_iter().rev() {
                        let _ = state.registry.remove(&vid, lang);
                    }
                    return (bad_json(&m), Vec::new());
                }
            }
        }

        for v in &added_vaults {
            v.mark_running(true);
        }
        state.sync_watcher();

        let mut extra = Map::new();
        extra.insert(
            "新增".to_string(),
            Value::Array(
                added_vaults
                    .iter()
                    .map(|v| Value::String(v.name()))
                    .collect(),
            ),
        );
        return (nb_result(state, &before, Some(extra)), added_vaults);
    }

    if !matches!(
        act.as_str(),
        "移除" | "改名" | "颜色" | "默认" | "重新定位"
    ) {
        return (bad_json(&t(lang, "不认识这个动作")), Vec::new());
    }

    let vid_raw = req.get("id").and_then(Value::as_str).unwrap_or("");
    let vid = nfc_str(vid_raw).trim().to_string();
    if state.registry.get_by_id(&vid).is_none() {
        return (bad_json(&t(lang, "没有这个笔记本")), Vec::new());
    }

    match act.as_str() {
        "移除" => match state.registry.remove(&vid, lang) {
            Ok(removed) => {
                state.forget_vault(&removed.vid);
                state.sync_watcher();
                let mut extra = Map::new();
                extra.insert("移除".to_string(), Value::String(removed.name()));
                (nb_result(state, &before, Some(extra)), Vec::new())
            }
            Err(m) => (bad_json(&m), Vec::new()),
        },
        "改名" => {
            let new_name = req.get("名字").and_then(Value::as_str).unwrap_or("");
            match state.registry.rename(&vid, new_name, lang) {
                Ok((old_name, clean_name)) => {
                    state.forget_map_cache(&vid);
                    state.invalidate_merged_tree();
                    let mut extra = Map::new();
                    extra.insert("旧名".to_string(), Value::String(old_name));
                    extra.insert("新名".to_string(), Value::String(clean_name));
                    (nb_result(state, &before, Some(extra)), Vec::new())
                }
                Err(m) => (bad_json(&m), Vec::new()),
            }
        }
        "颜色" => {
            let color = req.get("颜色").and_then(Value::as_str).unwrap_or("");
            match state.registry.set_color(&vid, color, lang) {
                Ok(()) => (nb_result(state, &before, None), Vec::new()),
                Err(m) => (bad_json(&m), Vec::new()),
            }
        }
        "默认" => match state.registry.set_default(&vid, lang) {
            Ok(()) => (nb_result(state, &before, None), Vec::new()),
            Err(m) => (bad_json(&m), Vec::new()),
        },
        "重新定位" => {
            let path_s = req.get("路径").and_then(Value::as_str).unwrap_or("");
            match state.registry.relocate(&vid, Path::new(path_s), lang) {
                Ok(v) => {
                    state.forget_vault(&v.vid);
                    v.mark_running(true);
                    state.sync_watcher();
                    let mut extra = Map::new();
                    extra.insert("重新定位".to_string(), Value::String(v.name()));
                    (nb_result(state, &before, Some(extra)), vec![v])
                }
                Err(m) => (bad_json(&m), Vec::new()),
            }
        }
        _ => (bad_json(&t(lang, "不认识这个动作")), Vec::new()),
    }
}

// ── 7. POST /__profile ───────────────────────────────────────────────

pub async fn post_profile(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let req_val = match read_post_json(&headers, &query, body, CAP_PROFILE, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let out = tokio::task::spawn_blocking(move || profile_write_sync(&state, &req_val, lang)).await;
    match out {
        Ok(val) => json_ok(&val),
        Err(e) => json_err_str(e.to_string()),
    }
}

fn validate_avatar(
    img: &Value,
    lang: Lang,
) -> Result<Option<(&'static str, Vec<u8>)>, Msg> {
    if img.is_null() {
        return Ok(None);
    }
    let Some(obj) = img.as_object() else {
        return Err(t(lang, "图片数据不对"));
    };
    let Some(raw64) = obj.get("数据").and_then(Value::as_str) else {
        return Err(t(lang, "图片数据不对"));
    };
    if raw64.trim().is_empty() {
        return Err(t(lang, "图片数据不对"));
    }
    let max_mb = (AVATAR_MAX / 1_000_000).to_string();
    if raw64.len() > AVATAR_MAX * 4 / 3 + 1024 {
        return Err(tf(lang, "头像别超过 {m} MB", &[("m", &max_mb)]));
    }
    let blob = STANDARD
        .decode(raw64)
        .map_err(|_| t(lang, "图片数据不对"))?;
    if blob.is_empty() {
        return Err(t(lang, "图片是空的"));
    }
    if blob.len() > AVATAR_MAX {
        return Err(tf(lang, "头像别超过 {m} MB", &[("m", &max_mb)]));
    }
    let ext = sniff_img(&blob).ok_or_else(|| t(lang, "只收 png / jpg / gif / webp"))?;
    Ok(Some((ext, blob)))
}

fn profile_write_sync(state: &AppState, req_val: &Value, lang: Lang) -> Value {
    let Some(req) = req_val.as_object() else {
        return bad_json(&t(lang, "配置得是一个对象"));
    };
    let _guard = state
        .profile_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut p = state.profile_read();

    if let Some(name_val) = req.get("名字") {
        let Some(name_str) = name_val.as_str() else {
            return bad_json(&tf(lang, "「{k}」类型不对", &[("k", "名字")]));
        };
        p.insert(
            "名字".to_string(),
            Value::String(crate::security::clean_name(
                name_str,
                crate::security::NAME_MAX,
            )),
        );
    }
    if let Some(greet_val) = req.get("问候") {
        p.insert(
            "问候".to_string(),
            Value::Bool(json_truthy(Some(greet_val))),
        );
    }

    let mut avatar_action: Option<Option<(&'static str, Vec<u8>)>> = None;
    if let Some(av_val) = req.get("头像") {
        match validate_avatar(av_val, lang) {
            Ok(got) => {
                p.insert(
                    "头像类型".to_string(),
                    match &got {
                        Some((ext, _)) => Value::String((*ext).to_string()),
                        None => Value::Null,
                    },
                );
                avatar_action = Some(got);
            }
            Err(m) => return bad_json(&m),
        }
    }

    p.insert("更新于".to_string(), Value::String(now_iso_str()));
    let json_bytes = serde_json::to_vec_pretty(&Value::Object(p)).unwrap_or_else(|_| b"{}".to_vec());
    if let Err(e) = atomic_write_file(&state.profile_path(), &json_bytes, 0o644) {
        let es = e.to_string();
        return bad_json(&tf(lang, "写失败：{e}", &[("e", &es)]));
    }

    if let Some(got) = avatar_action {
        match got {
            None => {
                let _ = fs::remove_file(state.avatar_path());
            }
            Some((_, blob)) => {
                if let Err(e) = atomic_write_file(&state.avatar_path(), &blob, 0o644) {
                    let es = e.to_string();
                    return bad_json(&tf(lang, "图片写不进去：{e}", &[("e", &es)]));
                }
            }
        }
    }

    state.profile_view_json()
}

// ── 8. POST /__state ─────────────────────────────────────────────────

pub async fn post_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let req_val = match read_post_json(&headers, &query, body, CAP_DEFAULT, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(req) = req_val.as_object() else {
        return json_bad(&t(lang, "配置得是一个对象"));
    };

    let mut st = Map::new();
    if let Some(view) = req.get("视图").and_then(Value::as_str) {
        st.insert(
            "视图".to_string(),
            Value::String(view.chars().take(20).collect()),
        );
    }
    if let Some(cur) = req.get("当前文件").and_then(Value::as_str) {
        st.insert(
            "当前文件".to_string(),
            Value::String(cur.chars().take(500).collect()),
        );
    }
    if let Some(flt) = req.get("筛选").and_then(Value::as_object) {
        let mut fm = Map::new();
        for (k, v) in flt.iter().take(12) {
            let ck: String = k.chars().take(20).collect();
            let cv = match v {
                Value::Bool(b) => Value::Bool(*b),
                Value::String(s) => Value::String(s.chars().take(80).collect()),
                other => Value::String(other.to_string().chars().take(80).collect()),
            };
            fm.insert(ck, cv);
        }
        st.insert("筛选".to_string(), Value::Object(fm));
    }
    if let Some(tabs) = req.get("打开标签").and_then(Value::as_array) {
        let list: Vec<Value> = tabs
            .iter()
            .take(20)
            .map(|x| {
                let s = match x {
                    Value::String(st) => st.clone(),
                    other => other.to_string(),
                };
                Value::String(s.chars().take(500).collect())
            })
            .collect();
        st.insert("打开标签".to_string(), Value::Array(list));
    }

    let mut guard = state
        .portal_state
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.state = st;
    guard.updated_at = now_unix_secs();

    json_ok(&json!({"ok": true}))
}

// ── 9. POST /__reveal 与 POST /__external ────────────────────────────

fn run_open_with_timeout(args: &[&str], timeout: Duration) -> Result<(), String> {
    let mut child = Command::new("open")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("timeout".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

pub async fn post_reveal(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let req_val = match read_post_json(&headers, &query, body, CAP_DEFAULT, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let raw = req_val
            .get("路径")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let root_vault = if raw.is_empty() {
            state.registry.main_vault()
        } else if state.registry.is_multi() {
            state.registry.get_by_name(raw.trim_end_matches('/'))
        } else {
            None
        };
        if let Some(v) = root_vault {
            let rr = v.real_root();
            if !rr.is_dir() {
                return Err(t(lang, "库根不在了"));
            }
            let rr_str = rr.to_string_lossy().into_owned();
            run_open_with_timeout(&[&rr_str], Duration::from_secs(10))
                .map_err(|e| tf(lang, "打不开访达：{e}", &[("e", &e)]))?;
            return Ok(json!({"ok": true, "路径": rr_str}));
        }
        let (v, rel) = state.registry.resolve_path(raw, lang)?;
        let full = view_full(&v, &rel, lang)?;
        let full_str = full.to_string_lossy().into_owned();
        run_open_with_timeout(&["-R", &full_str], Duration::from_secs(10))
            .map_err(|e| tf(lang, "打不开访达：{e}", &[("e", &e)]))?;
        Ok(json!({"ok": true, "路径": full_str}))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_err_str(e.to_string()),
    }
}

pub async fn post_external(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let req_val = match read_post_json(&headers, &query, body, CAP_DEFAULT, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let raw = req_val
            .get("路径")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let (v, rel) = state.registry.resolve_path(raw, lang)?;
        let full = view_full(&v, &rel, lang)?;
        let full_str = full.to_string_lossy().into_owned();
        run_open_with_timeout(&[&full_str], Duration::from_secs(10))
            .map_err(|e| tf(lang, "打不开：{e}", &[("e", &e)]))?;
        Ok(json!({"ok": true, "路径": full_str}))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_err_str(e.to_string()),
    }
}

// ── 10. POST /__extopen ──────────────────────────────────────────────

pub async fn post_extopen(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let req_val = match read_post_json(&headers, &query, body, CAP_DEFAULT, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let out = tokio::task::spawn_blocking(move || -> Result<Value, Msg> {
        let p = req_val
            .get("路径")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if p.is_empty() || p.contains('\0') || !Path::new(p).is_absolute() {
            return Err(t(lang, "要一个绝对路径"));
        }
        let full = realpath_lex(Path::new(p)).map_err(|_| t(lang, "要一个绝对路径"))?;
        if !full.to_string_lossy().to_ascii_lowercase().ends_with(".md") {
            return Err(t(lang, "只能打开 md"));
        }
        let meta = fs::metadata(&full).map_err(|_| t(lang, "这份文件不在了"))?;
        if !meta.is_file() {
            return Err(t(lang, "这份文件不在了"));
        }
        for v in state.registry.all() {
            let rr = v.real_root();
            if full == rr || is_strictly_within(&full, &rr) {
                return Err(t(lang, "这份在库里，按库内文档打开"));
            }
        }
        let size = meta.len();
        if size > EXT_MAX as u64 {
            let n_mb = (size / 1_048_576).to_string();
            let m_mb = (EXT_MAX / 1_048_576).to_string();
            return Err(tf(
                lang,
                "这份 {n} MB，上限 {m} MB",
                &[("n", &n_mb), ("m", &m_mb)],
            ));
        }
        let name = full
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ent = state
            .ext_docs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .register(full, name);
        Ok(json!({
            "ok": true,
            "id": ent.id,
            "名称": ent.name,
            "字节": size,
        }))
    })
    .await;

    match out {
        Ok(Ok(v)) => json_ok(&v),
        Ok(Err(m)) => json_bad(&m),
        Err(e) => json_err_str(e.to_string()),
    }
}

// ── 11. POST /__agent_setup ──────────────────────────────────────────

pub async fn post_agent_setup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Body,
) -> Response {
    let query = QueryParams::parse(uri.query());
    let lang = resolve_lang(&headers, &query);
    if let Err(resp) = require_token(&state, &headers, lang) {
        return resp;
    }
    let agent = extract_agent_header(&headers);
    let req_val = match read_post_json(&headers, &query, body, CAP_DEFAULT, lang).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let state_bg = Arc::clone(&state);
    let res = tokio::task::spawn_blocking(move || {
        agent_setup_do_sync(&state_bg, &req_val, &agent, lang)
    })
    .await;

    match res {
        Ok((val, should_sync)) => {
            if should_sync {
                state.kick_sync(None);
            }
            json_ok(&val)
        }
        Err(e) => json_err_str(e.to_string()),
    }
}

fn render_template(state: &AppState, name: &str, lang: Lang) -> Result<String, Msg> {
    let tpl_path = state.agent_dir().join(name);
    let raw = fs::read_to_string(&tpl_path).map_err(|_| {
        let p = tpl_path.to_string_lossy().into_owned();
        tf(lang, "缺一份模板：{p}", &[("p", &p)])
    })?;
    let bin_str = state.amnote_bin_path().to_string_lossy().into_owned();
    Ok(raw.replace("{{AMNOTE_BIN}}", &shell_quote(&bin_str)))
}

fn write_vault_root_text(v: &Vault, fname: &str, text: &str, lang: Lang) -> Result<(), Msg> {
    let target = v.real_root().join(fname);
    let pl = Place::open(&v.real_root(), &target, false).map_err(|e| {
        let es = e.to_string();
        tf(lang, "写不进去：{e}", &[("e", &es)])
    })?;
    pl.swap_in_with_mode(text.as_bytes(), 0o666, None, false, None, false)
        .map_err(|e| {
            let es = e.to_string();
            tf(lang, "写不进去：{e}", &[("e", &es)])
        })
}

fn agent_setup_do_sync(
    state: &AppState,
    req_val: &Value,
    agent: &str,
    lang: Lang,
) -> (Value, bool) {
    let Some(req) = req_val.as_object() else {
        return (bad_json(&t(lang, "配置得是一个对象")), false);
    };
    let act = req
        .get("动作")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !matches!(act, "cli" | "skill" | "agents_md" | "map_export") {
        return (bad_json(&t(lang, "不认识这个动作")), false);
    }
    let nb = req
        .get("nb")
        .or_else(|| req.get("笔记本"))
        .and_then(Value::as_str);
    let v = match state.registry.resolve_nb_arg(nb, lang) {
        Ok(v) => v,
        Err(m) => return (bad_json(&m), false),
    };
    let agent_opt = if agent.is_empty() { None } else { Some(agent) };

    let mut need_sync = false;
    let msg: Result<Msg, Value> = match act {
        "cli" => (|| {
            let bin = state.amnote_bin_path();
            if !bin.is_file() {
                let p = bin.to_string_lossy().into_owned();
                return Err(bad_json(&tf(lang, "缺一份模板：{p}", &[("p", &p)])));
            }
            let link = state.cli_link_path();
            if let Some(parent) = link.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    let es = e.to_string();
                    return Err(bad_json(&tf(lang, "写不进去：{e}", &[("e", &es)])));
                }
            }
            if let Ok(meta) = fs::symlink_metadata(&link) {
                if !meta.file_type().is_symlink() {
                    return Err(bad_json(&t(lang, "那个位置已经有一份文件了，先挪开")));
                }
                if let Err(e) = fs::remove_file(&link) {
                    let es = e.to_string();
                    return Err(bad_json(&tf(lang, "写不进去：{e}", &[("e", &es)])));
                }
            }
            if let Err(e) = std::os::unix::fs::symlink(&bin, &link) {
                let es = e.to_string();
                return Err(bad_json(&tf(lang, "写不进去：{e}", &[("e", &es)])));
            }
            let p = link.to_string_lossy().into_owned();
            Ok(tf(lang, "命令行工具装好了：{p}", &[("p", &p)]))
        })(),
        "skill" => (|| {
            let text = render_template(state, "SKILL.md", lang).map_err(|m| bad_json(&m))?;
            let dest = state.skill_file_path();
            let lock_key = realpath_lex(&dest).unwrap_or_else(|_| dest.clone());
            let _guard = state.locks.lock_one(&lock_key);
            if fs::symlink_metadata(&dest).is_ok() {
                let existing = fs::read_to_string(&dest).map_err(|e| {
                    let es = e.to_string();
                    bad_json(&tf(lang, "读不了：{e}", &[("e", &es)]))
                })?;
                let head: String = existing
                    .lines()
                    .take(SKILL_MARK_LINES)
                    .collect::<Vec<_>>()
                    .join("\n");
                if !head.contains(SKILL_MARK) {
                    return Err(bad_json(&t(lang, "那个位置已经有一份文件了，先挪开")));
                }
            }
            if let Err(e) = atomic_write_file(&dest, text.as_bytes(), 0o666) {
                let es = e.to_string();
                return Err(bad_json(&tf(lang, "写不进去：{e}", &[("e", &es)])));
            }
            let p = dest.to_string_lossy().into_owned();
            Ok(tf(lang, "Skill 装好了：{p}", &[("p", &p)]))
        })(),
        "agents_md" => (|| {
            let text = render_template(state, AGENTS_FILE, lang).map_err(|m| bad_json(&m))?;
            let dest = v.root().join(AGENTS_FILE);
            let lock_key = realpath_lex(&dest).unwrap_or_else(|_| dest.clone());
            let _guard = state.locks.lock_one(&lock_key);
            if fs::symlink_metadata(&dest).is_ok() {
                return Err(bad_json(&t(lang, "那个位置已经有一份文件了，先挪开")));
            }
            v.note_portal_write(AGENTS_FILE, agent_opt);
            write_vault_root_text(&v, AGENTS_FILE, &text, lang).map_err(|m| bad_json(&m))?;
            need_sync = true;
            let p = dest.to_string_lossy().into_owned();
            Ok(tf(lang, "AGENTS.md 写好了：{p}", &[("p", &p)]))
        })(),
        "map_export" => (|| {
            let d = state.map_payload(&v, "", MAP_MAX, 0, MAP_BUDGET, lang)?;
            let dest = v.root().join(MAP_FILE);
            let lock_key = realpath_lex(&dest).unwrap_or_else(|_| dest.clone());
            let _guard = state.locks.lock_one(&lock_key);
            v.note_portal_write(MAP_FILE, agent_opt);
            let content = format!("{MAP_NOTE}\n{}", d.map);
            write_vault_root_text(&v, MAP_FILE, &content, lang).map_err(|m| bad_json(&m))?;
            need_sync = true;
            let n_str = d.doc_count.to_string();
            let p = dest.to_string_lossy().into_owned();
            Ok(tf(
                lang,
                "库地图导出好了，{n} 篇：{p}",
                &[("n", &n_str), ("p", &p)],
            ))
        })(),
        _ => Err(bad_json(&t(lang, "不认识这个动作"))),
    };

    match msg {
        Ok(m) => {
            let mut payload = state.agent_setup_view_json(Some(&v));
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("结果".to_string(), Value::String(m.text));
            }
            (payload, need_sync)
        }
        Err(err_val) => (err_val, false),
    }
}
