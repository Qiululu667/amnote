//! AM·Note 安全文件系统、路径写锁、留档存储、变更流水与废纸篓撤销模块。

pub mod backup;
pub mod journal;
pub mod locks;
pub mod safe_io;
pub mod trash;

pub use backup::{
    archive_read, archive_text, flat_name, last_backup, list_archives, open_bak_dir_fd,
    portal_backup, prune_backups, ArchiveEntry, ARCHIVES_LIST_MAX, BACKUP_KEEP, BACKUP_MIN_GAP_SECS,
    BACKUP_TOTAL_MB,
};
pub use journal::{
    journal_add, journal_add_one, journal_add_with_config, journal_archive_path, journal_read,
    journal_read_values, journal_rotate, journal_rotate_with_config, size_to_kb, JournalConfig,
    JournalEntry, EVENT_ADD, EVENT_DELETE, EVENT_MODIFY, JOURNAL_ARCHIVE_NAME, JOURNAL_KEEP_LINES,
    JOURNAL_MERGE_GAP, JOURNAL_READ_CHUNK, JOURNAL_REWRITE_MAX_BYTES, JOURNAL_ROTATE_BYTES,
    JOURNAL_TAIL_MERGE_BYTES, SRC_AGENT, SRC_EXTERNAL, SRC_PORTAL,
};
pub use locks::{PathLockGuard, PathLockPool};
pub use safe_io::{
    check_edit_rel, fold, format_local_time, format_stat_mtime, is_strictly_within,
    mtime_bucket_10ms, next_bucket, nfc, open_regular_fd, open_regular_read, read_regular_bytes,
    read_regular_to_string, realpath_lex, resolve_edit_path, seg_blocked, settle_bucket,
    stat_atime_ns, stat_mtime_ns, stat_mtime_secs, Place, BLOCK_SEG, COARSE_AHEAD_MAX_SECS,
    EFTYPE_ERRNO, LEASE_RETRY_MS, MT_STEP_NS, TMP_SUFFIX, TRASH_EXT,
};
pub use trash::{
    check_trash_path, default_trash_dir, disk_name, fix_rel, move_in, move_out, trash_dest,
    untrash_target, TrashError, TrashRecord, TrashResult, TrashTable, UntrashResult, TRASH_KEEP,
    TRASH_TTL_SECS,
};

