//! 診斷 log：把「帳號為什麼被標成離線」的真正原因寫進 App 資料夾的 `diagnostic.log`。
//!
//! GUI App 的 stderr 看不到，而 `Offline` 狀態把續期失敗、金鑰庫讀取失敗、掃描時各種 API 錯誤都併成一種，
//! 事後無從區分。這裡只記錄錯誤的種類與訊息（GitHub 回的 `error` 欄位、HTTP 狀態、網路錯誤文字），
//! 不記 token、不記回應本文。寫檔失敗一律吞掉：診斷不能影響輪詢。
//!
//! 大小上限靠輪替：`diagnostic.log` 超過上限就整個改名成 `diagnostic.log.1`（蓋掉更舊的那份），
//! 之後寫進新的 `diagnostic.log`。全程不讀檔案內容，所以不會有「切在 UTF-8 字元中間」、
//! 「讀失敗」、「先清空再寫、中途被殺就剩空檔」這類問題；最多保留約兩倍上限的歷史。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const FILE_NAME: &str = "diagnostic.log";
/// 單一檔案的上限（每 2 分鐘最多幾行，正常用量遠低於這個數字）。
const MAX_BYTES: u64 = 128 * 1024;

static PATH: OnceLock<PathBuf> = OnceLock::new();
/// 續期與掃描會從不同執行緒同時寫；輪替是「看大小 → 改名 → 寫入」三步，要整段排隊。
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// App 啟動時呼叫一次；沒呼叫的話 `log` 什麼都不做（測試、CLI）。
pub fn init(data_dir: &Path) {
    let _ = PATH.set(data_dir.join(FILE_NAME));
}

/// 追加一行：`<Unix 秒> [<分類>] <訊息>`。
pub fn log(kind: &str, msg: &str) {
    let Some(path) = PATH.get() else { return };
    let _ = append(path, &format_line(crate::now_secs(), kind, msg), MAX_BYTES);
}

fn format_line(now: i64, kind: &str, msg: &str) -> String {
    // 單行：訊息裡的換行換成空白，避免一筆錯誤吃掉多行
    let msg = msg.replace(['\r', '\n'], " ");
    format!("{now} [{kind}] {msg}\n")
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".1");
    s.into()
}

fn append(path: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if std::fs::metadata(path).is_ok_and(|m| m.len() > max_bytes) {
        // 改名失敗（例如 `.1` 被別的程式占住）也不能讓檔案無限長大：退而求其次直接刪掉。
        // 兩個都失敗就算了，照樣寫這一行。
        if std::fs::rename(path, rotated_path(path)).is_err() {
            let _ = std::fs::remove_file(path);
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 暫存資料夾裡的 `diagnostic.log` 路徑；資料夾隨回傳的 guard 在測試結束（含 panic）時刪掉。
    fn log_in_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(FILE_NAME);
        (dir, p)
    }

    #[test]
    fn line_is_single_line_with_kind() {
        let l = format_line(1, "refresh", "a\nb\r\nc");
        assert_eq!(l, "1 [refresh] a b  c\n");
    }

    #[test]
    fn appends_lines_in_order_below_the_limit() {
        let (_dir, p) = log_in_tempdir();
        append(&p, "one\n", 100).unwrap();
        append(&p, "two\n", 100).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"one\ntwo\n");
        assert!(!rotated_path(&p).exists(), "沒超過上限不輪替");
    }

    /// 超過上限就整個移到 `.1`，內容一個位元組都不動（中文、不合法的 UTF-8 都一樣），新檔只有新的那行。
    #[test]
    fn rotates_the_whole_file_untouched_when_over_the_limit() {
        let (_dir, p) = log_in_tempdir();
        let mut old = "帳號 2351071：續期失敗 → Offline\n".as_bytes().to_vec();
        old.extend_from_slice(&[0xff, 0xfe, b'\n']); // 上次寫到一半被中斷留下的壞位元組
        std::fs::write(&p, &old).unwrap();

        append(&p, "new\n", old.len() as u64 - 1).unwrap();

        assert_eq!(std::fs::read(rotated_path(&p)).unwrap(), old);
        assert_eq!(std::fs::read(&p).unwrap(), b"new\n");
    }

    #[test]
    fn a_second_rotation_replaces_the_older_generation() {
        let (_dir, p) = log_in_tempdir();
        std::fs::write(&p, "gen1\n").unwrap();
        append(&p, "gen2\n", 4).unwrap(); // gen1 → .1
        append(&p, "gen3\n", 4).unwrap(); // gen2 → .1（蓋掉 gen1）
        assert_eq!(std::fs::read(rotated_path(&p)).unwrap(), b"gen2\n");
        assert_eq!(std::fs::read(&p).unwrap(), b"gen3\n");
    }

    /// `.1` 的位置被一個非空資料夾占住，改名一定失敗：檔案仍要有界，而且這一行不能丟。
    #[test]
    fn still_bounded_and_still_writes_when_rotation_fails() {
        let (_dir, p) = log_in_tempdir();
        let blocker = rotated_path(&p);
        std::fs::create_dir(&blocker).unwrap();
        std::fs::write(blocker.join("x"), "x").unwrap();
        std::fs::write(&p, "old old old\n").unwrap();

        append(&p, "new\n", 4).unwrap();

        assert_eq!(std::fs::read(&p).unwrap(), b"new\n");
    }

    /// 多個執行緒同時寫、而且一直在輪替：每一行都要完整（不能被攔腰截斷或交錯）。
    #[test]
    fn concurrent_writers_never_tear_a_line() {
        let (_dir, p) = log_in_tempdir();
        std::thread::scope(|s| {
            for t in 0..8 {
                let p = &p;
                s.spawn(move || {
                    for i in 0..200 {
                        let line = format!("t{t} {i} 帳號：續期失敗 → Offline\n");
                        append(p, &line, 2000).unwrap();
                    }
                });
            }
        });
        for f in [p.clone(), rotated_path(&p)] {
            let text = std::fs::read_to_string(f).expect("輪替只在行界上發生，內容仍是合法 UTF-8");
            assert!(
                text.lines()
                    .all(|l| l.starts_with('t') && l.ends_with("→ Offline")),
                "有行被截斷或交錯：{text:?}"
            );
        }
        assert!(
            std::fs::metadata(&p).unwrap().len() <= 2000 + 64,
            "現行檔要有界"
        );
        // 有鎖時，`.1` 只會收到「已經超過上限」的檔案；沒鎖時第二個執行緒可能把剛建好的小檔改名蓋上去，
        // 真正的舊一代就不見了。
        assert!(
            std::fs::metadata(rotated_path(&p)).unwrap().len() > 2000,
            "`.1` 應該是一份完整超過上限的舊檔"
        );
    }
}
