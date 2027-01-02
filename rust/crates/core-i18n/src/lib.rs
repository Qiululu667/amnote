//! AM·Note 服务端消息的三语词典（zh-Hans / zh-HK / en）。
//!
//! 与 Python 版 `src/portal_i18n.py` 100% 对齐：
//! - 键为简体中文格式串本身，占位符（`{e}` `{n}` `{m}` `{k}` `{p}` `{now}` `{pr}` 等）原样留在键里。
//! - 简体中文（`zh-Hans`）是源语言，不建独立译表，查不到时回落到键本身。
//! - 仅翻译对外展示的文案值；JSON 字段名（`错误`/`代码`等）、`config.json` 配置键保持简体中文。
//! - `config.json` 校验意见里的 `「配置键」` 原样保留简体中文，英文与繁体中文（香港）在后面通过 `{g}` 补括号说明。
//! - 每条可分支处理的错误消息挂一个稳定 ASCII 短码（`CODES`），由 `bad_json` 写入 `"代码"` 字段。

use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// 当前 crate 版本号。
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// 服务端支持的消息语言枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Lang {
    /// 简体中文（源语言、默认语言）。
    #[default]
    #[serde(rename = "zh-Hans")]
    ZhHans,
    /// 繁體中文（香港）。
    #[serde(rename = "zh-HK")]
    ZhHk,
    /// English.
    #[serde(rename = "en")]
    En,
}

/// 全部支持的语言列表，顺序与 `portal_i18n.LANGS` 一致。
pub const LANGS: [Lang; 3] = [Lang::ZhHans, Lang::ZhHk, Lang::En];

/// 全部支持的语言代号字符串。
pub const LANG_CODES: [&str; 3] = ["zh-Hans", "zh-HK", "en"];

/// 默认语言。
pub const DEFAULT_LANG: Lang = Lang::ZhHans;

impl Lang {
    /// 解析语言代号；`None` 或不认识的代号一律回落 `Lang::ZhHans`。
    pub fn parse(code: Option<&str>) -> Lang {
        match code {
            Some("zh-Hans") => Lang::ZhHans,
            Some("zh-HK") => Lang::ZhHk,
            Some("en") => Lang::En,
            _ => Lang::ZhHans,
        }
    }

    /// 返回标准语言代号字符串（`"zh-Hans"` / `"zh-HK"` / `"en"`）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Lang::ZhHans => "zh-Hans",
            Lang::ZhHk => "zh-HK",
            Lang::En => "en",
        }
    }
}

impl fmt::Display for Lang {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一句展示给用户的服务端消息，附加可选的稳定 ASCII 错误短码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub text: String,
    pub code: Option<&'static str>,
}

impl Msg {
    /// 构造一条消息。
    pub fn new(text: impl Into<String>, code: Option<&'static str>) -> Self {
        Self {
            text: text.into(),
            code,
        }
    }

    /// 返回消息正文切片。
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// 转为与服务端 `_bad(msg)` 完全一致的 JSON 对象。
    pub fn to_bad_json(&self) -> Value {
        bad_json(self)
    }
}

