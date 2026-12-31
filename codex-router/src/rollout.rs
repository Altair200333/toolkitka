//! Where a thread's rollout file lives, and moving it to another account.
//!
//! Codex keeps a thread in `<CODEX_HOME>/sessions/YYYY/MM/DD/rollout-<local time>-<thread id>.jsonl`
//! (archived ones in `archived_sessions/`). The file is the whole thread: copied byte for byte into
//! another account's `sessions/`, that account resumes it. Thread ids are UUIDv7, so the id says
//! which day folder to look in; `state/sessions.json` remembers where each thread was seen
//! (`{"<id>": {"account": "<owner>", "paths": {"<account>": "sessions/..."}}}`), and only a thread
//! found nowhere else is searched for folder by folder.

use crate::{now_ms, read_json, same_file, update_json, Router};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// One copy of a thread's rollout.
#[derive(Debug, Clone)]
pub struct Copy {
    pub account: usize,
    pub path: PathBuf,
    pub mtime: SystemTime,
    /// In `archived_sessions/` (maybe compressed): codex resumes it only after `unarchive`.
    pub archived: bool,
}

fn index_path(r: &Router) -> PathBuf {
    r.state.join("sessions.json")
}

/// Creation time (unix ms) of a UUIDv7 thread id.
pub fn uuid_v7_ms(id: &str) -> Option<u64> {
    let hex: String = id.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || hex.as_bytes()[12] != b'7' {
        return None;
    }
    u64::from_str_radix(&hex[..12], 16).ok()
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// `sessions/YYYY/MM/DD` folders a thread created at `ms` can be in: codex names the folder by local
/// time, so the UTC day and its neighbours.
pub fn day_dirs(ms: u64) -> Vec<PathBuf> {
    let day = (ms / 86_400_000) as i64;
    [day, day - 1, day + 1]
        .iter()
        .map(|&d| {
            let (y, m, dd) = civil_from_days(d);
            Path::new("sessions").join(format!("{y:04}")).join(format!("{m:02}")).join(format!("{dd:02}"))
        })
        .collect()
}

fn is_rollout_of(name: &str, id: &str) -> bool {
    name.starts_with("rollout-") && (name.ends_with(&format!("-{id}.jsonl")) || name.ends_with(&format!("-{id}.jsonl.zst")))
}

fn find_in_dir(dir: &Path, id: &str) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.flatten().find(|e| is_rollout_of(&e.file_name().to_string_lossy(), id)).map(|e| e.path())
}

/// Every folder under `dir`, depth first, searched for the rollout.
fn scan(dir: &Path, id: &str) -> Option<PathBuf> {
    if let Some(p) = find_in_dir(dir, id) {
        return Some(p);
    }
    // `path().is_dir()` follows Windows junctions and directory symlinks (`file_type()` does not).
    let mut subdirs: Vec<PathBuf> = fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    // Newest first: a thread asked about is usually recent.
    subdirs.sort();
    subdirs.reverse();
    subdirs.iter().find_map(|d| scan(d, id))
}

fn copy_at(account: usize, path: PathBuf) -> Option<Copy> {
    let mtime = fs::metadata(&path).and_then(|m| m.modified()).ok()?;
    let archived = path.components().any(|c| c.as_os_str() == "archived_sessions");
    Some(Copy { account, path, mtime, archived })
}

/// The rollout of this thread in one account: where the index saw it, or in its day folders.
fn find_quick(r: &Router, index: &serde_json::Value, id: &str, account: usize) -> Option<Copy> {
    let a = &r.cfg.accounts[account];
    if let Some(rel) = index[id]["paths"][&a.name].as_str() {
        if let Some(c) = copy_at(account, a.config_dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))) {
            return Some(c);
        }
    }
    let ms = uuid_v7_ms(id)?;
    day_dirs(ms).iter().find_map(|d| find_in_dir(&a.config_dir.join(d), id)).and_then(|p| copy_at(account, p))
}

