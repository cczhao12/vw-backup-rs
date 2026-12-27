//! 小工具函数：文件权限、时间格式、路径处理。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, SecondsFormat};

/// 以 0600 权限写入文件（覆盖写）。
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(data)?;
    f.flush()
}

/// 创建目录（含父目录）；新建的末级目录在 Unix 上收紧为 0700（与原版 MkdirAll(0700) 一致）。
pub fn create_dir_0700(path: &Path) -> std::io::Result<()> {
    let existed = path.exists();
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = existed;
    Ok(())
}

/// Unix 上收紧文件权限为 0600（其他平台无操作）。
#[cfg_attr(not(unix), allow(dead_code))]
pub fn set_file_0600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// 当前本地时间的 RFC3339 字符串（秒精度，带时区偏移），与 Go time.RFC3339 一致。
pub fn now_rfc3339() -> String {
    Local::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// 把 SystemTime 格式化为本地时区的 RFC3339 字符串。
pub fn system_time_to_rfc3339(t: std::time::SystemTime) -> String {
    let dt: DateTime<Local> = t.into();
    dt.to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// 备份文件名时间戳：YYYYMMDD-HHMMSS（本地时间）。
pub fn now_stamp() -> String {
    Local::now().format("%Y%m%d-%H%M%S").to_string()
}

/// 把路径转成带 `/` 分隔的字符串（python3 的 file: URI 在 Windows 上也要求正斜杠）。
pub fn slash_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// 类似 Go filepath.Clean 的简单规整：去掉末尾分隔符。保留根路径。
pub fn clean_local_dir(s: &str) -> PathBuf {
    let t = s.trim();
    if t.is_empty() {
        return PathBuf::new();
    }
    #[cfg(unix)]
    {
        PathBuf::from(posix_clean(t))
    }
    #[cfg(not(unix))]
    {
        let trimmed = t.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            PathBuf::from(t)
        } else if trimmed.ends_with(':') {
            PathBuf::from(format!("{trimmed}\\"))
        } else {
            PathBuf::from(trimmed)
        }
    }
}

/// POSIX 路径规整（等价于 Linux 上的 filepath.Clean）。
pub fn posix_clean(p: &str) -> String {
    let abs = p.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                    } else if !abs {
                        parts.push("..");
                    }
                } else if !abs {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let joined = parts.join("/");
    if abs {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// POSIX 路径拼接（用于容器内路径，避免 Windows 上出现反斜杠）。
pub fn posix_join(dir: &str, name: &str) -> String {
    let d = posix_clean(dir);
    if d == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", d.trim_end_matches('/'), name)
    }
}

/// POSIX 路径取文件名部分。
pub fn posix_base(p: &str) -> String {
    let trimmed = p.trim_end_matches('/');
    match trimmed.rsplit('/').next() {
        Some(s) => s.to_string(),
        None => trimmed.to_string(),
    }
}

/// 按字符（rune）截断，超长时追加省略号。
#[cfg_attr(feature = "lite", allow(dead_code))]
pub fn truncate_chars(s: &str, max: usize, ellipsis: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        let mut out: String = chars[..max].iter().collect();
        out.push_str(ellipsis);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_clean_matches_go_filepath_clean() {
        assert_eq!(posix_clean("/data"), "/data");
        assert_eq!(posix_clean("/data/"), "/data");
        assert_eq!(posix_clean("//data//attachments/"), "/data/attachments");
        assert_eq!(posix_clean("/"), "/");
        assert_eq!(posix_clean("."), ".");
        assert_eq!(posix_clean("/data/../etc"), "/etc");
        assert_eq!(posix_clean("a/b/../c"), "a/c");
    }

    #[test]
    fn posix_join_and_base() {
        assert_eq!(posix_join("/data", "db_1.sqlite3"), "/data/db_1.sqlite3");
        assert_eq!(posix_join("/data/", "attachments"), "/data/attachments");
        assert_eq!(posix_join("/", "x"), "/x");
        assert_eq!(
            posix_base("data/db_20261217_120342.sqlite3"),
            "db_20261217_120342.sqlite3"
        );
        assert_eq!(posix_base("/a/b/c/"), "c");
    }

    #[test]
    fn truncate_by_chars() {
        assert_eq!(truncate_chars("abcdef", 3, "…"), "abc…");
        assert_eq!(truncate_chars("abc", 3, "…"), "abc");
        assert_eq!(truncate_chars("备份失败的原因很长", 4, "…"), "备份失败…");
    }
}