impl fmt::Display for Msg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl AsRef<str> for Msg {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

// ── 稳定短码（92 条） ─────────────────────────────────────────────
//
//   exists       这个名字已经被占了
//   gone         要找的东西不在了
//   too_big      超过大小上限
//   conflict     打开编辑之后被别处改过，要用户拍板
//   bad_path     路径不合法 / 越界 / 这个位置不给动
//   bad_type     类型、格式、参数不对
//   io           读写失败
//   no_notebook  路径第一段不是任何笔记本名字 / 没有该 id
//   offline      笔记本文件夹当前不可见
//   nested       笔记本路径嵌套或重复登记
//   last         最后一个笔记本不允许移除
//   bad_name     笔记本名称不合法或重名
//   outside      绝对路径不在任何笔记本内
//   not_dir      需要有效文件夹路径

pub const CODES: &[(&str, &str)] = &[
    ("同名文件已经有了", "exists"),
    // 笔记本（5.7）
    ("还没有添加任何笔记本", "no_notebook"),
    ("路径要从笔记本的名字开始，比如「{n}/…」", "no_notebook"),
    ("没有这个笔记本", "no_notebook"),
    ("没有叫「{n}」这个名字的笔记本", "no_notebook"),
    ("这份不在任何一个笔记本里", "outside"),
    ("笔记本「{n}」现在找不到，它的文件夹可能被挪走了", "offline"),
    ("这个文件夹已经是笔记本「{n}」了", "nested"),
    ("这个文件夹已经在「{n}」里面了", "nested"),
    ("「{n}」就在这个文件夹里面", "nested"),
    ("至少要留一个笔记本", "last"),
    ("笔记本得有个名字", "bad_name"),
    ("名字里不能有斜杠", "bad_name"),
    ("名字不能用「.」或「_」开头", "bad_name"),
    ("名字最多 {n} 个字", "bad_name"),
    ("已经有一个笔记本叫「{n}」了", "bad_name"),
    ("要一个文件夹的路径", "not_dir"),
    ("找不到这个文件夹：{p}", "not_dir"),
    ("这是 AM·Note 自己的文件夹，不能当笔记本", "not_dir"),
    ("不认识这个颜色", "bad_type"),
    ("同名文件刚被建走了，换个标题", "exists"),
    ("原来那个位置又有文件了，先挪开", "exists"),
    ("那个位置已经有一份文件了，先挪开", "exists"),
    ("文件不在了", "gone"),
    ("这份文件不在了", "gone"),
    ("库根不在了", "gone"),
    ("这份撤不回来了，去废纸篓里找", "gone"),
    ("废纸篓里已经没有这份了", "gone"),
    ("原来那个目录不在了", "gone"),
    ("这个文件夹还不存在，先在访达里建好", "gone"),
    ("这份没登记过，重新拖一次", "gone"),
    ("这张图不在了", "gone"),
    ("没有这份留档", "gone"),
    ("本机没有新细明体", "gone"),
    ("还没设过头像", "gone"),
    ("找不到这个小节", "gone"),
    ("行号超出这份的范围", "gone"),
    ("缺一份模板：{p}", "gone"),
    ("新建时正文别超过 1 MB", "too_big"),
    ("这份太大了（超过 8 MB），别在门户里改", "too_big"),
    ("这张超过 {m} MB 了", "too_big"),
    ("这张 {n} MB，上限 {m} MB", "too_big"),
    ("这份 {n} MB，上限 {m} MB", "too_big"),
    ("这张图太大了", "too_big"),
    ("头像别超过 {m} MB", "too_big"),
    ("请求体为空或过大", "too_big"),
    ("你打开编辑之后，这份在别处被改过（{now}）。继续保存会盖掉那次改动。", "conflict"),
    ("路径不合法", "bad_path"),
    ("路径越出库根", "bad_path"),
    ("这个位置不给写", "bad_path"),
    ("这个位置不给删", "bad_path"),
    ("要一个绝对路径", "bad_path"),
    ("这张图不在文档旁边", "bad_path"),
    ("只能改文件名", "bad_path"),
    ("这份在库里，按库内文档打开", "bad_path"),
    ("这个格式门户不认", "bad_type"),
    ("这个接口只支持勾选", "bad_type"),
    ("只有 md 能在门户里读源码", "bad_type"),
    ("只有 md 能在门户里改", "bad_type"),
    ("只能新建 md", "bad_type"),
    ("只能打开 md", "bad_type"),
    ("只有笔记和网页能删", "bad_type"),
    ("只认图片", "bad_type"),
    ("只收 png / jpg / gif / webp", "bad_type"),
    ("只收 http / https 图片地址", "bad_type"),
    ("这个地址不是图片", "bad_type"),
    ("这个文件不是图片", "bad_type"),
    ("图片数据不对", "bad_type"),
    ("图片是空的", "bad_type"),
    ("正文不能是空的", "bad_type"),
    ("正文得是文本", "bad_type"),
    ("配置得是一个对象", "bad_type"),
    ("「{k}」类型不对", "bad_type"),
    ("端口范围要填两个 1-65535 的整数，前小后大", "bad_type"),
    ("请求不是合法 JSON：{e}", "bad_type"),
    ("行号要写成 A-B，都从 1 数起", "bad_type"),
    ("since 要写成天数（7）或日期（2026-09-01）", "bad_type"),
    ("不认识这个动作", "bad_type"),
    ("读不了：{e}", "io"),
    ("读不了原文：{e}", "io"),
    ("读不了这张图：{e}", "io"),
    ("拉不下来这张图", "io"),
    ("写不进去：{e}", "io"),
    ("写失败：{e}", "io"),
    ("图片写不进去：{e}", "io"),
    ("改名失败：{e}", "io"),
    ("打不开访达：{e}", "io"),
    ("打不开：{e}", "io"),
    ("打不开废纸篓：{e}", "io"),
    ("挪不进废纸篓：{e}", "io"),
    ("挪不回去：{e}", "io"),
    ("fulltext.db 读不了：{e}（跑一次重扫）", "io"),
];

// ── config.json 配置键的括号说明（7 条 × 2 语） ───────────────────

pub const GLOSS_EN: &[(&str, &str)] = &[
    ("跳过目录关键词", "skip folders containing"),
    ("噪声目录", "ignored folders"),
    ("噪声文件", "ignored files"),
    ("通用标题", "generic titles"),
    ("板块名", "section names"),
    ("端口范围", "port range"),
    ("随手记目录", "Quick Notes folder"),
];

pub const GLOSS_ZH_HK: &[(&str, &str)] = &[
    ("跳过目录关键词", "略過的資料夾關鍵字"),
    ("噪声目录", "忽略的資料夾"),
    ("噪声文件", "忽略的檔案"),
    ("通用标题", "通用標題"),
    ("板块名", "板塊名稱"),
    ("端口范围", "連接埠範圍"),
    ("随手记目录", "隨手記資料夾"),
];

// ── 译文表：English（107 条） ─────────────────────────────────────

pub const TRANS_EN: &[(&str, &str)] = &[
    // 门禁
    ("Host 不对", "Wrong Host header"),
    ("跨站请求不收", "Cross-site requests aren't accepted"),
    (
        "口令不对。退出 AM·Note 再打开一次。",
        "Wrong token. Quit AM·Note and open it again.",
    ),
    ("重扫要用 POST", "Rescan needs a POST request"),
    ("请求体为空或过大", "The request body is empty or too large"),
    ("请求不是合法 JSON：{e}", "The request isn't valid JSON: {e}"),
    // 路径与格式
    ("路径不合法", "That path isn't valid"),
    ("路径越出库根", "That path is outside the vault"),
    ("文件不在了", "That file is gone"),
    ("这个格式门户不认", "AM·Note doesn't handle this file type"),
    ("库根不在了", "The vault folder is gone"),
    ("这个位置不给写", "This location isn't writable"),
    ("这个位置不给删", "Files here can't be deleted"),
    ("只有 md 能在门户里读源码", "Only Markdown files can be read as source"),
    ("只有 md 能在门户里改", "Only Markdown files can be edited here"),
    ("只能新建 md", "New files have to be Markdown"),
    ("只有笔记和网页能删", "Only notes and web pages can be deleted"),
    // 访达 ／ 系统默认程序
    ("打不开访达：{e}", "Couldn't open Finder: {e}"),
    ("打不开：{e}", "Couldn't open it: {e}"),
    // 读
    ("读不了：{e}", "Couldn't read it: {e}"),
    ("读不了原文：{e}", "Couldn't read the original: {e}"),
    (
        "fulltext.db 读不了：{e}（跑一次重扫）",
        "Couldn't read fulltext.db: {e} (try a rescan)",
    ),
    ("没有这份留档", "No such archived version"),
    // 新建
    ("正文不能是空的", "The body can't be empty"),
    ("新建时正文别超过 1 MB", "A new note's body can't be larger than 1 MB"),
    (
        "这个文件夹还不存在，先在访达里建好",
        "That folder doesn't exist yet — create it in Finder first",
    ),
    ("同名文件已经有了", "A file with that name already exists"),
    (
        "同名文件刚被建走了，换个标题",
        "A file with that name was just created — pick another title",
    ),
    ("写不进去：{e}", "Couldn't write it: {e}"),
    // 贴图
    ("这张超过 {m} MB 了", "That image is larger than {m} MB"),
    ("图片数据不对", "The image data isn't valid"),
    ("图片是空的", "The image is empty"),
    ("这张 {n} MB，上限 {m} MB", "That image is {n} MB; the limit is {m} MB"),
    ("只收 png / jpg / gif / webp", "Only PNG, JPEG, GIF and WebP are accepted"),
    ("只收 http / https 图片地址", "Image addresses have to be http or https"),
    ("这个地址不是图片", "That address isn't an image"),
    ("这个文件不是图片", "That file isn't an image"),
    ("拉不下来这张图", "Couldn't download that image"),
    ("读不了这张图：{e}", "Couldn't read that image: {e}"),
    ("图片写不进去：{e}", "Couldn't save the image: {e}"),
    // 保存与改名
    ("只能改文件名", "Only the file name can be changed"),
    ("改名失败：{e}", "Couldn't rename it: {e}"),
    ("正文得是文本", "The body has to be text"),
    (
        "这份太大了（超过 8 MB），别在门户里改",
        "This note is larger than 8 MB — too big to edit here",
    ),
    ("没有改动", "No changes"),
    (
        "你打开编辑之后，这份在别处被改过（{now}）。继续保存会盖掉那次改动。",
        "This note was changed elsewhere ({now}) after you started editing. Saving now will overwrite that change.",
    ),
    ("写失败：{e}", "Save failed: {e}"),
    ("已保存", "Saved"),
    // 废纸篓
    ("打不开废纸篓：{e}", "Couldn't open the Trash: {e}"),
    ("挪不进废纸篓：{e}", "Couldn't move it to the Trash: {e}"),
    (
        "这份撤不回来了，去废纸篓里找",
        "This can't be undone any more — look in the Trash",
    ),
    ("废纸篓里已经没有这份了", "It isn't in the Trash any more"),
    (
        "原来那个位置又有文件了，先挪开",
        "Something else is in its old spot — move that first",
    ),
    ("原来那个目录不在了", "Its original folder is gone"),
    ("挪不回去：{e}", "Couldn't move it back: {e}"),
    // 设置
    ("配置得是一个对象", "Settings have to be an object"),
    ("「{k}」类型不对", "「{k}」{g} has the wrong type"),
    (
        "端口范围要填两个 1-65535 的整数，前小后大",
        "Port range needs two integers from 1 to 65535, smaller one first",
    ),
    // config.json 的校验意见
    (
        "config.json 读不了，整份用默认值：{e}",
        "Couldn't read config.json; using all the defaults: {e}",
    ),
    (
        "config.json 不是一个对象，整份用默认值",
        "config.json isn't an object; using all the defaults.",
    ),
    (
        "config.json 的「{k}」类型不对，这一项用默认值",
        "「{k}」{g} in config.json has the wrong type; using the default.",
    ),
    (
        "config.json 的「{k}」是空的，这一项用默认值",
        "「{k}」{g} in config.json is empty; using the default.",
    ),
    (
        "config.json 的「端口范围」不合法（{pr}），用默认值",
        "「端口范围」 (port range) in config.json isn't valid ({pr}); using the default.",
    ),
    // 库外文档
    ("要一个绝对路径", "An absolute path is required"),
    ("只能打开 md", "Only Markdown files can be opened"),
    ("这份文件不在了", "That file is gone"),
    (
        "这份在库里，按库内文档打开",
        "This one is in the vault — open it as a vault note",
    ),
    ("这份 {n} MB，上限 {m} MB", "That file is {n} MB; the limit is {m} MB"),
    (
        "这份没登记过，重新拖一次",
        "This one isn't registered any more — drag it in again",
    ),
    ("这张图不在文档旁边", "That image isn't next to the document"),
    ("只认图片", "Images only"),
    ("这张图不在了", "That image is gone"),
    ("这张图太大了", "That image is too large"),
    // 字体
    ("本机没有新细明体", "PMingLiU isn't available on this Mac"),
    // 个人资料（5.6）
    ("还没设过头像", "No avatar has been set"),
    ("头像别超过 {m} MB", "An avatar can't be larger than {m} MB"),
    // 取一段正文 ／ 大纲（5.6）
    ("找不到这个小节", "No section by that name"),
    (
        "行号要写成 A-B，都从 1 数起",
        "Line range has to look like A-B, counting from 1",
    ),
    ("行号超出这份的范围", "That line range is past the end of this file"),
    (
        "since 要写成天数（7）或日期（2026-09-01）",
        "since has to be a number of days (7) or a date (2026-09-01)",
    ),
    // 笔记本（5.7）
    ("还没有添加任何笔记本", "No notebook has been added yet"),
    (
        "路径要从笔记本的名字开始，比如「{n}/…」",
        "Paths have to start with a notebook name, like 「{n}/…」",
    ),
    ("没有这个笔记本", "No such notebook"),
    ("没有叫「{n}」这个名字的笔记本", "There's no notebook called 「{n}」"),
    ("这份不在任何一个笔记本里", "That file isn't inside any notebook"),
    (
        "笔记本「{n}」现在找不到，它的文件夹可能被挪走了",
        "Notebook 「{n}」 can't be found — its folder may have been moved",
    ),
    (
        "这个文件夹已经是笔记本「{n}」了",
        "That folder is already the notebook 「{n}」",
    ),
    ("这个文件夹已经在「{n}」里面了", "That folder is already inside 「{n}」"),
    ("「{n}」就在这个文件夹里面", "「{n}」 is inside that folder"),
    ("至少要留一个笔记本", "At least one notebook has to stay"),
    ("笔记本得有个名字", "A notebook needs a name"),
    ("名字里不能有斜杠", "A name can't contain slashes"),
    ("名字不能用「.」或「_」开头", "A name can't start with 「.」 or 「_」"),
    ("名字最多 {n} 个字", "A name can be at most {n} characters"),
    ("已经有一个笔记本叫「{n}」了", "There's already a notebook called 「{n}」"),
    ("要一个文件夹的路径", "A folder path is required"),
    ("找不到这个文件夹：{p}", "That folder doesn't exist: {p}"),
    (
        "这是 AM·Note 自己的文件夹，不能当笔记本",
        "That's AM·Note's own folder — it can't be a notebook",
    ),
    ("不认识这个颜色", "That isn't one of the notebook colors"),
    // 接入向导（5.6）
    ("不认识这个动作", "That isn't something AM·Note can set up"),
    ("缺一份模板：{p}", "A template file is missing: {p}"),
    (
        "那个位置已经有一份文件了，先挪开",
        "There's already a file there — move it aside first",
    ),
    ("命令行工具装好了：{p}", "The command line tool is set up: {p}"),
    ("Skill 装好了：{p}", "The skill is installed: {p}"),
    ("AGENTS.md 写好了：{p}", "AGENTS.md is written: {p}"),
    ("库地图导出好了，{n} 篇：{p}", "The vault map is exported, {n} notes: {p}"),
    ("这个接口只支持勾选", "This endpoint only supports checkbox changes"),
];

// ── 译文表：繁體中文（香港）（107 条） ────────────────────────────

pub const TRANS_ZH_HK: &[(&str, &str)] = &[
    // 門禁
    ("Host 不对", "Host 不對"),
    ("跨站请求不收", "不接受跨站請求"),
    (
        "口令不对。退出 AM·Note 再打开一次。",
        "口令不對。結束 AM·Note 再打開一次。",
    ),
    ("重扫要用 POST", "重掃要用 POST 請求"),
    ("请求体为空或过大", "請求內容是空的，或者太大"),
    ("请求不是合法 JSON：{e}", "請求不是有效的 JSON：{e}"),
    // 路徑與格式
    ("路径不合法", "路徑不合法"),
    ("路径越出库根", "路徑超出筆記庫範圍"),
    ("文件不在了", "檔案不在了"),
    ("这个格式门户不认", "AM·Note 不支援這種檔案格式"),
    ("库根不在了", "筆記庫資料夾不在了"),
    ("这个位置不给写", "這個位置不能寫入"),
    ("这个位置不给删", "這個位置的檔案不能刪除"),
    ("只有 md 能在门户里读源码", "只有 Markdown 檔案能看原始碼"),
    ("只有 md 能在门户里改", "只有 Markdown 檔案能在這裡編輯"),
    ("只能新建 md", "只能新增 Markdown 檔案"),
    ("只有笔记和网页能删", "只有筆記和網頁能刪除"),
    // Finder ／ 預設程式
    ("打不开访达：{e}", "打不開 Finder：{e}"),
    ("打不开：{e}", "打不開：{e}"),
    // 讀
    ("读不了：{e}", "讀不到：{e}"),
    ("读不了原文：{e}", "讀不到原文：{e}"),
    (
        "fulltext.db 读不了：{e}（跑一次重扫）",
        "讀不到 fulltext.db：{e}（重掃一次試試）",
    ),
    ("没有这份留档", "沒有這一份存檔"),
    // 新增
    ("正文不能是空的", "內容不能是空白"),
    ("新建时正文别超过 1 MB", "新增筆記的內容不能超過 1 MB"),
    (
        "这个文件夹还不存在，先在访达里建好",
        "這個資料夾還未存在，請先在 Finder 裡建立",
    ),
    ("同名文件已经有了", "已經有同名的檔案"),
    ("同名文件刚被建走了，换个标题", "剛剛有人建了同名檔案，換一個標題"),
    ("写不进去：{e}", "寫不進去：{e}"),
    // 貼圖
    ("这张超过 {m} MB 了", "這張圖超過 {m} MB"),
    ("图片数据不对", "圖片資料不正確"),
    ("图片是空的", "圖片是空的"),
    ("这张 {n} MB，上限 {m} MB", "這張圖 {n} MB，上限 {m} MB"),
    ("只收 png / jpg / gif / webp", "只接受 PNG、JPEG、GIF、WebP"),
    ("只收 http / https 图片地址", "圖片網址只接受 http 或 https"),
    ("这个地址不是图片", "這個網址不是圖片"),
    ("这个文件不是图片", "這個檔案不是圖片"),
    ("拉不下来这张图", "拉不下來這張圖"),
    ("读不了这张图：{e}", "讀不到這張圖：{e}"),
    ("图片写不进去：{e}", "圖片寫不進去：{e}"),
    // 儲存與更名
    ("只能改文件名", "只能更改檔案名稱"),
    ("改名失败：{e}", "更改名稱失敗：{e}"),
    ("正文得是文本", "內容必須是文字"),
    (
        "这份太大了（超过 8 MB），别在门户里改",
        "這份超過 8 MB，太大了，不適合在這裡編輯",
    ),
    ("没有改动", "沒有改動"),
    (
        "你打开编辑之后，这份在别处被改过（{now}）。继续保存会盖掉那次改动。",
        "你開始編輯之後，這份在別處被改過（{now}）。繼續儲存會覆蓋那次改動。",
    ),
    ("写失败：{e}", "儲存失敗：{e}"),
    ("已保存", "已儲存"),
    // 垃圾桶
    ("打不开废纸篓：{e}", "打不開垃圾桶：{e}"),
    ("挪不进废纸篓：{e}", "移不進垃圾桶：{e}"),
    ("这份撤不回来了，去废纸篓里找", "這份已經復原不了，到垃圾桶裡找"),
    ("废纸篓里已经没有这份了", "垃圾桶裡已經沒有這一份"),
    ("原来那个位置又有文件了，先挪开", "原本的位置又有檔案了，先移開"),
    ("原来那个目录不在了", "原本的資料夾不在了"),
    ("挪不回去：{e}", "移不回去：{e}"),
    // 設定
    ("配置得是一个对象", "設定必須是一個物件"),
    ("「{k}」类型不对", "「{k}」{g}類型不對"),
    (
        "端口范围要填两个 1-65535 的整数，前小后大",
        "連接埠範圍要填兩個 1 至 65535 的整數，小的在前",
    ),
    // config.json 的檢查意見
    (
        "config.json 读不了，整份用默认值：{e}",
        "讀不到 config.json，整份用預設值：{e}",
    ),
    (
        "config.json 不是一个对象，整份用默认值",
        "config.json 不是一個物件，整份用預設值。",
    ),
    (
        "config.json 的「{k}」类型不对，这一项用默认值",
        "config.json 的「{k}」{g}類型不對，這一項用預設值。",
    ),
    (
        "config.json 的「{k}」是空的，这一项用默认值",
        "config.json 的「{k}」{g}是空的，這一項用預設值。",
    ),
    (
        "config.json 的「端口范围」不合法（{pr}），用默认值",
        "config.json 的「端口范围」（連接埠範圍）不合法（{pr}），用預設值。",
    ),
    // 庫外文件
    ("要一个绝对路径", "需要一個絕對路徑"),
    ("只能打开 md", "只能打開 Markdown 檔案"),
    ("这份文件不在了", "這份檔案不在了"),
    ("这份在库里，按库内文档打开", "這份在筆記庫裡，用庫內筆記的方式打開"),
    ("这份 {n} MB，上限 {m} MB", "這份 {n} MB，上限 {m} MB"),
    ("这份没登记过，重新拖一次", "這份未登記過，再拖一次"),
    ("这张图不在文档旁边", "這張圖不在文件旁邊"),
    ("只认图片", "只接受圖片"),
    ("这张图不在了", "這張圖不在了"),
    ("这张图太大了", "這張圖太大了"),
    // 字體
    ("本机没有新细明体", "這部 Mac 上沒有新細明體"),
    // 個人資料（5.6）
    ("还没设过头像", "還未設定過大頭貼"),
    ("头像别超过 {m} MB", "大頭貼不能超過 {m} MB"),
    // 取一段正文 ／ 大綱（5.6）
    ("找不到这个小节", "找不到這個小節"),
    ("行号要写成 A-B，都从 1 数起", "行號要寫成 A-B，都由 1 開始數"),
    ("行号超出这份的范围", "行號超出這份的範圍"),
    (
        "since 要写成天数（7）或日期（2026-09-01）",
        "since 要寫成日數（7）或日期（2026-09-01）",
    ),
    // 筆記本（5.7）
    ("还没有添加任何笔记本", "還未加入任何筆記本"),
    (
        "路径要从笔记本的名字开始，比如「{n}/…」",
        "路徑要由筆記本的名稱開始，例如「{n}/…」",
    ),
    ("没有这个笔记本", "沒有這個筆記本"),
    ("没有叫「{n}」这个名字的笔记本", "沒有筆記本叫「{n}」"),
    ("这份不在任何一个笔记本里", "這一份不在任何一個筆記本裡面"),
    (
        "笔记本「{n}」现在找不到，它的文件夹可能被挪走了",
        "找不到筆記本「{n}」，它的資料夾可能被移走了",
    ),
    ("这个文件夹已经是笔记本「{n}」了", "這個資料夾已經是筆記本「{n}」"),
    ("这个文件夹已经在「{n}」里面了", "這個資料夾已經在「{n}」裡面"),
    ("「{n}」就在这个文件夹里面", "「{n}」就在這個資料夾裡面"),
    ("至少要留一个笔记本", "最少要留一個筆記本"),
    ("笔记本得有个名字", "筆記本要有名稱"),
    ("名字里不能有斜杠", "名稱裡不能有斜線"),
    ("名字不能用「.」或「_」开头", "名稱不能用「.」或「_」開頭"),
    ("名字最多 {n} 个字", "名稱最多 {n} 個字"),
    ("已经有一个笔记本叫「{n}」了", "已經有一個筆記本叫「{n}」"),
    ("要一个文件夹的路径", "需要一個資料夾的路徑"),
    ("找不到这个文件夹：{p}", "找不到這個資料夾：{p}"),
    (
        "这是 AM·Note 自己的文件夹，不能当笔记本",
        "這是 AM·Note 自己的資料夾，不能當筆記本",
    ),
    ("不认识这个颜色", "AM·Note 不認得這個顏色"),
    // 接入嚮導（5.6）
    ("不认识这个动作", "AM·Note 不認得這個動作"),
    ("缺一份模板：{p}", "缺少一份範本：{p}"),
    ("那个位置已经有一份文件了，先挪开", "那個位置已經有一份檔案，先移開"),
    ("命令行工具装好了：{p}", "命令列工具裝好了：{p}"),
    ("Skill 装好了：{p}", "Skill 裝好了：{p}"),
    ("AGENTS.md 写好了：{p}", "AGENTS.md 寫好了：{p}"),
    ("库地图导出好了，{n} 篇：{p}", "筆記庫地圖匯出好了，{n} 篇：{p}"),
    ("这个接口只支持勾选", "這個介面只支援勾選"),
];

// ── 内部 O(1) 查询缓存 ────────────────────────────────────────────

fn build_map(pairs: &'static [(&'static str, &'static str)]) -> HashMap<&'static str, &'static str> {
    let mut map = HashMap::with_capacity(pairs.len());
    for &(k, v) in pairs {
        map.insert(k, v);
    }
    map
}

fn codes_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| build_map(CODES))
}