/// Every account's copy of this thread's rollout. Searched folder by folder only when no account has
/// it where expected.
pub fn find(r: &Router, id: &str) -> Vec<Copy> {
    let index = read_json(&index_path(r)).unwrap_or_default();
    let mut copies: Vec<Copy> = (0..r.cfg.accounts.len()).filter_map(|i| find_quick(r, &index, id, i)).collect();
    if copies.is_empty() {
        copies = (0..r.cfg.accounts.len())
            .filter_map(|i| {
                let dir = &r.cfg.accounts[i].config_dir;
                scan(&dir.join("sessions"), id).or_else(|| find_in_dir(&dir.join("archived_sessions"), id)).and_then(|p| copy_at(i, p))
            })
            .collect();
    }
    let unknown = copies.iter().any(|c| index[id]["paths"][&r.cfg.accounts[c.account].name].as_str() != rel(r, c).as_deref());
    if unknown {
        update_json(&index_path(r), |v| {
            for c in &copies {
                if let Some(rel) = rel(r, c) {
                    set_path(v, id, &r.cfg.accounts[c.account].name, &rel);
                }
            }
        });
    }
    copies
}

/// The copy's path inside its account folder, with forward slashes.
fn rel(r: &Router, c: &Copy) -> Option<String> {
    c.path.strip_prefix(&r.cfg.accounts[c.account].config_dir).ok().map(|p| p.to_string_lossy().replace('\\', "/"))
}

fn set_path(v: &mut serde_json::Value, id: &str, account: &str, rel: &str) {
    if !v[id].is_object() {
        v[id] = serde_json::json!({});
    }
    if !v[id]["paths"].is_object() {
        v[id]["paths"] = serde_json::json!({});
    }
    v[id]["paths"][account] = serde_json::json!(rel);
}

/// The account the router last ran this thread on.
pub fn indexed_owner(r: &Router, id: &str) -> Option<usize> {
    read_json(&index_path(r)).and_then(|v| v[id]["account"].as_str().and_then(|n| r.account_named(n)))
}

/// Records that this thread now runs on `account` (and where its rollout is, if known).
pub fn remember(r: &Router, id: &str, account: usize, path: Option<&Path>) {
    let name = r.cfg.accounts[account].name.clone();
    let rel = path.and_then(|p| p.strip_prefix(&r.cfg.accounts[account].config_dir).ok()).map(|p| p.to_string_lossy().replace('\\', "/"));
    update_json(&index_path(r), |v| {
        if let Some(rel) = &rel {
            set_path(v, id, &name, rel);
        }
        if !v[id].is_object() {
            v[id] = serde_json::json!({});
        }
        v[id]["account"] = serde_json::json!(name);
        v[id]["seen_ms"] = serde_json::json!(now_ms());
    });
}

/// The copy to go on from: a live one over an archived one, then the newest. Copies made by the router
/// keep the source's time, so ties go to the account the router last ran the thread on.
pub fn holder(copies: &[Copy], last: Option<usize>) -> Option<usize> {
    let live: Vec<usize> = (0..copies.len()).filter(|&i| !copies[i].archived).collect();
    let pool = if live.is_empty() { (0..copies.len()).collect() } else { live };
    let newest = pool.iter().map(|&i| copies[i].mtime).max()?;
    let fresh: Vec<usize> = pool.into_iter().filter(|&i| newest.duration_since(copies[i].mtime).map_or(true, |d| d < Duration::from_secs(2))).collect();
    fresh.iter().copied().find(|&i| Some(copies[i].account) == last).or(fresh.first().copied())
}

/// Whether file `whole` begins with the content of file `start`, read piece by piece: rollouts run to
/// hundreds of MB.
pub fn file_starts_with(whole: &Path, start: &Path) -> io::Result<bool> {
    let mut left = fs::metadata(start)?.len();
    if left > fs::metadata(whole)?.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (fs::File::open(whole)?, fs::File::open(start)?);
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    while left > 0 {
        let n = left.min(1 << 20) as usize;
        a.read_exact(&mut ba[..n])?;
        b.read_exact(&mut bb[..n])?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
        left -= n as u64;
    }
    Ok(true)
}

/// Copies the rollout `src` into account `dst`, over that account's own older copy if it has one (so
/// it never holds two files for one thread). The copy there goes to `state/backups/` first. A copy that
/// is not an earlier state of the source (the thread went on there) is overwritten only with `force`
/// (the source account cannot serve); otherwise the move is refused. Returns the new copy's path.
pub fn migrate(r: &Router, id: &str, src: &Copy, dst: usize, force: bool) -> Result<PathBuf, String> {
    copy_into(r, id, src, dst, force, true)
}

/// Copies the rollout `src` into account `dst` so a `thread/fork` can branch from it there, without
/// claiming ownership of the source thread `id` (which still runs on its original account).
pub fn copy_for_fork(r: &Router, id: &str, src: &Copy, dst: usize) -> Result<PathBuf, String> {
    copy_into(r, id, src, dst, false, false)
}

