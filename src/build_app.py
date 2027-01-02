#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
AM·Note · 打包成 macOS 应用  (v4)

把 `app_shell.m` 与 Rust 原生引擎 `amnote-core` 编成双架构通用的 `AM·Note.app`，
那是唯一的日常入口：点开就起服务、开窗口。灰度期同时保留 Python 后端脚本作为应急备胎。

用法：
    python3 build_app.py                         # 打包到仓库 dist/AM·Note.app
    python3 build_app.py --sign "证书名"          # 用自签证书签，权限能跨重新打包保留
    python3 build_app.py --dest DIR              # 指定输出目录，验收时先往临时目录丢
    python3 build_app.py --arch universal|host   # 目标架构（默认 universal 双架构）
    python3 build_app.py --rust-bin PATH         # 直接打入已编好的 amnote-core
    python3 build_app.py --python-only           # 跳过 Rust 引擎，仅打 Python 后端
    python3 build_app.py --no-python-fallback    # 不打入 Python 应急备胎脚本
    python3 build_app.py --export-icons D        # 顺带把 192/512 png 导到目录 D
"""

import argparse
import os
import plistlib
import platform
import shutil
import subprocess
import sys
import urllib.parse

# PIL 只有内置画法 draw_icon() 要用。图标现在优先走 make_icon.py
# （母版 icon-master-1024.png，有 PIL 更好，没有就退 sips），
# 所以这个 import 不能是硬依赖——make_icon.py 没跑通才用到下面的画法。
try:
    from PIL import Image, ImageDraw, ImageFont
except ImportError:                      # pragma: no cover
    Image = ImageDraw = ImageFont = None

HERE = os.path.dirname(os.path.abspath(__file__))
APP_NAME = "AM·Note"
BUNDLE_ID = "app.amnote"

# 图标配色。底是象牙白——Dock 里深色图标扎堆，浅底反而认得出来；
# 而且小尺寸下深字压浅底比浅字压深底更耐缩，浅字容易糊成一团。
BG_TOP = (247, 244, 237)     # 象牙白，顶
BG_BOT = (236, 231, 220)     # 象牙白，底
FG = (24, 24, 28)            # 字标，墨
ACCENT = (208, 162, 82)      # 那一点，金

# 字标用的脸，按偏好排。**按字面名找，不按 .ttc 里的序号找**——
# 序号会随 macOS 版本变，写死序号的话哪天系统一升，图标就悄悄换了个字重。
ICON_FACES = [
    ("/System/Library/Fonts/HelveticaNeue.ttc", ("Helvetica Neue", "Medium Italic")),
    ("/System/Library/Fonts/HelveticaNeue.ttc", ("Helvetica Neue", "Italic")),
    ("/System/Library/Fonts/HelveticaNeue.ttc", ("Helvetica Neue", "Medium")),
    ("/System/Library/Fonts/Avenir Next.ttc", ("Avenir Next", "Medium Italic")),
    ("/System/Library/Fonts/Avenir Next.ttc", ("Avenir Next", "Medium")),
]


def _icon_font(px):
    """按名字挑字标用的脸；名字都没命中就退到这几个文件里的第一张脸。"""
    if ImageFont is None:
        raise SystemExit("画不了图标：这台机器上没有 PIL，而且 make_icon.py 也没跑通。"
                         "装 pillow，或者把 make_icon.py 修好。")
    for path, want in ICON_FACES:
        if not os.path.exists(path):
            continue
        for i in range(24):
            try:
                f = ImageFont.truetype(path, px, index=i)
            except Exception:
                break
            if f.getname() == want:
                return f
    for path, _ in ICON_FACES:
        try:
            return ImageFont.truetype(path, px)
        except Exception:
            continue
    raise SystemExit("画不了图标：系统里找不到 Helvetica Neue / Avenir Next。"
                     "换一款装在 /System/Library/Fonts 下的字体，改 ICON_FACES。")


def draw_icon(size=1024):
    """圆角象牙底 ＋ 斜体 AM 字标 ＋ 一点金。

    改过两版：三条横杠跟系统汉堡菜单撞（产品化方案第七节记过），
    「页＋书签」又跟一堆笔记类图标撞。字标撞不着，而且一眼知道是哪个。
    那一点金对应名字里的「·」，位置压在 A 和 M 交界的豁口上。

    字重必须是 Medium 一档：Light 好看，但 32px 以下细笔画直接消失。
    """
    if Image is None:
        raise SystemExit("画不了图标：这台机器上没有 PIL，而且 make_icon.py 也没跑通。"
                         "装 pillow，或者把 make_icon.py 修好。")
    S = size
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))

    m = int(S * 0.098)                     # 边距，贴合 Big Sur 图标比例
    W = S - 2 * m
    r = int(W * 0.225)

    # 竖向渐变底
    grad = Image.new("RGBA", (1, S), (0, 0, 0, 255))
    gd = ImageDraw.Draw(grad)
    for y in range(S):
        t = y / max(1, S - 1)
        gd.point((0, y), fill=(
            int(BG_TOP[0] + (BG_BOT[0] - BG_TOP[0]) * t),
            int(BG_TOP[1] + (BG_BOT[1] - BG_TOP[1]) * t),
            int(BG_TOP[2] + (BG_BOT[2] - BG_TOP[2]) * t),
            255))
    grad = grad.resize((S, S))
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).rounded_rectangle((m, m, S - m, S - m), radius=r, fill=255)
    img.paste(grad, (0, 0), mask)

    d = ImageDraw.Draw(img)
    f = _icon_font(int(W * 0.48))

    # 两个字母分开画，中间收一点字距。PIL 没有 tracking，只能自己挪
    track = W * -0.02
    adv = [d.textlength(c, font=f) for c in "AM"]
    asc, desc = f.getmetrics()
    x = S / 2 - (sum(adv) + track) / 2
    y = S / 2 - (asc - desc) / 2 - W * 0.055      # 给底下那一点让出位置
    for i, c in enumerate("AM"):
        d.text((x, y), c, font=f, fill=FG + (255,))
        x += adv[i] + track

    rr = W * 0.052
    cy = S / 2 + W * 0.245
    d.ellipse((S / 2 - rr, cy - rr, S / 2 + rr, cy + rr), fill=ACCENT + (255,))
    return img


ICON_MAKER = "make_icon.py"


def make_icns(dest_icns):
    """图标进 bundle。

    优先跑同目录的 make_icon.py（图标线的产出，纯标准库），它会在 src/ 下生成
    icon.icns，这里只负责拷进 bundle。它不在、或者跑失败、或者没吐出 icon.icns，
    就退回本文件内置的 draw_icon() 那套自绘——两条线并行改造时谁先谁后都不卡住对方。
    返回实际用了哪条路，构建日志里会打出来。
    """
    src = os.path.join(HERE, ICON_MAKER)
    if os.path.exists(src):
        try:
            subprocess.run([sys.executable or "python3", src],
                           cwd=HERE, check=True, capture_output=True, timeout=300)
            produced = os.path.join(HERE, "icon.icns")
            if os.path.exists(produced):
                shutil.copy2(produced, dest_icns)
                return ICON_MAKER
            print(f"{ICON_MAKER} 跑完了但没有 icon.icns，退回内置画法")
        except Exception as e:
            detail = getattr(e, "stderr", b"") or b""
            if isinstance(detail, bytes):
                detail = detail.decode("utf-8", "replace")
            print(f"{ICON_MAKER} 没跑通（{type(e).__name__}: {e}），退回内置画法")
            if detail.strip():
                print("  ".join(("", *detail.strip().splitlines()[-5:])))
    _draw_icns(dest_icns)
    return "draw_icon()"


def _draw_icns(dest_icns):
    """内置自绘图标。make_icon.py 交付之前的现行画法，也是它出问题时的退路。"""
    iconset = os.path.join(HERE, "_icon.iconset")
    shutil.rmtree(iconset, ignore_errors=True)
    os.makedirs(iconset)
    base = draw_icon(1024)
    for px in (16, 32, 128, 256, 512):
        base.resize((px, px), Image.LANCZOS).save(
            os.path.join(iconset, f"icon_{px}x{px}.png"))
        base.resize((px * 2, px * 2), Image.LANCZOS).save(
            os.path.join(iconset, f"icon_{px}x{px}@2x.png"))
    subprocess.run(["iconutil", "-c", "icns", iconset, "-o", dest_icns], check=True)
    shutil.rmtree(iconset, ignore_errors=True)


def export_icons(dest_dir):
    """给 A 线的 manifest 用。图标画法只有这一份，不要另画。"""
    os.makedirs(dest_dir, exist_ok=True)
    base = draw_icon(1024)
    out = []
    for px in (192, 512):
        p = os.path.join(dest_dir, f"icon-{px}.png")
        base.resize((px, px), Image.LANCZOS).save(p)
        out.append(p)
    return out


# ───────────────────────── 后台服务脚本（LaunchAgent 调用）─────────────────────────
NATIVE_SRC = "app_shell.m"
# 5.16.0 = 移除独立待办，保留正文勾选和旧草稿找回。
# 右边笔记名仍是打开那一篇。壳本身一行没改，只跟版本号。
# 5.15.4 = 开始页的「待办」入口一直在：最近 7 天没有没勾完的，这一行标题是「待办」，
# 点进去照样能新建。有的时候仍写「还有 n 件没勾完」。待办页一条都没有时标题改成「还没有待办」。
# 壳本身一行没改，只跟版本号。
# 5.15.3 = 库里的名字是 FIFO（具名管道）、套接字、设备或指向它们的链接时，服务端打开它不再卡住：读写笔记、待办、
# 静态下发、config.json、流水、随手记、后台同步、索引库的 -journal、废纸篓跨卷搬移都改成只开普通文件。
# 顺手堵上 5.15.1 起跨卷挪进废纸篓时落点被换成 FIFO 会删掉原件的口子。壳本身一行没改，只跟版本号。
# 5.15.2 = 整篇源码模式下撞了存盘冲突、点「改用对方的」之后，退出编辑不再把自己那一版存回去、盖掉对方的：
# 源码框跟着换成对方的字，光标和滚动留在原处。顺手：源码框里长文打字不再跳回文首、按 Tab 也算改动，
# 撞冲突后 Esc 放弃不再留着冲突。壳本身一行没改，只跟版本号。
# 5.15.1 = 删除 / 撤销删除时，库内那一端按目录 fd 逐段走、不跟符号链接：库里的文件夹在判完之后
# 被换成指向库外的链接，也不会再把库外的文件带进废纸篓、或把文件挪到库外。壳本身一行没改，只跟版本号。
# 5.15.0 = 待办页能直接新建：页头「＋ 新建待办」展开一行输入，回车就记进随手记里的「待办」
# 那篇（没有就建，插在第一条没勾的前面；新路由 POST /__todo 只插那一行），⌘K 里也有。
# 壳本身一行没改，只跟版本号。
# 5.14.0 = 开始页续读卡下多一行「还有 n 件没勾完」（只数最近 7 天），点进去是新的「待办」
# 页面类标签：各篇没勾的 `- [ ]` 汇在一处，勾一下走 /__task 写回原来那一行；⌘K 里也能
# 直达。索引加「任务」列（整篇扫），/__tree 带出「任务」「基于」，/__task 多一个可选的
# 「期望」核对原文。壳本身一行没改，只跟版本号。
# 5.13.0 = 顶栏去掉前进后退（⌘[ / ⌘] 仍走键盘和菜单）；头像从右上角并进开始页问候；
# 标签条从冷灰改成跟云朵 icon 同色温的珍珠紫玻璃洗（--chrome 浅 #e6daf0 / 深 #2a2734，
# chromeColorForTheme 同步，不然红绿灯背后会露出旧灰）；搜索胶囊在条里上移 3px。
# 5.12.1 = 目录式列表标题牵到日期那串点收细一档：半径 1px / 周期 6px → 0.6px / 5px。
# 壳本身一行没改，只跟版本号。
# 5.12.0 = 目录式列表（开始页「最近打开」/ 已收藏页 / 文件夹页三处共用）左边那枚
# 34px 的字符徽标换成两张珍珠玻璃 PNG（src/file-md.png / file-html.png，192×192
# RGBA，用的是 codex 出的渲染原件，只抠掉白底、投影改由 CSS 的 --fi-shadow 画）；
# 行高 72（原 52；窄屏 65，原 51）、徽标 40（窄屏 34）。字号一个没动。
# 壳本身一行没改，只跟版本号。
# 5.11.0 = 目录式列表的字号整列收一档（标题 15→14、副行与日期 13→12），行高 72 → 52；
# 行左边那枚缩略图（md 一张竖纸 + 骨架条、html 一扇横窗）换成 34px 的字符徽标
# （md 淡紫底 M↓、html 中性灰底 </>），纸/窗那套 CSS 与 renderMini 整段退役
# ——服务端的「骨架」照算照带，只是前端不再消费。壳本身一行没改，只跟版本号。
# 5.10.0 = 开始页 / 收藏页 / 文件夹页三处卡片网格换成目录式列表（一行一篇：缩略图｜标题
# ···· 时间｜一行摘要），缩略图接着用 5.9 的「骨架」画，卡片那一套整段退役；
# 「最近打开」的时间列改写「打开于」（ST.recents 每次打开盖一个时间戳）；
# list_preview 洗法按「第一段散文」重写（跳过标题 / 代码 / 引用 / 表格 / 链接行 /
# 纯日期行，清单类退到「项目名串一句」那一档）——CLI / MCP 看到的「预览」跟着变。
# Markdown 里的 `- [ ]` / `- [x]` 在阅读态可以直接点，只把那一行方括号里的一个字节
# 翻过来（新路由 POST /__task，带 mtime + 当前行两道冲突闸）；编辑态回车续一条待办。
# 壳本身一行没改，只跟版本号。
# 5.9.0 = 开始页卡片改成内容预览（Markdown 一张纸页 + 按文档结构生成的骨架条、HTML 一扇
# 浏览器窗，摘录退役），骨架在索引时算好存进 fulltext.db 的「骨架」列、/__tree 带出；
# 文件夹页/收藏页 60 张一批；筛选段与「新建随手记」改胶囊，网格/列表切换撤掉；
# 访达双击 / 打开方式 / 拖到 Dock 递进来的文件开新标签（AMN.openPath 带 shell:true）。
# 壳本身一行没改，只跟版本号。
# 5.8.1 = 框架色跟网页一起压深一档：chromeColorForTheme 浅 #f7f8fa → #eef0f4、
# 深 #22262d → #1e2127，红绿灯那 80px 才不会跟标签条差色（surface/--win 不动）。
# 5.7.0 = 多笔记本：一个服务同时挂 N 个文件夹，路径以笔记本名开头（单本时零变化）。
# 壳这边新增只读启动键 `-AMNSupportDir <path>`（端口／口令／笔记本列表／个人资料／
# 占位空根整块挪走，验收不必再动用户实例，并且不写用户的持久 defaults）与
# 调试键 `-AMNDumpArgs`（打一遍算出来的参数就退出）；
# 子进程参数加 `--notebooks-file`（只给 `-AMNVaultPath` 时不给，那是本次强制单库）；
# 新桥接 addVault / relocateVault（NSOpenPanel 多选 → AMN.addNotebooks / relocateNotebook）；
# deliverOpen 一律走 AMN.openPath 并把窗口端到前台；菜单「库 → 添加笔记本…」、
# 「新建随手记」配 ⌥⌘N。
# 5.6.1 = 库内 html 改成带 allow-scripts 的沙箱 iframe，壳这边补上「只认主框」两道闸：
# amn 通道（didReceiveScriptMessage:）丢掉非主框的消息；导航策略里非主框的外链只有用户
# 真点了（LinkActivated）才交给系统浏览器，脚本改 location.href 那种一律掐掉。
# LinkActivated 本身不作数（子框里 a.click() 报的也是它），子框外链另要求一秒内有过真实
# 键鼠输入——本地 NSEvent 监视器记时刻，合成事件伪造不出 NSEvent。四个面板 delegate
# （alert / confirm / prompt / openPanel）同样加了非主框守卫，非主框静默当取消。
# 新增只读启动键 `-AMNOpenAtLaunch <库内相对路径>`（验收用，走 queueOpen 那条队列）。
# 5.6.0 = 个人资料（问候、头像、设置「个人」）+ Agent 协作（amnote CLI / MCP / skill、
# 库地图、/__search 扩参、Agent 署名）；小云挪到左上当回首页键。
# 5.5.0 = 界面多语言（简体中文 / 繁體中文（香港）/ English，可跟随系统）：壳的菜单、
# 弹框、欢迎笔记走 app_shell_i18n.h 的词典，网页走 locales/*.js，服务端消息走
# portal_i18n.py；新注入 __AMN_LANG__ / __AMN_LANG_PREF__，新桥接 setLanguage。
# 阅读字体新增苹方-港（六档字重）和新细明体。
# 5.4.1 = 开始页文件夹芯片行可收起，状态记在 tp-state.chipsOpen，设置里有开关。
# 5.4.0 = 珍珠紫玻璃图标；首启不再弹「选择文件夹 / 退出」，没库时服务起在占位空根、
# 欢迎与「找不到库」由网页画；新注入 __AMN_SHELL_VERSION__ / __AMN_VAULT_STATE__ /
# __AMN_VAULT_PATH__ / __AMN_ONBOARDING__ / __AMN_AUTO_UPDATE__；新桥接 chooseVault /
# createVault / checkUpdate / setAutoUpdate / openURL / revealVault；顶栏 42+48，
# kChromeH 52→90；显示菜单去掉书签栏，⌘L 改名「搜索」。
# 5.2.0 = 浏览器壳界面：地址栏搜库、书签栏是顶层文件夹、新标签是随手记。
# 5.1.1 = 云朵便签图标（20260904）。母版 src/icon-master-1024.png。
# 5.13.7 = 存盘自检改比「看得见的样子」：块边空格、双链后打字、取不到的图不再拦存盘，
# 也不再写坏文件；壳里往空列表项粘贴不再把整段 <p> 塞进 <li>（回车不出符号的主因）；
# 真表达不了的结构整篇先等、文件不动。壳本身一行没改，只跟版本号。
# 5.13.6 = 写 Markdown 时，星号、反引号、表格里的竖线不再被「存不进」拦住。
# 壳本身一行没改，只跟版本号。
# 5.13.5 = 飞书聊天复制：图是 native-resource:// + AES-GCM，不是普通 https。
# 5.13.4 = HTTPS 图改走钥匙串 TLS；粘贴前拍系统剪贴板；位图走临时文件。
# 5.13.3 = 首启 Welcome 占位根被 support-dir 校验拒掉，新装窗口出不来。
# 5.13.2 = 飞书 Mac 复制经常只有 PNG：WKWebView 拿不到 files 时改读原生剪贴板。
# 5.13.1 = 聊天图文混贴：飞书/网页复制带图的消息，图落到 _图/，文字按原顺序留下。
# 5.1.0 = GitHub Releases 检查更新：菜单「检查更新…」，可下载 zip 替换当前 .app
# （20260903）。有 digest 核 sha256，解开后核对 bundle id。
# 5.0.0 = 开源首发。
# 5.17.1 = 设置卡片里的语言、主题不再撑出卡片：放不下就换行。壳本身一行没改，只跟版本号。
# 5.17.0 = 设置按「日常 / 笔记本 / 助手 / 其他」分组，改成卡片；首次打开的两个选择改成整行，
# 四步留在同一张卡片里。头像仍是：只有点在头像上才接受粘贴，已有头像时先问再换。
# 壳本身一行没改，只跟版本号。
# 版本号是唯一能在「关于 AM·Note」里看出来跑的是新壳还是旧壳的地方，改了壳就要动它。
# 5.21.0 = Deep performance & idle-CPU overhaul, native shell multi-window & leak fixes,
# 16 editor reliability fixes (with lightweight undo stack & atomic selection), and unified reading/settings UI.
# 5.20.1 = A note opened in its own window can be dragged from the empty top strip.
# 5.20.0 = Start page folders sort by name or last modified; Recent is two rows of five.
# The shell itself is unchanged.
# 5.19.0 = Start page rebuilt: a floating folder card on the left, small file cards on the right.
# The shell itself is unchanged.
# 5.18.12 = Share, new-window, and focus icons are three different shapes.
# The shell itself is unchanged.
# 5.18.11 = Fullscreen Escape uses the same page call as the menus.
# 5.18.10 = Fullscreen Escape still reaches the page. 5.18.9 dropped the key and the page never saw it.
# 5.18.9 = Escape in fullscreen is taken before the system can leave fullscreen.
# 5.18.8 = Esc in focus mode leaves focus mode and stays fullscreen. That hook was the wrong one.
# 5.18.7 = The tab-strip search field is an icon. Next to it, a new-note icon.
# A color dot shows which notebook the note will land in. The shell itself is unchanged.
# 5.18.6 = Window drag follows the real top edge of the tab strip.
# 5.18.5 = A window that is not fullscreen can be dragged from the empty tab strip.
# 5.18.4 = Vault HTML opened from Finder shows on the first try instead of a blank pane.
# 5.18.3 = Note-list file badges follow the green and blue theme colors.
# 5.18.2 = Conflict banner names its note, safer conflict choices, CRLF kept, and index/checkbox fixes.
# 5.18.1 = Dock icon stays the closed-app size for purple, green, and blue.
# 5.18.0 = Coordinated color themes, adaptive app icon, and refined Settings.
# 6.0.0 = Native Rust backend engine (amnote-core, universal arm64 + x86_64, zero-Python launch,
#         macOS FSEvents realtime sync, 2-gram Chinese full-text search, instant CLI/MCP with
#         AMNOTE_BACKEND=python fallback) and Markdown table viewer/editor workbench (expandable
#         sheet modal, sticky header & frozen columns, in-table search/sort, lossless editing).
# 5.22.0 = Top-layout UI/UX polish: tab sizing and close-button cleanup, banner/findbar alignment,
#          full-text Cmd+K and rebuilt search results, unified outline/related floating cards,
#          reading/editing context tools and diff views, and top-tab Settings redesign.
# 5.21.0 = Improve performance, editor reliability, multi-window shell, and appearance controls.
NATIVE_VERSION = ("6.0.0", "76")
MIN_MACOS = "12.0"


def compile_native(dest_exe, universal=True):
    """把 app_shell.m 编成 Contents/MacOS 下的二进制（默认 arm64 + x86_64 通用二进制）。

    （UserNotifications 那一条 2026-08-25 去掉了：通知是给收件箱未读数用的，那一屏撤了。）
    -mmacosx-version-min 跟 Info.plist 的 LSMinimumSystemVersion 对齐，
    免得 plist 写着 12.0、二进制却按本机版本编，拿到旧机器上直接起不来。
    """
    src = os.path.join(HERE, NATIVE_SRC)
    if not os.path.exists(src):
        raise SystemExit(f"找不到 {src}：原生壳的源码没了，恢复 {NATIVE_SRC} 再打包。")
    # -I HERE：app_shell.m 里 `#import "app_shell_i18n.h"` 找的是同目录那份。
    # 引号形式本来就先看源文件所在目录，这条是明写一遍，免得以后换调用方式踩空。
    base_flags = [
        "-fobjc-arc", "-fmodules", "-Wall", "-O2",
        f"-mmacosx-version-min={MIN_MACOS}",
        "-I", HERE,
        "-framework", "AppKit", "-framework", "WebKit",
    ]
    if universal:
        arm64_exe = f"{dest_exe}.arm64"
        x86_64_exe = f"{dest_exe}.x86_64"
        try:
            subprocess.run(
                ["clang", "-arch", "arm64", *base_flags, src, "-o", arm64_exe],
                check=True)
            subprocess.run(
                ["clang", "-arch", "x86_64", *base_flags, src, "-o", x86_64_exe],
                check=True)
            subprocess.run(
                ["lipo", "-create", arm64_exe, x86_64_exe, "-output", dest_exe],
                check=True)
            return "universal (arm64 + x86_64)"
        except (subprocess.CalledProcessError, FileNotFoundError) as e:
            raise SystemExit(
                f"双架构原生壳编译失败（{e}）。\n"
                "请确认已安装支持 arm64 与 x86_64 的 Xcode Command Line Tools（clang / lipo），"
                "或如只需本机单架构，请显式传入 --arch host。"
            )
        finally:
            for tmp in (arm64_exe, x86_64_exe):
                if os.path.exists(tmp):
                    os.remove(tmp)

    subprocess.run(["clang", *base_flags, src, "-o", dest_exe], check=True)
    return f"host ({platform.machine()})"


RUST_TARGETS_UNIVERSAL = ("aarch64-apple-darwin", "x86_64-apple-darwin")


def _find_cargo_env():
    """定位 cargo / rustup 并构造带 PATH 与 MACOSX_DEPLOYMENT_TARGET 的环境字典。"""
    env = os.environ.copy()
    cargo_bin_dir = os.path.expanduser("~/.cargo/bin")
    path_parts = env.get("PATH", "").split(os.pathsep) if env.get("PATH") else []
    if os.path.isdir(cargo_bin_dir) and cargo_bin_dir not in path_parts:
        env["PATH"] = cargo_bin_dir + (os.pathsep + env["PATH"] if env.get("PATH") else "")
    env.setdefault("MACOSX_DEPLOYMENT_TARGET", MIN_MACOS)
    cargo = shutil.which("cargo", path=env["PATH"])
    rustup = shutil.which("rustup", path=env["PATH"])
    return cargo, rustup, env


def _installed_rust_targets(rustup, env):
    if not rustup:
        return set()
    try:
        r = subprocess.run(
            [rustup, "target", "list", "--installed"],
            env=env, check=True, capture_output=True, text=True)
        return {line.strip() for line in r.stdout.splitlines() if line.strip()}
    except Exception:
        return set()


def build_or_copy_rust_core(res_dir, rust_bin=None, universal=True):
    """构建或复制 Rust 原生引擎 `amnote-core` 到 Contents/Resources/amnote-core。"""
    dst = os.path.join(res_dir, "amnote-core")
    if rust_bin:
        src = os.path.abspath(os.path.expanduser(rust_bin))
        if not os.path.isfile(src):
            raise SystemExit(f"找不到 --rust-bin 指定的可执行文件：{src}")
        shutil.copy2(src, dst)
        os.chmod(dst, 0o755)
        return f"外部预编译 ({src})"

    rust_dir = os.path.abspath(os.path.join(HERE, "..", "rust"))
    manifest = os.path.join(rust_dir, "Cargo.toml")
    if not os.path.isfile(manifest):
        raise SystemExit(
            f"找不到 Rust 工程清单：{manifest}（如仅打 Python 包，请传 --python-only）")

    cargo, rustup, env = _find_cargo_env()
    if not cargo:
        raise SystemExit(
            "找不到 cargo（已检查 PATH 与 ~/.cargo/bin/cargo）。"
            "请先安装 Rust 工具链，或传 --rust-bin / --python-only。")

    if universal:
        installed = _installed_rust_targets(rustup, env)
        missing_targets = [t for t in RUST_TARGETS_UNIVERSAL if t not in installed]
        if missing_targets:
            install_cmd = "rustup target add " + " ".join(missing_targets)
            if not rustup:
                lead = (
                    "未找到 rustup，无法核验或安装双架构 Rust target"
                    f"（需要 {', '.join(RUST_TARGETS_UNIVERSAL)}）。"
                )
            else:
                lead = f"缺少双架构 Rust target：{', '.join(missing_targets)}。"
            raise SystemExit(
                f"{lead}\n"
                f"请先运行：{install_cmd}\n"
                "或如只需本机单架构，请显式传入 --arch host（也可传 --rust-bin 使用预编译产物）。"
            )
        slices = []
        for target in RUST_TARGETS_UNIVERSAL:
            try:
                subprocess.run(
                    [cargo, "build", "--release", "--bin", "amnote-core", "--target", target],
                    cwd=rust_dir, env=env, check=True)
            except (subprocess.CalledProcessError, FileNotFoundError) as e:
                raise SystemExit(
                    f"Rust 跨架构编译失败（target={target}：{e}）。\n"
                    f"请检查工具链（可尝试 rustup target add {target}），"
                    "或如只需本机单架构，请显式传入 --arch host。"
                )
            one = os.path.join(rust_dir, "target", target, "release", "amnote-core")
            if not os.path.isfile(one):
                raise SystemExit(f"Rust 编译完成但未生成产物：{one}")
            slices.append(one)
        try:
            subprocess.run(["lipo", "-create", *slices, "-output", dst], check=True)
        except (subprocess.CalledProcessError, FileNotFoundError) as e:
            raise SystemExit(
                f"合并双架构 Rust 引擎失败（lipo：{e}）。\n"
                "请确认已安装 Xcode Command Line Tools，或如只需本机单架构，请显式传入 --arch host。"
            )
        os.chmod(dst, 0o755)
        return "cargo universal (aarch64 + x86_64)"

    subprocess.run(
        [cargo, "build", "--release", "--bin", "amnote-core"],
        cwd=rust_dir, env=env, check=True)
    built = os.path.join(rust_dir, "target", "release", "amnote-core")
    if not os.path.isfile(built):
        raise SystemExit(f"Rust 编译完成但未生成产物：{built}")
    shutil.copy2(built, dst)
    os.chmod(dst, 0o755)
    return f"cargo host ({platform.machine()})"


# Python 应急备胎脚本（灰度期默认一并打入，可通过 AMNOTE_BACKEND=python 瞬切回退）
PYTHON_FALLBACK_FILES = (
    "portal_server.py",
    "portal_i18n.py",
    "fulltext.py",
    "amnote_cli.py",
)

STATIC_RESOURCE_FILES = (
    "template.html",
    "icon-192.png",
    "icon-512.png",
    # 目录式列表的两枚文件徽标（5.12）。放这儿不放 OPTIONAL_RESOURCE_FILES：
    # 少一张图，三个目录页每一行左边就是个空格子，这是功能残废不是少块装饰，
    # 该在构建期就炸（copy_resources 末尾那条 raise SystemExit）。
    "file-md.png",
    "file-html.png",
    # 苔绿、晴蓝两套主题色下的同款徽标，理由同上。
    "file-md-green.png",
    "file-html-green.png",
    "file-md-blue.png",
    "file-html-blue.png",
)

RESOURCE_FILES = PYTHON_FALLBACK_FILES + STATIC_RESOURCE_FILES

# 命令行包装脚本。**可执行位要留住**：`~/.local/bin/amnote` 是一条指到它的
# 符号链接（/__agent_setup 的 cli 动作建的），丢了 +x 那条链接就跑不起来。
# shutil.copy2 在这台机器上留得住权限位，但目标已存在时不一定——所以再 chmod 一次。
EXEC_RESOURCE_FILES = (
    "amnote",
)

# 给 Agent 的两份模板。服务端 /__agent_setup 从这儿读，把 {{AMNOTE_BIN}}
# 换成 app 里 amnote 的绝对路径再写到用户家目录 / 库根。
AGENT_DIR = "agent"
AGENT_FILES = (
    "SKILL.md",
    "AGENTS.md",
)

# 网页词典。整个 src/locales/ 拷成 Contents/Resources/locales/，门户按
# /__i18n/<lang>.js 出它们；少一份都当构建失败——装出来的 app 会缺一种语言。
LOCALES_DIR = "locales"
LOCALE_FILES = (
    "en.js",
    "zh-HK.js",
)

# app 自己的本地化资源目录。里面只有 InfoPlist.strings（文档类型名），但**目录必须在**：
# CFBundleLocalizations 之外，AppKit 还要靠 .lproj 判断这个 app 支持哪几种语言，
# 没有它系统自带的菜单项（服务、隐藏、编辑里的听写…）和保存面板不会跟着切。
BUNDLE_LOCALIZATIONS = ("en", "zh-Hans", "zh-Hant", "zh-HK")

# 文档类型名。Info.plist 里写的是简体源串，各语言在 InfoPlist.strings 里覆盖。
INFOPLIST_STRINGS = {
    "en":      {"Markdown 文稿": "Markdown Document", "网页": "Web Page"},
    "zh-Hans": {"Markdown 文稿": "Markdown 文稿",     "网页": "网页"},
    "zh-Hant": {"Markdown 文稿": "Markdown 文件",     "网页": "網頁"},
    "zh-HK":   {"Markdown 文稿": "Markdown 文件",     "网页": "網頁"},
}

# 菜单栏小云由 make_icon.py 从母版抠出。抠失败时壳退到 SF cloud.fill，不挡打包。
OPTIONAL_RESOURCE_FILES = (
    "menubar-cloud.png",
    "menubar-cloud@2x.png",
)


def copy_resources(res_dir, include_python_fallback=True):
    """把静态模板、词典、说明以及（灰度期）Python 备胎脚本打进 Contents/Resources/。"""
    missing = []
    files = RESOURCE_FILES if include_python_fallback else STATIC_RESOURCE_FILES
    for name in files:
        src = os.path.join(HERE, name)
        if not os.path.exists(src):
            missing.append(src)
            continue
        shutil.copy2(src, os.path.join(res_dir, name))
    for name in OPTIONAL_RESOURCE_FILES:
        src = os.path.join(HERE, name)
        if os.path.exists(src):
            shutil.copy2(src, os.path.join(res_dir, name))

    for name in EXEC_RESOURCE_FILES:
        src = os.path.join(HERE, name)
        if not os.path.exists(src):
            missing.append(src)
            continue
        dst = os.path.join(res_dir, name)
        shutil.copy2(src, dst)
        os.chmod(dst, 0o755)

    # agent/ 整个目录拷过去，形状跟源码一样（Resources/agent/SKILL.md）。
    src_agent = os.path.join(HERE, AGENT_DIR)
    dst_agent = os.path.join(res_dir, AGENT_DIR)
    if not os.path.isdir(src_agent):
        missing.append(src_agent)
    else:
        os.makedirs(dst_agent, exist_ok=True)
        for name in AGENT_FILES:
            one = os.path.join(src_agent, name)
            if not os.path.exists(one):
                missing.append(one)
                continue
            shutil.copy2(one, os.path.join(dst_agent, name))

    # 网页词典整目录拷过去。先点名核对必需的那几份，再把目录里其余的 .js 一并带上
    # （以后加语言只要往 src/locales/ 里丢文件，这里不用改）。
    src_loc = os.path.join(HERE, LOCALES_DIR)
    dst_loc = os.path.join(res_dir, LOCALES_DIR)
    if not os.path.isdir(src_loc):
        missing.append(src_loc)
    else:
        os.makedirs(dst_loc, exist_ok=True)
        for name in LOCALE_FILES:
            if not os.path.exists(os.path.join(src_loc, name)):
                missing.append(os.path.join(src_loc, name))
        for name in sorted(os.listdir(src_loc)):
            one = os.path.join(src_loc, name)
            if os.path.isfile(one) and not name.startswith("."):
                shutil.copy2(one, os.path.join(dst_loc, name))

    readme = os.path.join(HERE, "..", "README.md")
    if os.path.exists(readme):
        shutil.copy2(readme, os.path.join(res_dir, "README.md"))
    if missing:
        raise SystemExit("找不到这些文件，无法打进 app：\n" + "\n".join(missing))


def write_lprojs(res_dir):
    """建空的 .lproj 并写 InfoPlist.strings。

    .lproj 目录本身就是信号：没有它，AppKit 认为这个 app 只有开发语言那一种，
    自带的菜单项和系统面板不会跟着 AppleLanguages 走。
    InfoPlist.strings 只翻文档类型名（访达「显示简介」里那一行）。
    """
    for lang in BUNDLE_LOCALIZATIONS:
        d = os.path.join(res_dir, f"{lang}.lproj")
        os.makedirs(d, exist_ok=True)
        table = INFOPLIST_STRINGS.get(lang)
        if not table:
            continue
        lines = ['/* AM·Note · 文档类型名。键 = Info.plist 里的简体源串。 */']
        for k, v in table.items():
            lines.append('"%s" = "%s";' % (k, v))
        with open(os.path.join(d, "InfoPlist.strings"), "w", encoding="utf-8") as f:
            f.write("\n".join(lines) + "\n")


def codesign_app(app, identity="-"):
    """
    签名（由内而外）。先签包内嵌套的原生可执行文件 `Contents/Resources/amnote-core`，
    再签整个 `.app` bundle，确保 `codesign --verify --deep --strict` 通过。

    默认 ad-hoc（identity="-"），因为钥匙串里可能没有可用的代码签名身份。
    ad-hoc 的代价：TCC 授权是按 cdhash 记的，重新编译 cdhash 就变，桌面读取权限
    要重给一次。想让授权跨重新打包保留，得在钥匙串访问里自建一张「代码签名」证书，
    然后 `python3 build_app.py --sign "证书名"`——那种情况 TCC 按签名身份
    ＋ bundle id 记，重编不掉权限。
    """
    rust_core = os.path.join(app, "Contents", "Resources", "amnote-core")
    if os.path.isfile(rust_core):
        subprocess.run(["codesign", "--force", "--sign", identity, rust_core], check=True)
    subprocess.run(["codesign", "--force", "--sign", identity, app], check=True)


def build_native(dest_dir, identity="-", universal=True, rust_bin=None,
                 python_only=False, include_python_fallback=True):
    if python_only and not include_python_fallback:
        raise SystemExit("--python-only 与 --no-python-fallback 不能同时启用。")
    os.makedirs(dest_dir, exist_ok=True)
    app = os.path.join(dest_dir, f"{APP_NAME}.app")
    shutil.rmtree(app, ignore_errors=True)
    macos = os.path.join(app, "Contents", "MacOS")
    res = os.path.join(app, "Contents", "Resources")
    os.makedirs(macos)
    os.makedirs(res)

    icon_from = make_icns(os.path.join(res, "icon.icns"))
    shell_arch = compile_native(os.path.join(macos, APP_NAME), universal=universal)
    copy_resources(res, include_python_fallback=include_python_fallback)
    rust_from = None
    if not python_only:
        rust_from = build_or_copy_rust_core(res, rust_bin=rust_bin, universal=universal)
    write_lprojs(res)

    with open(os.path.join(app, "Contents", "Info.plist"), "wb") as f:
        plistlib.dump({
            "CFBundleName": APP_NAME,
            "CFBundleDisplayName": APP_NAME,
            "CFBundleExecutable": APP_NAME,
            "CFBundleIdentifier": BUNDLE_ID,
            "CFBundleIconFile": "icon",
            # 多语言（5.5）。开发语言写 en：源码里的字面量是简体，但简体、繁体（香港）
            # 和英文三份界面文案都在 app 自己的词典里，系统只需要知道「支持这几种」。
            # 少了 CFBundleLocalizations，系统自带的面板一律回落到开发语言。
            "CFBundleDevelopmentRegion": "en",
            "CFBundleLocalizations": list(BUNDLE_LOCALIZATIONS),
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": NATIVE_VERSION[0],
            "CFBundleVersion": NATIVE_VERSION[1],
            "LSMinimumSystemVersion": MIN_MACOS,
            "LSApplicationCategoryType": "public.app-category.productivity",
            "NSHighResolutionCapable": True,
            "NSPrincipalClass": "NSApplication",
            # WKWebView 载 http://127.0.0.1 是明文。ATS 不放行的话窗口就是一片空白，
            # 而且不报任何错——漏了这一条会白查半天。
            "NSAppTransportSecurity": {"NSAllowsLocalNetworking": True},
            # 两条都必须是 false：这个 app 名下挂着 portal_server.py 子进程，
            # 系统自作主张把它挂起或直接杀掉，服务就断了。
            "NSSupportsAutomaticTermination": False,
            "NSSupportsSuddenTermination": False,
            # N-10：访达双击 md 用 AM·Note 打开。html 仍是 Alternate，不抢浏览器。
            "CFBundleDocumentTypes": [
                {
                    "CFBundleTypeName": "Markdown 文稿",
                    "CFBundleTypeRole": "Editor",
                    "LSHandlerRank": "Owner",
                    "CFBundleTypeExtensions": ["md", "markdown", "mdown", "mdwn"],
                    "LSItemContentTypes": ["net.daringfireball.markdown"],
                },
                {
                    "CFBundleTypeName": "网页",
                    "CFBundleTypeRole": "Viewer",
                    "LSHandlerRank": "Alternate",
                    "LSItemContentTypes": ["public.html"],
                },
            ],
            "UTImportedTypeDeclarations": [
                {
                    "UTTypeIdentifier": "net.daringfireball.markdown",
                    "UTTypeDescription": "Markdown 文稿",
                    "UTTypeConformsTo": ["public.plain-text"],
                    "UTTypeTagSpecification": {
                        "public.filename-extension": ["md", "markdown", "mdown", "mdwn"],
                        "public.mime-type": ["text/markdown", "text/x-markdown"],
                    },
                },
            ],
            # N-11：amnote://open?path=… 让 Agent 和别的工具直接唤起并定位到某一份
            "CFBundleURLTypes": [
                {
                    "CFBundleURLName": BUNDLE_ID,
                    "CFBundleTypeRole": "Viewer",
                    "CFBundleURLSchemes": ["amnote"],
                },
            ],
            "NSHumanReadableCopyright": "AM·Note contributors",
        }, f)

    # 签名必须排在所有内容写完之后（它要生成 Contents/_CodeSignature/），touch 再排在签名之后
    codesign_app(app, identity)
    subprocess.run(["touch", app], check=False)
    print(f"图标来源：{icon_from}")
    print(f"原生壳架构：{shell_arch}")
    print(f"原生引擎：{rust_from or '未打入（--python-only）'}")
    print(f"Python 备胎：{'保留' if include_python_fallback else '已裁剪'}")
    return app


def parse_args(argv=None):
    parser = argparse.ArgumentParser(
        prog="build_app.py",
        description="打包 AM·Note.app（支持双架构通用二进制与内置 Rust 原生引擎）。",
    )
    parser.add_argument(
        "--dest",
        default=None,
        help="输出目录（默认仓库根目录下的 dist/）",
    )
    parser.add_argument(
        "--sign",
        default="-",
        help="代码签名身份（默认 ad-hoc '-'）",
    )
    parser.add_argument(
        "--arch",
        choices=("universal", "host"),
        default="universal",
        help="构建架构：universal（arm64 + x86_64，默认）或 host（仅本机）",
    )
    parser.add_argument(
        "--rust-bin",
        default=None,
        help="直接使用指定路径的预编译 amnote-core，跳过本次 cargo build",
    )
    parser.add_argument(
        "--python-only",
        action="store_true",
        help="跳过 Rust 引擎，仅打包 Python 后端",
    )
    parser.add_argument(
        "--no-python-fallback",
        action="store_true",
        help="不打入 Python 应急备胎脚本（仅在使用 Rust 引擎时允许）",
    )
    parser.add_argument(
        "--export-icons",
        default=None,
        metavar="DIR",
        help="仅导出 192/512 PNG 图标到指定目录后退出",
    )
    parser.add_argument(
        "--native",
        action="store_true",
        help=argparse.SUPPRESS,
    )
    return parser.parse_args(argv)


if __name__ == "__main__":
    args = parse_args()
    if args.export_icons:
        for p in export_icons(args.export_icons):
            print(f"已导出 {p}")
        sys.exit(0)

    dest = (os.path.abspath(os.path.expanduser(args.dest))
            if args.dest
            else os.path.abspath(os.path.join(HERE, "..", "dist")))

    p = build_native(
        dest,
        identity=args.sign,
        universal=(args.arch == "universal"),
        rust_bin=args.rust_bin,
        python_only=args.python_only,
        include_python_fallback=(not args.no_python_fallback),
    )
    print(f"已生成 {p}")
    print("这是日常入口：点开就起服务、开窗口。")
    print("关窗口只关窗口，服务和菜单栏图标留着（双击一份 md 会把窗口弹回来）；")
    print("要连服务一起收掉，走 ⌘Q 或菜单栏图标里的「退出」。")
    print("旧实例还开着的话，先退掉再点新的——不然新旧两个壳会抢同一个服务。")