fn gloss_en_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| build_map(GLOSS_EN))
}

fn gloss_zh_hk_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| build_map(GLOSS_ZH_HK))
}

fn trans_en_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| build_map(TRANS_EN))
}

fn trans_zh_hk_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| build_map(TRANS_ZH_HK))
}

/// 查询一条简体源串对应的稳定 ASCII 短码。
pub fn code_of(key: &str) -> Option<&'static str> {
    codes_map().get(key).copied()
}

/// 查询一条简体源串在指定语言下的原始译文模板（不含占位符展开）。
/// 简体中文（源语言）或查不到时返回 `None`。
pub fn lookup(lang: Lang, key: &str) -> Option<&'static str> {
    match lang {
        Lang::ZhHans => None,
        Lang::En => trans_en_map().get(key).copied(),
        Lang::ZhHk => trans_zh_hk_map().get(key).copied(),
    }
}

/// 配置键后面的括号说明；简体中文或查不到的键返回空串。
///
/// - `Lang::En`: `" (port range)"`
/// - `Lang::ZhHk`: `"（連接埠範圍）"`
/// - `Lang::ZhHans`: `""`
pub fn gloss(lang: Lang, key: &str) -> String {
    match lang {
        Lang::ZhHans => String::new(),
        Lang::En => match gloss_en_map().get(key) {
            Some(word) => format!(" ({word})"),
            None => String::new(),
        },
        Lang::ZhHk => match gloss_zh_hk_map().get(key) {
            Some(word) => format!("（{word}）"),
            None => String::new(),
        },
    }
}