fn copy_into(r: &Router, id: &str, src: &Copy, dst: usize, force: bool, claim_owner: bool) -> Result<PathBuf, String> {
    static COPIES: AtomicU64 = AtomicU64::new(0);
    if src.archived {
        return Err("the thread is archived there".into());
    }
    let index = read_json(&index_path(r)).unwrap_or_default();
    let existing = find_quick(r, &index, id, dst).filter(|c| !c.archived).map(|c| c.path);
    let rel_path = src.path.strip_prefix(&r.cfg.accounts[src.account].config_dir).map_err(|_| "rollout outside its account folder".to_string())?;
    let target = existing.unwrap_or_else(|| r.cfg.accounts[dst].config_dir.join(rel_path));
    if target.exists() {
        if same_file(&src.path, &target) {
            return Ok(target);
        }
        let earlier = file_starts_with(&src.path, &target).map_err(|e| format!("cannot compare copies: {e}"))?;
        if !earlier && !force {
            return Err(format!("the copy on {} has turns the newest copy lacks, not overwriting it", r.cfg.accounts[dst].name));
        }
        let name = target.file_name().unwrap_or_default();
        let backup = r.state.join("backups").join(format!("{}-{id}", now_ms())).join(&r.cfg.accounts[dst].name);
        fs::create_dir_all(&backup).and_then(|_| fs::copy(&target, backup.join(name))).map_err(|e| format!("cannot back up {}: {e}", target.display()))?;
    }
    let parent = target.parent().ok_or("bad rollout path")?;
    fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    let tmp = target.with_extension(format!("jsonl.tmp{}-{}", std::process::id(), COPIES.fetch_add(1, Ordering::Relaxed)));
    fs::copy(&src.path, &tmp).map_err(|e| format!("cannot copy {}: {e}", src.path.display()))?;
    let mut last_err = None;
    for _ in 0..5 {
        match fs::rename(&tmp, &target) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    if let Some(e) = last_err {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot replace {}: {e}", target.display()));
    }
    if claim_owner {
        remember(r, id, dst, Some(&target));
    } else if let Some(rel) = target.strip_prefix(&r.cfg.accounts[dst].config_dir).ok().map(|p| p.to_string_lossy().replace('\\', "/")) {
        let dst_name = r.cfg.accounts[dst].name.clone();
        update_json(&index_path(r), |v| set_path(v, id, &dst_name, &rel));
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{account, config};
    use crate::{Log, Router};

    pub fn router(name: &str) -> (Router, PathBuf) {
        let root = std::env::temp_dir().join(format!("codex-router-{name}-{}-{}", std::process::id(), now_ms()));
        let mut accounts = vec![account("a", &[], &[]), account("b", &[], &[])];
        for a in &mut accounts {
            a.config_dir = root.join(&a.name);
            fs::create_dir_all(&a.config_dir).unwrap();
        }
        let state = root.join("state");
        fs::create_dir_all(state.join("backups")).unwrap();
        let r = Router { cfg: config(accounts), log: Log { path: state.join("router.log") }, state, home: root.join("bin") };
        (r, root)
    }

    const ID: &str = "01a25545-3b27-70e2-b674-f54857676da1";

    fn write_rollout(r: &Router, account: usize, day: &str, body: &str) -> PathBuf {
        let dir = r.cfg.accounts[account].config_dir.join("sessions").join(day);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("rollout-2026-12-08T17-48-50-{ID}.jsonl"));
        fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn thread_id_names_its_day_folder() {
        let ms = uuid_v7_ms(ID).unwrap();
        assert_eq!(ms, 0x01a2_5545_3b27);
        let days: Vec<String> = day_dirs(ms).iter().map(|p| p.to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(days, ["sessions/2026/12/08", "sessions/2026/12/07", "sessions/2026/12/09"]);
        assert_eq!(uuid_v7_ms("01a25545-3b27-40e2-b674-f54857676da1"), None, "not v7");
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }

    #[test]
    fn finds_copies_indexes_them_and_picks_the_newest() {
        let (r, root) = router("find");
        let pa = write_rollout(&r, 0, "2026/12/08", "{\"a\":1}\n");
        // Somewhere no day folder points to: found by the full search, then indexed.
        let pb = write_rollout(&r, 1, "2025/01/01", "{\"a\":1}\n{\"b\":2}\n");
        let copies = find(&r, ID);
        assert_eq!(copies.len(), 1, "a has it in its day folder, so b is not searched");
        assert_eq!(copies[0].path, pa);
        fs::remove_file(&pa).unwrap();
        let copies = find(&r, ID);
        assert_eq!((copies.len(), copies[0].account), (1, 1));
        assert_eq!(copies[0].path, pb);
        let index = read_json(&index_path(&r)).unwrap();
        assert_eq!(index[ID]["paths"]["b"], "sessions/2025/01/01/rollout-2026-12-08T17-48-50-01a25545-3b27-70e2-b674-f54857676da1.jsonl");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn migrate_copies_backs_up_and_refuses_diverged_history() {
        let (r, root) = router("migrate");
        let pa = write_rollout(&r, 0, "2026/12/08", "{\"turn\":1}\n{\"turn\":2}\n");
        let src = find(&r, ID).into_iter().find(|c| c.account == 0).unwrap();
        // b has nothing yet: same relative path.
        let pb = migrate(&r, ID, &src, 1, false).unwrap();
        assert_eq!(pb, r.cfg.accounts[1].config_dir.join(pa.strip_prefix(&r.cfg.accounts[0].config_dir).unwrap()));
        assert_eq!(fs::read(&pb).unwrap(), fs::read(&pa).unwrap());
        assert_eq!(indexed_owner(&r, ID), Some(1));
        // a goes on; b's older copy is an earlier state: overwritten after a backup.
        fs::write(&pa, "{\"turn\":1}\n{\"turn\":2}\n{\"turn\":3}\n").unwrap();
        let src = find(&r, ID).into_iter().find(|c| c.account == 0).unwrap();
        assert_eq!(migrate(&r, ID, &src, 1, false).unwrap(), pb);
        assert_eq!(fs::read(&pb).unwrap(), fs::read(&pa).unwrap());
        let backups = fs::read_dir(r.state.join("backups")).unwrap().count();
        assert_eq!(backups, 1);
        // b went on by itself: its copy is not a prefix of a's any more.
        fs::write(&pb, "{\"turn\":1}\n{\"turn\":\"b\"}\n").unwrap();
        assert!(migrate(&r, ID, &src, 1, false).unwrap_err().contains("not overwriting"));
        assert_eq!(fs::read_to_string(&pb).unwrap(), "{\"turn\":1}\n{\"turn\":\"b\"}\n");
        // a cannot serve: b's copy is backed up and replaced.
        migrate(&r, ID, &src, 1, true).unwrap();
        assert_eq!(fs::read(&pb).unwrap(), fs::read(&pa).unwrap());
        // b's copy in another day folder is the one overwritten: never two files for one thread.
        let other = write_rollout(&r, 1, "2026/12/09", "{\"turn\":1}\n");
        fs::remove_file(&pb).unwrap();
        update_json(&index_path(&r), |v| v[ID]["paths"]["b"] = serde_json::Value::Null);
        assert_eq!(migrate(&r, ID, &src, 1, false).unwrap(), other);
        assert!(!pb.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn holder_prefers_live_newest_then_last_account() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let c = |account: usize, secs: u64, archived: bool| Copy { account, path: PathBuf::new(), mtime: t + Duration::from_secs(secs), archived };
        assert_eq!(holder(&[c(0, 0, false), c(1, 10, false)], None), Some(1));
        assert_eq!(holder(&[c(0, 0, false), c(1, 1, false)], Some(0)), Some(0));
        assert_eq!(holder(&[c(0, 0, false), c(1, 50, true)], None), Some(0));
        assert_eq!(holder(&[c(1, 50, true)], None), Some(0));
        assert_eq!(holder(&[], None), None);
    }

    #[test]
    fn copy_for_fork_keeps_source_owner() {
        let (r, root) = router("fork");
        let pa = write_rollout(&r, 0, "2026/12/08", "{\"turn\":1}\n");
        remember(&r, ID, 0, Some(&pa));
        let src = find(&r, ID).into_iter().find(|c| c.account == 0).unwrap();
        let pb = copy_for_fork(&r, ID, &src, 1).unwrap();
        assert!(pb.exists());
        assert_eq!(indexed_owner(&r, ID), Some(0), "fork copy must not steal source thread ownership");
        let _ = fs::remove_dir_all(root);
    }
}