pub fn ready() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    static COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let base = std::env::temp_dir().join(format!("amnote-core-fs-{tag}-{pid}-{id}"));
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

    fn mkfifo(path: &Path) {
        let c = CString::new(path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
    }

    // ── 1. safe_io 安全测试 ───────────────────────────────────────

    #[test]
    fn test_fifo_rejected_immediately_without_blocking() {
        let tmp = TempDir::new("fifo");
        let fifo = tmp.path().join("trap.md");
        mkfifo(&fifo);

        let t0 = Instant::now();
        let err = open_regular_read(&fifo).expect_err("FIFO must be rejected");
        let elapsed = t0.elapsed();

        assert_eq!(err.raw_os_error(), Some(EFTYPE_ERRNO));
        assert!(
            elapsed < Duration::from_millis(500),
            "FIFO open took too long: {elapsed:?}"
        );

        // read_regular_bytes / read_regular_to_string 同样立刻拒绝
        assert!(read_regular_bytes(&fifo).is_err());
        assert!(read_regular_to_string(&fifo).is_err());

        // 目录也应被 open_regular_read 拒绝
        let dir_err = open_regular_read(tmp.path()).expect_err("dir must be rejected");
        assert_eq!(dir_err.raw_os_error(), Some(libc::EISDIR));
    }

    #[test]
    fn test_place_rejects_symlink_directory_escape() {
        let tmp = TempDir::new("escape");
        let vault = tmp.path().join("vault");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.md"), "top secret").unwrap();

        // 在库内制造指向库外的符号链接目录
        let escape_link = vault.join("escape_dir");
        symlink(&outside, &escape_link).unwrap();

        // Place::open 逐段 O_NOFOLLOW 必须立刻拒绝逃逸（无论是读还是 make=true）
        let target = escape_link.join("secret.md");
        let err_ro = Place::open(&vault, &target, false)
            .err()
            .expect("Place::open(make=false) must reject symlink dir");
        assert!(
            matches!(
                err_ro.raw_os_error(),
                Some(libc::ELOOP) | Some(libc::ENOTDIR)
            ),
            "unexpected errno: {err_ro:?}"
        );

        let target_new = escape_link.join("nested").join("new.md");
        let err_mk = Place::open(&vault, &target_new, true)
            .err()
            .expect("Place::open(make=true) must reject symlink dir");
        assert!(
            matches!(
                err_mk.raw_os_error(),
                Some(libc::ELOOP) | Some(libc::ENOTDIR)
            ),
            "unexpected errno: {err_mk:?}"
        );
        assert!(!outside.join("nested").exists());

        // 末段本身是符号链接时，open_read 与 swap_in 也必须拒绝
        let leaf_link = vault.join("leaf.md");
        symlink(outside.join("secret.md"), &leaf_link).unwrap();
        let pl = Place::open(&vault, &leaf_link, false).unwrap();
        assert!(pl.open_read().is_err());
        assert!(pl.swap_in(b"overwrite attempt", None, false).is_err());
        assert_eq!(
            fs::read_to_string(outside.join("secret.md")).unwrap(),
            "top secret"
        );
    }

    #[test]
    fn test_place_create_excl_and_swap_in_atomic_and_bucket_advance() {
        let tmp = TempDir::new("swap");
        let vault = tmp.path().join("vault");
        fs::create_dir_all(&vault).unwrap();

        let note = vault.join("notes").join("daily.md");
        let pl = Place::open(&vault, &note, true).unwrap();

        // create_excl 新建成功，再次调用报 EEXIST
        pl.create_excl(b"# Hello\n- [ ] task 1\n").unwrap();
        let dup = pl.create_excl(b"dup").expect_err("duplicate create must fail");
        assert_eq!(dup.raw_os_error(), Some(libc::EEXIST));
        assert_eq!(pl.read_to_string().unwrap(), "# Hello\n- [ ] task 1\n");

        // 在旁边预先塞一个指向库外的 .amnote-tmp 符号链接，验证 swap_in 绝不顺着它写
        let outside_victim = tmp.path().join("victim.txt");
        fs::write(&outside_victim, "do not touch").unwrap();
        let poisoned_tmp = vault.join("notes").join("daily.md.amnote-tmp");
        symlink(&outside_victim, &poisoned_tmp).unwrap();

        // 记录旧权限并验证保留
        fs::set_permissions(&note, fs::Permissions::from_mode(0o640)).unwrap();
        let st_before = pl.lstat().unwrap();
        let bucket_before = mtime_bucket_10ms(&st_before);

        let before_called = Arc::new(AtomicU64::new(0));
        let before_flag = Arc::clone(&before_called);
        let cb = move |_tmp: &str, _old: &libc::stat| {
            before_flag.fetch_add(1, Ordering::Relaxed);
        };

        // 连续写入相同大小的内容（模拟待办勾选翻一个字符），mtime 桶必须严格推进
        pl.swap_in(b"# Hello\n- [x] task 1\n", Some(&cb), true)
            .unwrap();
        assert_eq!(before_called.load(Ordering::Relaxed), 1);
        assert_eq!(pl.read_to_string().unwrap(), "# Hello\n- [x] task 1\n");
        assert_eq!(fs::read_to_string(&outside_victim).unwrap(), "do not touch");
        assert!(!poisoned_tmp.exists());

        let st_after = pl.lstat().unwrap();
        assert_eq!(st_after.st_mode & 0o777, 0o640);
        assert!(
            mtime_bucket_10ms(&st_after) > bucket_before,
            "10ms bucket must strictly advance: before={} after={}",
            bucket_before,
            mtime_bucket_10ms(&st_after)
        );
        assert_eq!(pl.mtime_str().unwrap().len(), 19);

        // 连续写第二次（仍在极短时间内）桶继续严格推进
        let bucket_mid = mtime_bucket_10ms(&st_after);
        pl.swap_in(b"# Hello\n- [ ] task 1\n", None, true).unwrap();
        let st_third = pl.lstat().unwrap();
        assert!(mtime_bucket_10ms(&st_third) > bucket_mid);

        // 模拟秒级粗精度文件系统（mtime_nsec == 0）：settle_bucket 应推进至下一秒
        let whole_sec = (st_third.st_mtime as i64) * 1_000_000_000;
        let _ = safe_io::utime_at(pl.dir_fd(), pl.name(), whole_sec, whole_sec);
        let coarse_old = pl.lstat().unwrap();
        assert_eq!(coarse_old.st_mtime_nsec, 0);
        settle_bucket(pl.dir_fd(), pl.name(), &coarse_old);
        let coarse_new = pl.lstat().unwrap();
        assert!(coarse_new.st_mtime > coarse_old.st_mtime);
    }

    #[test]
    fn test_nfc_seg_blocked_and_check_edit_rel() {
        // NFD "e\u{0301}" -> NFC "\u{00e9}"
        let nfd = "cafe\u{0301}.md";
        let expected = "caf\u{00e9}.md";
        assert_eq!(nfc(nfd), expected);
        assert_eq!(fold("Cafe\u{0301}.MD"), fold("caf\u{00e9}.md"));

        assert!(seg_blocked(".amnote"));
        assert!(seg_blocked(".git"));
        assert!(seg_blocked("foo_编辑备份"));
        assert!(seg_blocked("__pycache__"));
        assert!(!seg_blocked("随手记"));

        assert!(check_edit_rel("随手记/2026.md", true).is_ok());
        assert!(check_edit_rel("notes/page.html", false).is_ok());
        assert!(check_edit_rel("notes/page.html", true).is_err());
        assert!(check_edit_rel("/abs.md", true).is_err());
        assert!(check_edit_rel("a/../b.md", true).is_err());
        assert!(check_edit_rel(".amnote/config.md", true).is_err());
        assert!(check_edit_rel("a\0b.md", true).is_err());
        assert!(check_edit_rel("a//b.md", true).is_err());
    }

    // ── 2. locks 死锁防护与回收测试 ────────────────────────────────

    #[test]
    fn test_path_lock_pool_deadlock_free_and_cleanup() {
        let pool = Arc::new(PathLockPool::new());
        let barrier = Arc::new(Barrier::new(2));
        let p_a = PathBuf::from("/vault/Dir/Alpha.md");
        let p_b = PathBuf::from("/vault/dir/Beta.md");
        // NFD / 大写变体应归一化到同一把锁
        let p_a_upper = PathBuf::from("/VAULT/DIR/ALPHA.MD");

        let pool1 = Arc::clone(&pool);
        let b1 = Arc::clone(&barrier);
        let a1 = p_a.clone();
        let b_path1 = p_b.clone();
        let t1 = thread::spawn(move || {
            b1.wait();
            for _ in 0..200 {
                let _g = pool1.lock_paths([&a1, &b_path1]);
            }
        });

        let pool2 = Arc::clone(&pool);
        let b2 = Arc::clone(&barrier);
        let a2 = p_a_upper;
        let b_path2 = p_b.clone();
        let t2 = thread::spawn(move || {
            b2.wait();
            for _ in 0..200 {
                // 故意按反序传入，验证内部排序绝不死锁
                let _g = pool2.lock_paths([&b_path2, &a2, &b_path2]);
            }
        });

        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(pool.active_count(), 0);
    }

    // ── 3. backup 留档、节流、10 版与总上限清理测试 ─────────────────

    #[test]
    fn test_backup_throttle_keep_10_total_cap_and_symlink_defense() {
        let tmp = TempDir::new("backup");
        let vault = tmp.path().join("vault");
        fs::create_dir_all(&vault).unwrap();

        // flat_name 兼容验证
        assert_eq!(flat_name("会议/周会.md"), "会议_周会.md");
        assert_eq!(flat_name("___hello___"), "hello");
        assert_eq!(flat_name("笔记（2026）/测试.md"), "笔记_2026_测试.md");

        // 只读 list_archives 绝不私自新建 .amnote/backups
        assert!(list_archives(&vault, "notes/a.md", "主本").is_empty());
        assert!(!vault.join(".amnote").exists());

        // 首次门户留档必写
        let b1 = portal_backup(&vault, "notes/a.md", "v1 content", false);
        assert!(!b1.is_empty());
        assert_eq!(archive_read(&vault, &b1).as_deref(), Some("v1 content"));

        // 600s 节流内非 force 跳过
        let b2 = portal_backup(&vault, "notes/a.md", "v2 content", false);
        assert!(b2.is_empty());

        // force=true 无视节流
        thread::sleep(Duration::from_millis(5));
        let b3 = portal_backup(&vault, "notes/a.md", "v3 forced", true);
        assert!(!b3.is_empty());
        assert_ne!(b1, b3);
        assert_eq!(archive_read(&vault, &b3).as_deref(), Some("v3 forced"));

        // 连续 archive_text 12 版，自动裁至 10 版
        let mut produced = Vec::new();
        for i in 0..12 {
            thread::sleep(Duration::from_millis(3));
            let name = archive_text(&vault, "notes/b.md", &format!("rev-{i}"), true);
            assert!(!name.is_empty());
            produced.push(name);
        }
        let listed = list_archives(&vault, "notes/b.md", "工作");
        assert_eq!(listed.len(), BACKUP_KEEP);
        assert_eq!(listed[0].notebook, "工作");
        // 最老的两版已被淘汰，最新一版可读
        assert!(archive_read(&vault, &produced[0]).is_none());
        assert!(archive_read(&vault, &produced[1]).is_none());
        assert_eq!(
            archive_read(&vault, &produced[11]).as_deref(),
            Some("rev-11")
        );

        // 路径穿越文件名拒绝读取
        assert!(archive_read(&vault, "../secret.bak").is_none());
        assert!(archive_read(&vault, "a/b.bak").is_none());

        // 总容量上限清理（传小上限 200 字节）
        let payload = "X".repeat(120);
        thread::sleep(Duration::from_millis(3));
        let c1 = backup::archive_text_with_limits(&vault, "notes/c.md", &payload, true, 10, 200);
        thread::sleep(Duration::from_millis(3));
        let c2 = backup::archive_text_with_limits(&vault, "notes/c.md", &payload, true, 10, 200);
        assert!(!c1.is_empty() && !c2.is_empty());
        // 总大小 <= 200，所以至少删到只剩最新的一份（120B）
        let bak_dir = vault.join(".amnote").join("backups");
        let total_size: u64 = fs::read_dir(&bak_dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.metadata().ok().map(|m| m.len()))
            .sum();
        assert!(total_size <= 200, "total_size={total_size} exceeded cap 200");

        // .amnote/backups 换成指向库外的软链：留档立刻返回空且库外零写入
        let outside = tmp.path().join("outside_bak");
        fs::create_dir_all(&outside).unwrap();
        fs::remove_dir_all(&bak_dir).unwrap();
        symlink(&outside, &bak_dir).unwrap();
        assert!(archive_text(&vault, "notes/a.md", "should not leak", true).is_empty());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }

    // ── 4. journal 写入、10 分钟门户合并与归档轮转测试 ──────────────

    #[test]
    fn test_journal_append_portal_merge_and_rotate() {
        let tmp = TempDir::new("journal");
        let amdir = tmp.path().join(".amnote");
        fs::create_dir_all(&amdir).unwrap();
        let jp = amdir.join("changes.jsonl");

        // 1) 门户连续修改（间隔 < 600s）：合并进上一条，序号不变、更新 时间/大小KB/留档
        let mut e1 = JournalEntry::new("2026-08-29 10:00:00", EVENT_MODIFY, "notes/a.md", SRC_PORTAL);
        e1.kind = Some("md".into());
        e1.size_kb = Some(1.2);
        e1.archive = Some("notes_a.md__20260829-100000-001.bak".into());

        let (seq, n1) = journal_add_one(&jp, &e1, 0).unwrap();
        assert_eq!((seq, n1), (1, 1));

        let mut e2 = JournalEntry::new("2026-08-29 10:05:00", EVENT_MODIFY, "notes/a.md", SRC_PORTAL);
        e2.kind = Some("md".into());
        e2.size_kb = Some(1.8);
        let (seq, n2) = journal_add_one(&jp, &e2, seq).unwrap();
        assert_eq!((seq, n2), (1, 0), "portal save within 10min must merge without advancing seq");

        // 外部修改绝不合并
        let mut e3 = JournalEntry::new("2026-08-29 10:06:00", EVENT_MODIFY, "notes/a.md", SRC_EXTERNAL);
        e3.kind = Some("md".into());
        e3.size_kb = Some(2.0);
        let (seq, n3) = journal_add_one(&jp, &e3, seq).unwrap();
        assert_eq!((seq, n3), (2, 1));

        // Agent 改动带代理字段且绝不合并
        let mut e4 = JournalEntry::new("2026-08-29 10:07:00", EVENT_ADD, "notes/b.md", SRC_AGENT);
        e4.kind = Some("md".into());
        e4.size_kb = Some(0.5);
        e4.agent = Some("CLI-Agent".into());
        let (seq, n4) = journal_add_one(&jp, &e4, seq).unwrap();
        assert_eq!((seq, n4), (3, 1));

        // 间隔 >= 600s 的门户修改不合并（且中间隔了一条外部修改）
        let mut e5 = JournalEntry::new("2026-08-29 10:20:00", EVENT_MODIFY, "notes/a.md", SRC_PORTAL);
        e5.kind = Some("md".into());
        e5.size_kb = Some(2.4);
        let (seq, n5) = journal_add_one(&jp, &e5, seq).unwrap();
        assert_eq!((seq, n5), (4, 1));

        let rows = journal_read(&jp, 0, 50).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].seq, Some(1));
        assert_eq!(rows[0].time, "2026-08-29 10:05:00");
        assert_eq!(rows[0].size_kb, Some(1.8));
        assert_eq!(
            rows[0].archive.as_deref(),
            Some("notes_a.md__20260829-100000-001.bak")
        );
        assert_eq!(rows[2].agent.as_deref(), Some("CLI-Agent"));

        // 增量读取 since=2
        let inc = journal_read(&jp, 2, 50).unwrap();
        assert_eq!(inc.len(), 2);
        assert_eq!(inc[0].seq, Some(3));
        assert_eq!(inc[1].seq, Some(4));

        // 2) 超阈值自动滚动归档至 changes.archive.jsonl（并验证缺尾换行补齐）
        let arch = journal_archive_path(&jp);
        fs::write(&arch, "{\"序号\":0,\"时间\":\"2026-01-01 00:00:00\",\"事件\":\"新增\",\"路径\":\"init.md\",\"来源\":\"外部\"}").unwrap(); // 故意无尾换行

        let small_cfg = JournalConfig {
            merge_gap_secs: 600,
            rotate_bytes: 1200,
            keep_lines: 4,
            tail_merge_bytes: 64 * 1024,
            rewrite_max_bytes: 1024,
        };
        let mut cur_seq = seq;
        for i in 0..25 {
            let mut ev = JournalEntry::new(
                format!("2026-08-29 11:{:02}:00", i),
                EVENT_ADD,
                format!("notes/item_{i:02}.md"),
                SRC_EXTERNAL,
            );
            ev.kind = Some("md".into());
            ev.size_kb = Some(size_to_kb(2048));
            let (next_seq, _) = journal_add_with_config(&jp, &[ev], cur_seq, &small_cfg).unwrap();
            cur_seq = next_seq;
        }

        // 热文件应已轮转，归档文件应包含旧记录且每行都是合法 JSON（无粘行）
        assert!(arch.exists());
        let arch_text = fs::read_to_string(&arch).unwrap();
        let arch_lines: Vec<&str> = arch_text.lines().collect();
        assert!(arch_lines.len() >= 10, "expected archived lines, got {}", arch_lines.len());
        for line in &arch_lines {
            let v: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("corrupt archive line {line:?}: {e}"));
            assert!(v.is_object());
        }

        let hot_rows = journal_read(&jp, 0, 100).unwrap();
        assert!(!hot_rows.is_empty());
        assert_eq!(hot_rows.last().unwrap().seq, Some(cur_seq));
    }

    // ── 5. trash & untrash（含隔离 HOME、重名、EXDEV 拷贝与安全防穿越）──

    #[test]
    fn test_trash_and_untrash_isolated_home_and_exdev_copy() {
        let tmp = TempDir::new("trash");
        let vault = tmp.path().join("vault");
        let fake_trash = tmp.path().join("fake_home").join(".Trash");
        fs::create_dir_all(vault.join("sub")).unwrap();

        let orig_bytes = b"# Draft\r\nExact content with UTF-8 \xe4\xb8\xad\xe6\x96\x87\r\n";
        let note_path = vault.join("sub").join("draft.md");
        fs::write(&note_path, orig_bytes).unwrap();
        fs::set_permissions(&note_path, fs::Permissions::from_mode(0o640)).unwrap();

        let locks = PathLockPool::new();
        let table = TrashTable::new();

        // 1) 移入隔离废纸篓
        let res = table
            .trash(
                &locks,
                "v1",
                &vault,
                &vault,
                "sub/draft.md",
                &fake_trash,
                None,
                None,
            )
            .unwrap();
        assert!(!note_path.exists());
        assert!(res.trash_path.exists());
        assert_eq!(fs::read(&res.trash_path).unwrap(), orig_bytes);
        assert_eq!(table.len(), 1);

        // 2) 若原位被别人放了一个占位文件，untrash 必须拒绝且不覆盖
        fs::write(&note_path, b"occupied").unwrap();
        let blocked = table.untrash(&locks, "v1", &vault, &vault, "sub/draft.md", None, None);
        assert!(blocked.is_err());
        assert_eq!(fs::read(&note_path).unwrap(), b"occupied");
        assert!(res.trash_path.exists());
        fs::remove_file(&note_path).unwrap();

        // 3) 正常撤销：原文件 bytes 100% 恢复
        let undone = table
            .untrash(&locks, "v1", &vault, &vault, "sub/draft.md", None, None)
            .unwrap();
        assert_eq!(undone.restored_path, note_path);
        assert!(!res.trash_path.exists());
        assert_eq!(fs::read(&note_path).unwrap(), orig_bytes);
        assert_eq!(table.len(), 0);

        // 4) 同名二次删除：验证 trash_dest 递增不覆盖已有废纸篓文件
        fs::write(fake_trash.join("draft.md"), b"older trashed copy").unwrap();
        let res2 = table
            .trash(
                &locks,
                "v1",
                &vault,
                &vault,
                "sub/draft.md",
                &fake_trash,
                None,
                None,
            )
            .unwrap();
        assert_ne!(res2.trash_path, fake_trash.join("draft.md"));
        assert_eq!(fs::read(fake_trash.join("draft.md")).unwrap(), b"older trashed copy");
        assert_eq!(fs::read(&res2.trash_path).unwrap(), orig_bytes);

        // 5) 直接测试 EXDEV 跨卷拷贝路径（move_in_exdev + move_out_exdev）
        let pl_restore = Place::open(&vault, &note_path, false).unwrap();
        trash::move_in_exdev(&res2.trash_path, &pl_restore).unwrap();
        assert_eq!(fs::read(&note_path).unwrap(), orig_bytes);
        assert_eq!(pl_restore.lstat().unwrap().st_mode & 0o777, 0o640);
        assert!(!res2.trash_path.exists());

        let exdev_dest = trash_dest(&fake_trash, "exdev-draft.md");
        trash::move_out_exdev(&pl_restore, &exdev_dest).unwrap();
        assert!(!note_path.exists());
        assert_eq!(fs::read(&exdev_dest).unwrap(), orig_bytes);
        assert_eq!(
            fs::metadata(&exdev_dest).unwrap().permissions().mode() & 0o777,
            0o640
        );

        // 6) 撤销前原父目录被偷换成指向库外的符号链接：untrash 必须拒绝越界还原
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(&note_path, b"escape test").unwrap();
        let res3 = table
            .trash(
                &locks,
                "v1",
                &vault,
                &vault,
                "sub/draft.md",
                &fake_trash,
                None,
                None,
            )
            .unwrap();
        fs::remove_dir_all(vault.join("sub")).unwrap();
        symlink(&outside, vault.join("sub")).unwrap();
        let esc = table.untrash(&locks, "v1", &vault, &vault, "sub/draft.md", None, None);
        assert!(esc.is_err());
        assert!(!outside.join("draft.md").exists());
        assert!(res3.trash_path.exists());

        // 7) 撤销表 50 条上限与 24h TTL 裁剪验证
        let cap_table = TrashTable::with_limits(TRASH_KEEP, TRASH_TTL_SECS);
        for i in 0..60 {
            cap_table.record_at(
                "v1",
                TrashRecord {
                    trash_path: fake_trash.join(format!("f{i}.md")),
                    orig_full: vault.join(format!("f{i}.md")),
                    rel: format!("f{i}.md"),
                    trashed_at: 1000.0 + i as f64,
                },
                1000.0 + i as f64,
            );
        }
        assert_eq!(cap_table.len(), TRASH_KEEP);
        cap_table.prune_at(1000.0 + 60.0 + TRASH_TTL_SECS);
        assert!(cap_table.is_empty());

        // 8) forget_vault 仅清理指定笔记本，不影响其他笔记本
        cap_table.record_at(
            "v1",
            TrashRecord {
                trash_path: fake_trash.join("a.md"),
                orig_full: vault.join("a.md"),
                rel: "a.md".into(),
                trashed_at: 2000.0,
            },
            2000.0,
        );
        cap_table.record_at(
            "v2",
            TrashRecord {
                trash_path: fake_trash.join("b.md"),
                orig_full: vault.join("b.md"),
                rel: "b.md".into(),
                trashed_at: 2000.0,
            },
            2000.0,
        );
        cap_table.forget_vault("v1");
        assert_eq!(cap_table.len(), 1);
    }

    #[test]
    fn test_sha1_and_long_filename_swap_fallback() {
        assert_eq!(safe_io::sha1_hex16(b""), "da39a3ee5e6b4b0d");
        assert_eq!(safe_io::sha1_hex16(b"abc"), "a9993e364706816a");
        let long_name = format!("{}.md", "a".repeat(247));
        assert_eq!(long_name.len(), 250);
        assert_eq!(safe_io::sha1_hex16(long_name.as_bytes()), "4ffb394c5ebe631d");
        assert_eq!(
            safe_io::sha1_hex16("中文长文件名测试.md".as_bytes()),
            "b5f7887a05a2aa03"
        );

        // 250 字节文件名加 .amnote-tmp 会超 255 字节上限（ENAMETOOLONG），自动回退短名完成原子写
        let tmp = TempDir::new("longname");
        let vault = tmp.path().join("vault");
        fs::create_dir_all(&vault).unwrap();
        let target = vault.join(&long_name);
        let pl = Place::open(&vault, &target, false).unwrap();
        pl.create_excl(b"v1").unwrap();
        pl.swap_in(b"v2-after-fallback", None, true).unwrap();
        assert_eq!(pl.read_to_string().unwrap(), "v2-after-fallback");
    }

    #[test]
    fn test_symlink_to_fifo_and_realpath_loop_defense() {
        let tmp = TempDir::new("symloop");
        let fifo = tmp.path().join("pipe.md");
        mkfifo(&fifo);
        let link = tmp.path().join("link_to_pipe.md");
        symlink(&fifo, &link).unwrap();

        let t0 = Instant::now();
        let err = open_regular_read(&link).expect_err("symlink to FIFO must fail");
        assert_eq!(err.raw_os_error(), Some(EFTYPE_ERRNO));
        assert!(t0.elapsed() < Duration::from_millis(500));

        // 符号链接环检测（ELOOP）
        let loop_a = tmp.path().join("loop_a");
        let loop_b = tmp.path().join("loop_b");
        symlink(&loop_b, &loop_a).unwrap();
        symlink(&loop_a, &loop_b).unwrap();
        let loop_err = realpath_lex(&loop_a).expect_err("symlink loop must fail");
        assert_eq!(loop_err.raw_os_error(), Some(libc::ELOOP));

        // Place::open(make=true) 遇普通文件占父目录位返回 EEXIST / ENOTDIR
        let vault = tmp.path().join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("not_a_dir"), b"plain").unwrap();
        let e1 = Place::open(&vault, &vault.join("not_a_dir/a.md"), true)
            .err()
            .unwrap();
        assert_eq!(e1.raw_os_error(), Some(libc::EEXIST));
        let e2 = Place::open(&vault, &vault.join("not_a_dir/sub/a.md"), true)
            .err()
            .unwrap();
        assert_eq!(e2.raw_os_error(), Some(libc::ENOTDIR));
    }

    #[test]
    fn test_lock_pool_mutual_exclusion_and_panic_recovery() {
        let pool = Arc::new(PathLockPool::new());
        let active = Arc::new(AtomicU64::new(0));
        let max_seen = Arc::new(AtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(4));

        let mut handles = Vec::new();
        for i in 0..4 {
            let p = Arc::clone(&pool);
            let a = Arc::clone(&active);
            let m = Arc::clone(&max_seen);
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                b.wait();
                let key = if i % 2 == 0 {
                    "/vault/Notes/Same.md"
                } else {
                    "/VAULT/notes/same.md"
                };
                for _ in 0..50 {
                    let _g = p.lock_one(key);
                    let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                    m.fetch_max(cur, Ordering::SeqCst);
                    thread::yield_now();
                    a.fetch_sub(1, Ordering::SeqCst);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max_seen.load(Ordering::SeqCst), 1);
        assert_eq!(pool.active_count(), 0);

        // 持锁线程 panic 后锁与引用计数必须正常释放
        let p2 = Arc::clone(&pool);
        let _ = thread::spawn(move || {
            let _g = p2.lock_one("/vault/panic.md");
            panic!("simulated panic while holding lock");
        })
        .join();
        assert_eq!(pool.active_count(), 0);
        let _g = pool.lock_one("/vault/panic.md");
        assert_eq!(pool.active_count(), 1);
        drop(_g);
        assert_eq!(pool.active_count(), 0);
    }

    #[test]
    fn test_backup_security_filters_and_batch_prune() {
        let tmp = TempDir::new("bak_sec");
        let vault = tmp.path().join("vault");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("leak.txt"), "secret").unwrap();

        // 写入合法留档与同前缀其他文件留档
        let b1 = archive_text(&vault, "notes/a.md", "body-a", false);
        assert!(!b1.is_empty());
        let bak_dir = vault.join(".amnote").join("backups");

        // 塞入指向库外的 .bak 软链、.bak FIFO、以及伪造后缀文件
        let fake_sym = format!("{}__20990101-000000-001.bak", flat_name("notes/a.md"));
        symlink(outside.join("leak.txt"), bak_dir.join(&fake_sym)).unwrap();
        let fake_fifo = format!("{}__20990101-000000-002.bak", flat_name("notes/a.md"));
        mkfifo(&bak_dir.join(&fake_fifo));
        let wrong_prefix = format!("{}__extra__20990101-000000-003.bak", flat_name("notes/a.md"));
        fs::write(bak_dir.join(&wrong_prefix), "other").unwrap();

        // list_archives 必须只列出合法普通文件，绝不卡死也不串配
        let listed = list_archives(&vault, "notes/a.md", "主本");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, b1);

        // archive_read 对软链和 FIFO 必须立刻拒绝返回 None
        assert!(archive_read(&vault, &fake_sym).is_none());
        let t0 = Instant::now();
        assert!(archive_read(&vault, &fake_fifo).is_none());
        assert!(t0.elapsed() < Duration::from_millis(500));

        // 批量不裁剪写入 12 版后一次性 prune_backups(trim_per_file=true)
        for i in 0..12 {
            thread::sleep(Duration::from_millis(2));
            let name = archive_text(&vault, "notes/batch.md", &format!("v{i}"), false);
            assert!(!name.is_empty());
        }
        assert_eq!(list_archives(&vault, "notes/batch.md", "主本").len(), 12);
        prune_backups(&vault, true);
        assert_eq!(
            list_archives(&vault, "notes/batch.md", "主本").len(),
            BACKUP_KEEP
        );
    }

    #[test]
    fn test_journal_inplace_tail_merge_multichunk_read_and_symlink_defense() {
        let tmp = TempDir::new("journal_edge");
        let amdir = tmp.path().join(".amnote");
        fs::create_dir_all(&amdir).unwrap();
        let jp = amdir.join("changes.jsonl");

        // 1) 构造超过 rewrite_max_bytes 与 tail_merge_bytes 的热文件，覆盖就地重写尾块分支
        let cfg = JournalConfig {
            merge_gap_secs: 600,
            rotate_bytes: 1_000_000,
            keep_lines: 100,
            tail_merge_bytes: 512,
            rewrite_max_bytes: 512,
        };
        let mut seq = 0u64;
        for i in 1..=25 {
            let mut ev = JournalEntry::new(
                format!("2026-08-29 09:{:02}:00", i),
                EVENT_ADD,
                format!("folder/doc_{i:02}_padding_content.md"),
                SRC_EXTERNAL,
            );
            ev.size_kb = Some(1.0);
            let (ns, _) = journal_add_with_config(&jp, &[ev], seq, &cfg).unwrap();
            seq = ns;
        }
        // 末尾插一条损坏行 + 一条门户修改，再合并一次门户修改
        let mut raw = fs::read(&jp).unwrap();
        raw.extend_from_slice(b"NOT_VALID_JSON_KEEP_ME\n");
        fs::write(&jp, &raw).unwrap();

        let mut m1 = JournalEntry::new("2026-08-29 10:00:00", EVENT_MODIFY, "tail.md", SRC_PORTAL);
        m1.size_kb = Some(1.1);
        let (seq, n1) = journal_add_with_config(&jp, &[m1], seq, &cfg).unwrap();
        assert_eq!(n1, 1);

        let mut m2 = JournalEntry::new("2026-08-29 10:03:00", EVENT_MODIFY, "tail.md", SRC_PORTAL);
        m2.size_kb = Some(2.2);
        let (seq2, n2) = journal_add_with_config(&jp, &[m2], seq, &cfg).unwrap();
        assert_eq!((seq2, n2), (seq, 0));

        // 验证前 25 条完整保留、损坏行保留、末尾门户记录已更新且序号未增
        let content = fs::read_to_string(&jp).unwrap();
        assert!(content.contains("NOT_VALID_JSON_KEEP_ME"));
        let all = journal_read(&jp, 0, 100).unwrap();
        assert_eq!(all.len(), 26);
        assert_eq!(all[0].seq, Some(1));
        assert_eq!(all.last().unwrap().seq, Some(seq));
        assert_eq!(all.last().unwrap().time, "2026-08-29 10:03:00");
        assert_eq!(all.last().unwrap().size_kb, Some(2.2));

        // 2) 多 64KB 分块逆向读取与 limit 截断
        let big_jp = amdir.join("big.jsonl");
        let pad = "p".repeat(200);
        let mut big_buf = String::new();
        for i in 1..=500u64 {
            big_buf.push_str(&format!(
                "{{\"序号\":{i},\"时间\":\"2026-08-29 12:00:00\",\"事件\":\"新增\",\"路径\":\"{pad}_{i}.md\",\"来源\":\"外部\"}}\n"
            ));
        }
        assert!(big_buf.len() > JOURNAL_READ_CHUNK * 2);
        fs::write(&big_jp, &big_buf).unwrap();
        let top5 = journal_read(&big_jp, 0, 5).unwrap();
        let seqs: Vec<u64> = top5.iter().filter_map(|e| e.seq).collect();
        assert_eq!(seqs, vec![496, 497, 498, 499, 500]);

        // 3) 符号链接与 FIFO 防护
        let outside = tmp.path().join("outside.jsonl");
        fs::write(&outside, "outside").unwrap();
        let sym_jp = amdir.join("sym.jsonl");
        symlink(&outside, &sym_jp).unwrap();
        let ev = JournalEntry::new("2026-08-29 12:00:00", EVENT_ADD, "a.md", SRC_EXTERNAL);
        assert!(journal_add_one(&sym_jp, &ev, 0).is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");

        let fifo_jp = amdir.join("fifo.jsonl");
        mkfifo(&fifo_jp);
        let t0 = Instant::now();
        assert!(journal_read(&fifo_jp, 0, 10).is_err());
        assert!(journal_add_one(&fifo_jp, &ev, 0).is_err());
        assert!(t0.elapsed() < Duration::from_millis(500));

        // 4) 单行超 rotate_bytes 时全量归档避免死循环轮转
        let giant_jp = amdir.join("giant.jsonl");
        let giant_line = format!(
            "{{\"序号\":1,\"时间\":\"2026-08-29 12:00:00\",\"事件\":\"新增\",\"路径\":\"{}.md\",\"来源\":\"外部\"}}\n",
            "g".repeat(2000)
        );
        fs::write(&giant_jp, &giant_line).unwrap();
        let gcfg = JournalConfig {
            rotate_bytes: 500,
            keep_lines: 2,
            ..Default::default()
        };
        assert!(journal_rotate_with_config(&giant_jp, &gcfg).unwrap());
        assert_eq!(fs::metadata(&giant_jp).unwrap().len(), 0);
        // 再次调用不再触发轮转
        assert!(!journal_rotate_with_config(&giant_jp, &gcfg).unwrap());
    }

    #[test]
    fn test_trash_validation_collisions_and_fifo_exdev_defense() {
        let tmp = TempDir::new("trash_edge");
        let vault = tmp.path().join("vault");
        let fake_trash = tmp.path().join("home").join(".Trash");
        fs::create_dir_all(vault.join("sub")).unwrap();
        fs::create_dir_all(&fake_trash).unwrap();

        // 路径与后缀校验
        assert!(check_trash_path(&vault, &vault, "sub/doc.pdf", false).is_err());
        assert!(check_trash_path(&vault, &vault, ".amnote/a.md", false).is_err());
        assert!(check_trash_path(&vault, &vault, "../out.md", false).is_err());
        assert!(check_trash_path(&vault, &vault, "sub/page.html", false).is_ok());
        assert!(check_trash_path(&vault, &vault, "sub/page.HTM", false).is_ok());

        // 同秒多次撞名递增编号（绝不覆盖）
        let d1 = trash_dest(&fake_trash, "dup.md");
        assert_eq!(d1, fake_trash.join("dup.md"));
        fs::write(&d1, b"1").unwrap();
        let d2 = trash_dest(&fake_trash, "dup.md");
        assert_ne!(d2, d1);
        fs::write(&d2, b"2").unwrap();
        let d3 = trash_dest(&fake_trash, "dup.md");
        assert_ne!(d3, d1);
        assert_ne!(d3, d2);

        // EXDEV 拷贝遇目标位 FIFO 立刻失败、不阻塞、不删源也不删 FIFO
        let src_note = vault.join("sub").join("keep.md");
        fs::write(&src_note, b"precious").unwrap();
        let pl = Place::open(&vault, &src_note, false).unwrap();
        let dest_fifo = fake_trash.join("trap_dest.md");
        mkfifo(&dest_fifo);
        let t0 = Instant::now();
        let err = trash::move_out_exdev(&pl, &dest_fifo).expect_err("FIFO dest must fail");
        // O_CREAT|O_EXCL|O_NOFOLLOW 对已存在的 FIFO 直接回 EEXIST，绝不打开也不阻塞
        assert!(
            matches!(
                err.raw_os_error(),
                Some(libc::EEXIST) | Some(libc::ENXIO) | Some(EFTYPE_ERRNO)
            ),
            "unexpected FIFO write errno: {err:?}"
        );
        assert!(t0.elapsed() < Duration::from_millis(500));
        assert!(src_note.exists());
        assert!(fs::symlink_metadata(&dest_fifo).is_ok());

        // EXDEV 拷贝遇目标位指向库外的符号链接：O_CREAT|O_EXCL|O_NOFOLLOW 必须拒绝且不改写外部目标
        let outside_victim = tmp.path().join("outside_victim.md");
        fs::write(&outside_victim, b"untouched").unwrap();
        let dest_sym = fake_trash.join("sym_dest.md");
        symlink(&outside_victim, &dest_sym).unwrap();
        let sym_err =
            trash::move_out_exdev(&pl, &dest_sym).expect_err("symlink dest must be rejected");
        assert!(
            matches!(sym_err.raw_os_error(), Some(libc::EEXIST) | Some(libc::ELOOP)),
            "unexpected symlink dest errno: {sym_err:?}"
        );
        assert!(src_note.exists());
        assert_eq!(fs::read(&outside_victim).unwrap(), b"untouched");
        assert!(fs::symlink_metadata(&dest_sym).unwrap().file_type().is_symlink());
    }

    #[test]
    fn test_untrash_rejects_symlink_swap_and_fifo_and_supports_nfd_filenames() {
        let tmp = TempDir::new("trash_sec_nfd");
        let vault = tmp.path().join("vault");
        let outside = tmp.path().join("outside");
        let fake_trash = tmp.path().join("home").join(".Trash");
        fs::create_dir_all(vault.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let outside_secret = outside.join("outside_secret.md");
        fs::write(&outside_secret, b"TOP SECRET OUTSIDE").unwrap();

        let locks = PathLockPool::new();
        let table = TrashTable::new();

        // 1) [P0-2] trash 后在隔离废纸篓将文件掉包成指向库外文件的符号链接：
        //    untrash 必须拒绝且库内绝不生成任何符号链接！
        let note_path = vault.join("sub").join("swap_me.md");
        fs::write(&note_path, b"original vault note").unwrap();
        let res = table
            .trash(
                &locks,
                "v1",
                &vault,
                &vault,
                "sub/swap_me.md",
                &fake_trash,
                None,
                None,
            )
            .unwrap();
        assert!(!note_path.exists());
        assert!(res.trash_path.exists());

        // 在隔离废纸篓内掉包成指向库外文件的符号链接
        fs::remove_file(&res.trash_path).unwrap();
        symlink(&outside_secret, &res.trash_path).unwrap();

        let err = table
            .untrash(&locks, "v1", &vault, &vault, "sub/swap_me.md", None, None)
            .expect_err("untrash must reject symlink in Trash");
        assert!(
            !err.message.is_empty(),
            "expected error message for symlink swap"
        );
        // 库内不能有任何文件或符号链接
        assert!(
            fs::symlink_metadata(&note_path).is_err(),
            "vault must not receive a symlink from Trash"
        );
        assert_eq!(fs::read(&outside_secret).unwrap(), b"TOP SECRET OUTSIDE");

        // 2) 直接调用 move_in 传入符号链接和 FIFO：lstat 校验必须立即返回 ELOOP，不移入库内也不阻塞
        let pl_direct = Place::open(&vault, &note_path, false).unwrap();
        let sym_in_err = move_in(&res.trash_path, &pl_direct)
            .expect_err("move_in must reject symlink source");
        assert_eq!(sym_in_err.raw_os_error(), Some(libc::ELOOP));
        assert!(fs::symlink_metadata(&note_path).is_err());

        let fifo_src = fake_trash.join("fifo_swap.md");
        mkfifo(&fifo_src);
        let t0 = Instant::now();
        let fifo_in_err =
            move_in(&fifo_src, &pl_direct).expect_err("move_in must reject FIFO source");
        assert_eq!(fifo_in_err.raw_os_error(), Some(libc::ELOOP));
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert!(fs::symlink_metadata(&note_path).is_err());

        // 3) [P2-5] macOS NFD 文件名（"cafe\u{0301}.md"）与前端 NFC（"caf\u{00e9}.md"）互操作：
        //    支持用 NFC 路径删除 NFD 盘上文件并用 NFC / 大小写变体安全撤回
        let nfd_name = "cafe\u{0301}.md";
        let nfc_rel = "sub/caf\u{00e9}.md";
        let nfc_upper_rel = "sub/CAF\u{00c9}.md";
        let nfd_rel = "sub/cafe\u{0301}.md";
        let nfd_full = vault.join("sub").join(nfd_name);
        let nfd_content = b"# Cafe\n\nNFD filename roundtrip.\n";
        fs::write(&nfd_full, nfd_content).unwrap();

        // 盘上是 NFD，用 NFC 路径调用 trash -> 应成功定位并移入废纸篓
        let t_nfd = table
            .trash(&locks, "v1", &vault, &vault, nfc_rel, &fake_trash, None, None)
            .expect("trash NFD file via NFC path");
        assert!(fs::symlink_metadata(&nfd_full).is_err());
        assert!(t_nfd.trash_path.exists());

        // 用 NFC 路径调用 untrash -> 必须匹配撤销表并成功还原
        let u_nfd = table
            .untrash(&locks, "v1", &vault, &vault, nfc_rel, None, None)
            .expect("untrash NFD file via NFC path");
        assert_eq!(fs::read(&u_nfd.restored_path).unwrap(), nfd_content);
        assert!(fs::symlink_metadata(&t_nfd.trash_path).is_err());

        // 再删一次（传 NFD 路径），用大写 NFC 路径撤回（验证 fold 折叠比对）
        let t_nfd2 = table
            .trash(&locks, "v1", &vault, &vault, nfd_rel, &fake_trash, None, None)
            .expect("trash NFD file via NFD path");
        assert!(t_nfd2.trash_path.exists());
        let u_nfd2 = table
            .untrash(&locks, "v1", &vault, &vault, nfc_upper_rel, None, None)
            .expect("untrash NFD file via uppercase NFC path");
        assert_eq!(fs::read(&u_nfd2.restored_path).unwrap(), nfd_content);
    }
}
