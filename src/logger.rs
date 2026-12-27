//! 活动日志：写标准输出 + $VAR/activity.log（超过 2MB 轮转为 .1），支持清空与尾部读取。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use chrono::Local;

use crate::paths::Paths;

fn rotated_path(log_file: &Path) -> PathBuf {
    PathBuf::from(format!("{}.1", log_file.display()))
}

pub fn append_log(paths: &Paths, level: &str, msg: &str) {
    // 输出到标准输出（由 cmd/main 重定向到 service.log）
    let line = format!(
        "[{}] [{}] {}",
        Local::now().format("%Y-%m-%dT%H:%M:%S"),
        level,
        msg
    );
    {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
    // 同时写入活动日志（界面展示）
    if paths.log_file.as_os_str().is_empty() {
        return;
    }
    if let Some(dir) = paths.log_file.parent() {
        let _ = crate::util::create_dir_0700(dir);
    }
    // 简单轮转
    if let Ok(st) = std::fs::metadata(&paths.log_file) {
        if st.len() > 2 * 1024 * 1024 {
            let _ = std::fs::rename(&paths.log_file, rotated_path(&paths.log_file));
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(&paths.log_file) {
        let _ = writeln!(f, "{line}");
    }
}

/// 清空活动日志（含轮转出的 .1 旧文件）。不影响任何备份文件。
pub fn clear_logs(paths: &Paths) -> std::io::Result<()> {
    if paths.log_file.as_os_str().is_empty() {
        return Ok(());
    }
    match OpenOptions::new().write(true).open(&paths.log_file) {
        Ok(f) => {
            f.set_len(0)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let _ = std::fs::remove_file(rotated_path(&paths.log_file));
    Ok(())
}

/// 返回最近 n 行日志，新的在前（与原版 tailLogs 一致：只读文件末尾 64KB）。
pub fn tail_logs(paths: &Paths, n: usize) -> Vec<String> {
    if paths.log_file.as_os_str().is_empty() {
        return Vec::new();
    }
    let Ok(mut f) = File::open(&paths.log_file) else {
        return Vec::new();
    };
    let Ok(st) = f.metadata() else {
        return Vec::new();
    };
    const MAX_BYTES: u64 = 64 * 1024;
    let size = st.len();
    let off = size.saturating_sub(MAX_BYTES);
    let mut buf = vec![0u8; (size - off) as usize];
    if f.seek(SeekFrom::Start(off)).is_err() {
        return Vec::new();
    }
    let mut read_total = 0usize;
    while read_total < buf.len() {
        match f.read(&mut buf[read_total..]) {
            Ok(0) => break,
            Ok(k) => read_total += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Vec::new(),
        }
    }
    buf.truncate(read_total);
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if off > 0 {
        // 丢弃被截断的首行
        match text.find('\n') {
            Some(i) => text = text[i + 1..].to_string(),
            None => return Vec::new(),
        }
    }
    let trimmed = text.trim_end_matches('\n');
    if trimmed.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].iter().rev().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paths(root: &Path) -> Paths {
        let paths = Paths::for_tests(root);
        crate::paths::ensure_dirs(&paths);
        paths
    }

    #[test]
    fn append_tail_and_clear() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(tmp.path());
        append_log(&paths, "INFO", "第一条");
        append_log(&paths, "WARN", "第二条");
        append_log(&paths, "ERROR", "第三条");
        let lines = tail_logs(&paths, 2);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("[ERROR] 第三条"));
        assert!(lines[1].contains("[WARN] 第二条"));
        // 全部
        assert_eq!(tail_logs(&paths, 300).len(), 3);
        clear_logs(&paths).unwrap();
        assert!(tail_logs(&paths, 300).is_empty());
        // 日志文件不存在时清空也不报错
        let tmp2 = tempfile::tempdir().unwrap();
        let paths2 = Paths::for_tests(tmp2.path());
        clear_logs(&paths2).unwrap();
    }

    #[test]
    fn tail_reads_only_last_64k() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(tmp.path());
        // 写一个超过 64KB 的日志
        let mut big = String::new();
        for i in 0..3000 {
            big.push_str(&format!(
                "[2026-01-01T00:00:00] [INFO] line-{i:05} 填充填充填充填充\n"
            ));
        }
        std::fs::write(&paths.log_file, big).unwrap();
        let lines = tail_logs(&paths, 5);
        assert_eq!(lines.len(), 5);
        assert!(lines[0].contains("line-02999"));
        assert!(lines[4].contains("line-02995"));
    }

    #[test]
    fn log_rotates_over_2mb() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = test_paths(tmp.path());
        let huge = vec![b'x'; 2 * 1024 * 1024 + 10];
        std::fs::write(&paths.log_file, &huge).unwrap();
        append_log(&paths, "INFO", "轮转后的新行");
        assert!(paths.log_file.exists());
        let rotated = rotated_path(&paths.log_file);
        assert!(rotated.exists());
        assert!(std::fs::metadata(&rotated).unwrap().len() > 2 * 1024 * 1024);
        let lines = tail_logs(&paths, 10);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("轮转后的新行"));
    }
}