/// 翻译无占位符消息；查不到译文时回落到 `key` 本身，并附带 `CODES` 短码（如有）。
pub fn t(lang: Lang, key: &str) -> Msg {
    let text = lookup(lang, key).unwrap_or(key).to_owned();
    Msg {
        text,
        code: code_of(key),
    }
}

/// 单遍扫描安全替换 `{name}` 占位符，不发生二次替换，也不因参数内容含花括号而误替换。
///
/// - 支持 `{{` / `}}` 字面量转义；
/// - 若占位符为 `{g}` 且 `args` 中未显式提供 `"g"` 但提供了 `"k"`，自动按 `gloss(lang, k)` 填补；
/// - 若模板包含非法花括号或缺少必填占位符，返回 `Err(())`，由调用方触发回落。
fn format_template(
    template: &str,
    lang: Lang,
    args: &[(&str, &str)],
) -> Result<String, ()> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(brace_pos) = rest.find(['{', '}']) {
        out.push_str(&rest[..brace_pos]);
        let ch = rest.as_bytes()[brace_pos];
        let after = &rest[brace_pos + 1..];
        if ch == b'}' {
            if let Some(stripped) = after.strip_prefix('}') {
                out.push('}');
                rest = stripped;
                continue;
            }
            return Err(());
        }
        // ch == b'{'
        if let Some(stripped) = after.strip_prefix('{') {
            out.push('{');
            rest = stripped;
            continue;
        }
        let close_pos = after.find('}').ok_or(())?;
        let name = &after[..close_pos];
        if name.is_empty() || name.contains('{') {
            return Err(());
        }
        if let Some((_, val)) = args.iter().rev().find(|(k, _)| *k == name) {
            out.push_str(val);
        } else if name == "g" {
            if let Some((_, k_val)) = args.iter().rev().find(|(k, _)| *k == "k") {
                out.push_str(&gloss(lang, k_val));
            } else {
                return Err(());
            }
        } else {
            return Err(());
        }
        rest = &after[close_pos + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// 翻译带占位符的消息并安全替换 `{name}`。
///
/// 行为与 `portal_i18n.T(key, **kw)` 一致：
/// - 查不到译文时回落到简体源串 `key`；
/// - `args` 为空时不执行占位符替换；
/// - 多余参数会被静默忽略（例如简体模式下照常传 `("g", &gloss(...))`）；
/// - 译文中若有 `{g}`，既可显式传入 `("g", &gloss(lang, k))`，也可仅传 `("k", k)` 由本函数自动补全；
/// - 若译文格式化失败（如缺少占位符），先退回源串 `key` 再试一次，仍失败则原样返回 `key`，绝不 panic。
pub fn tf(lang: Lang, key: &str, args: &[(&str, &str)]) -> Msg {
    let template = lookup(lang, key).unwrap_or(key);
    let text = if args.is_empty() {
        template.to_owned()
    } else {
        match format_template(template, lang, args) {
            Ok(rendered) => rendered,
            Err(()) => format_template(key, lang, args).unwrap_or_else(|()| key.to_owned()),
        }
    };
    Msg {
        text,
        code: code_of(key),
    }
}

/// 构造错误响应 JSON，与 `portal_server._bad(msg)` 完全一致：
///
/// - 固定包含 `{"ok": false, "错误": msg.text}`；
/// - 若 `msg.code` 为非空 `Some(code)`，额外写入 `"代码": code`。
pub fn bad_json(msg: &Msg) -> Value {
    match msg.code {
        Some(code) if !code.is_empty() => json!({
            "ok": false,
            "错误": msg.text,
            "代码": code,
        }),
        _ => json!({
            "ok": false,
            "错误": msg.text,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn extract_placeholders(s: &str) -> HashSet<String> {
        let mut set = HashSet::new();
        let mut rest = s;
        while let Some(open) = rest.find('{') {
            let after = &rest[open + 1..];
            if let Some(stripped) = after.strip_prefix('{') {
                rest = stripped;
                continue;
            }
            let close = after
                .find('}')
                .unwrap_or_else(|| panic!("unclosed placeholder in: {s}"));
            let name = &after[..close];
            assert!(!name.is_empty(), "empty placeholder in: {s}");
            assert!(!name.contains('{'), "nested placeholder in: {s}");
            set.insert(name.to_owned());
            rest = &after[close + 1..];
        }
        set
    }

    #[test]
    fn lang_parse_and_as_str() {
        assert_eq!(Lang::parse(Some("zh-Hans")), Lang::ZhHans);
        assert_eq!(Lang::parse(Some("zh-HK")), Lang::ZhHk);
        assert_eq!(Lang::parse(Some("en")), Lang::En);

        // 不认识或缺失均回落 zh-Hans
        assert_eq!(Lang::parse(None), Lang::ZhHans);
        assert_eq!(Lang::parse(Some("")), Lang::ZhHans);
        assert_eq!(Lang::parse(Some("EN")), Lang::ZhHans);
        assert_eq!(Lang::parse(Some("zh-TW")), Lang::ZhHans);
        assert_eq!(Lang::parse(Some("ja")), Lang::ZhHans);

        assert_eq!(Lang::ZhHans.as_str(), "zh-Hans");
        assert_eq!(Lang::ZhHk.as_str(), "zh-HK");
        assert_eq!(Lang::En.as_str(), "en");
        assert_eq!(Lang::default(), Lang::ZhHans);
        assert_eq!(Lang::En.to_string(), "en");
    }

    #[test]
    fn dictionary_counts_and_no_duplicates() {
        assert_eq!(CODES.len(), 92);
        assert_eq!(TRANS_EN.len(), 107);
        assert_eq!(TRANS_ZH_HK.len(), 107);
        assert_eq!(GLOSS_EN.len(), 7);
        assert_eq!(GLOSS_ZH_HK.len(), 7);

        assert_eq!(codes_map().len(), CODES.len(), "duplicate key in CODES");
        assert_eq!(trans_en_map().len(), TRANS_EN.len(), "duplicate key in TRANS_EN");
        assert_eq!(
            trans_zh_hk_map().len(),
            TRANS_ZH_HK.len(),
            "duplicate key in TRANS_ZH_HK"
        );
        assert_eq!(gloss_en_map().len(), GLOSS_EN.len(), "duplicate key in GLOSS_EN");
        assert_eq!(
            gloss_zh_hk_map().len(),
            GLOSS_ZH_HK.len(),
            "duplicate key in GLOSS_ZH_HK"
        );
    }

    #[test]
    fn en_and_zh_hk_keys_strictly_aligned() {
        let en_keys: HashSet<&str> = TRANS_EN.iter().map(|&(k, _)| k).collect();
        let hk_keys: HashSet<&str> = TRANS_ZH_HK.iter().map(|&(k, _)| k).collect();
        assert_eq!(en_keys, hk_keys, "TRANS_EN and TRANS_ZH_HK key sets diverged");

        let gloss_en_keys: HashSet<&str> = GLOSS_EN.iter().map(|&(k, _)| k).collect();
        let gloss_hk_keys: HashSet<&str> = GLOSS_ZH_HK.iter().map(|&(k, _)| k).collect();
        assert_eq!(
            gloss_en_keys, gloss_hk_keys,
            "GLOSS_EN and GLOSS_ZH_HK key sets diverged"
        );

        // 每条 CODES 键都必须在词典中，且短码均为非空 ASCII
        for &(key, code) in CODES {
            assert!(
                en_keys.contains(key),
                "CODES key missing from TRANS_EN: {key}"
            );
            assert!(
                hk_keys.contains(key),
                "CODES key missing from TRANS_ZH_HK: {key}"
            );
            assert!(!code.is_empty() && code.is_ascii(), "invalid code: {code}");
        }
    }

    #[test]
    fn placeholders_valid_and_consistent_across_languages() {
        for &(key, en_val) in TRANS_EN {
            let hk_val = trans_zh_hk_map()[key];
            let pk = extract_placeholders(key);
            let pe = extract_placeholders(en_val);
            let ph = extract_placeholders(hk_val);

            // en 与 zh-HK 的占位符集合必须完全一致
            assert_eq!(pe, ph, "placeholder mismatch between en and zh-HK for: {key}");

            // 相比源串，只允许额外多出 `{g}`
            let mut pe_without_g = pe.clone();
            pe_without_g.remove("g");
            assert_eq!(
                pk, pe_without_g,
                "unexpected placeholder delta against source key for: {key}"
            );
        }
    }

    #[test]
    fn gloss_all_three_languages() {
        assert_eq!(gloss(Lang::ZhHans, "端口范围"), "");
        assert_eq!(gloss(Lang::En, "端口范围"), " (port range)");
        assert_eq!(gloss(Lang::ZhHk, "端口范围"), "（連接埠範圍）");

        assert_eq!(gloss(Lang::ZhHans, "随手记目录"), "");
        assert_eq!(gloss(Lang::En, "随手记目录"), " (Quick Notes folder)");
        assert_eq!(gloss(Lang::ZhHk, "随手记目录"), "（隨手記資料夾）");

        assert_eq!(gloss(Lang::En, "跳过目录关键词"), " (skip folders containing)");
        assert_eq!(gloss(Lang::ZhHk, "跳过目录关键词"), "（略過的資料夾關鍵字）");

        // 未知键三语均返空串
        assert_eq!(gloss(Lang::ZhHans, "不存在的键"), "");
        assert_eq!(gloss(Lang::En, "不存在的键"), "");
        assert_eq!(gloss(Lang::ZhHk, "不存在的键"), "");
    }

    #[test]
    fn translate_plain_and_codes() {
        let m_zh = t(Lang::ZhHans, "文件不在了");
        assert_eq!(m_zh.text, "文件不在了");
        assert_eq!(m_zh.code, Some("gone"));

        let m_en = t(Lang::En, "文件不在了");
        assert_eq!(m_en.text, "That file is gone");
        assert_eq!(m_en.code, Some("gone"));

        let m_hk = t(Lang::ZhHk, "文件不在了");
        assert_eq!(m_hk.text, "檔案不在了");
        assert_eq!(m_hk.code, Some("gone"));

        // 无短码词条
        let saved = t(Lang::En, "已保存");
        assert_eq!(saved.text, "Saved");
        assert_eq!(saved.code, None);

        // 笔记本相关短码覆盖
        assert_eq!(t(Lang::En, "还没有添加任何笔记本").code, Some("no_notebook"));
        assert_eq!(t(Lang::En, "这份不在任何一个笔记本里").code, Some("outside"));
        assert_eq!(t(Lang::En, "至少要留一个笔记本").code, Some("last"));
        assert_eq!(t(Lang::En, "笔记本得有个名字").code, Some("bad_name"));
        assert_eq!(t(Lang::En, "要一个文件夹的路径").code, Some("not_dir"));
        assert_eq!(t(Lang::En, "同名文件已经有了").code, Some("exists"));
        assert_eq!(t(Lang::En, "路径越出库根").code, Some("bad_path"));

        // 未收录键原样回落且无短码
        let unknown = t(Lang::En, "未收录的自定义提示");
        assert_eq!(unknown.text, "未收录的自定义提示");
        assert_eq!(unknown.code, None);
    }

    #[test]
    fn tf_placeholder_substitution_and_safety() {
        // 基本单占位符与多占位符
        let conflict = tf(
            Lang::En,
            "你打开编辑之后，这份在别处被改过（{now}）。继续保存会盖掉那次改动。",
            &[("now", "2026-09-01 12:30")],
        );
        assert_eq!(
            conflict.text,
            "This note was changed elsewhere (2026-09-01 12:30) after you started editing. Saving now will overwrite that change."
        );
        assert_eq!(conflict.code, Some("conflict"));

        let size_hk = tf(
            Lang::ZhHk,
            "这张 {n} MB，上限 {m} MB",
            &[("n", "12.5"), ("m", "10")],
        );
        assert_eq!(size_hk.text, "這張圖 12.5 MB，上限 10 MB");
        assert_eq!(size_hk.code, Some("too_big"));

        let map_zh = tf(
            Lang::ZhHans,
            "库地图导出好了，{n} 篇：{p}",
            &[("n", "42"), ("p", "vault/map.md")],
        );
        assert_eq!(map_zh.text, "库地图导出好了，42 篇：vault/map.md");
        assert_eq!(map_zh.code, None);

        // 防止二次替换（注入占位符字面量）
        let no_double = tf(
            Lang::En,
            "这张 {n} MB，上限 {m} MB",
            &[("n", "{m}"), ("m", "10")],
        );
        assert_eq!(no_double.text, "That image is {m} MB; the limit is 10 MB");

        // 参数值内含非法花括号不触发异常
        let raw_braces = tf(
            Lang::En,
            "找不到这个文件夹：{p}",
            &[("p", "/data/{unclosed/dir")],
        );
        assert_eq!(raw_braces.text, "That folder doesn't exist: /data/{unclosed/dir");
        assert_eq!(raw_braces.code, Some("not_dir"));

        // 显式传入 {g}
        let g_en = gloss(Lang::En, "端口范围");
        let cfg_en = tf(
            Lang::En,
            "config.json 的「{k}」类型不对，这一项用默认值",
            &[("k", "端口范围"), ("g", &g_en)],
        );
        assert_eq!(
            cfg_en.text,
            "「端口范围」 (port range) in config.json has the wrong type; using the default."
        );
        assert_eq!(cfg_en.code, None);

        // 简体模式下显式传 {g}（多余参数静默忽略）
        let g_zh = gloss(Lang::ZhHans, "端口范围");
        let cfg_zh = tf(
            Lang::ZhHans,
            "「{k}」类型不对",
            &[("k", "端口范围"), ("g", &g_zh)],
        );
        assert_eq!(cfg_zh.text, "「端口范围」类型不对");
        assert_eq!(cfg_zh.code, Some("bad_type"));

        // 省略 {g} 时自动按 gloss(lang, k) 补全
        let auto_hk = tf(Lang::ZhHk, "「{k}」类型不对", &[("k", "噪声文件")]);
        assert_eq!(auto_hk.text, "「噪声文件」（忽略的檔案）類型不對");
        assert_eq!(auto_hk.code, Some("bad_type"));

        let auto_en_unknown_key = tf(Lang::En, "「{k}」类型不对", &[("k", "名字")]);
        assert_eq!(auto_en_unknown_key.text, "「名字」 has the wrong type");
        assert_eq!(auto_en_unknown_key.code, Some("bad_type"));

        // 缺少必需占位符时安全回落到源串，绝不 panic，且保留短码
        let missing = tf(Lang::En, "这张 {n} MB，上限 {m} MB", &[("n", "12")]);
        assert_eq!(missing.text, "这张 {n} MB，上限 {m} MB");
        assert_eq!(missing.code, Some("too_big"));

        // 空参数表与 t() 行为一致
        assert_eq!(tf(Lang::En, "文件不在了", &[]), t(Lang::En, "文件不在了"));
    }

    #[test]
    fn bad_json_format() {
        // 带短码
        let m_with_code = t(Lang::En, "同名文件已经有了");
        let j1 = bad_json(&m_with_code);
        assert_eq!(
            j1,
            json!({
                "ok": false,
                "错误": "A file with that name already exists",
                "代码": "exists",
            })
        );
        assert_eq!(m_with_code.to_bad_json(), j1);

        // 无短码时不包含 "代码" 字段
        let m_no_code = t(Lang::ZhHk, "Host 不对");
        let j2 = bad_json(&m_no_code);
        assert_eq!(
            j2,
            json!({
                "ok": false,
                "错误": "Host 不對",
            })
        );
        assert!(j2.get("代码").is_none());

        // 空短码也视作无短码，与 Python `if code:` 一致
        let m_empty_code = Msg::new("test", Some(""));
        let j3 = bad_json(&m_empty_code);
        assert_eq!(j3, json!({ "ok": false, "错误": "test" }));
        assert!(j3.get("代码").is_none());
    }
}
