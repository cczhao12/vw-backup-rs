//! 外部命令调用、工具检测、Vaultwarden 容器快照与 SQLite 快照校验（对应原版 backup.go）。

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Serialize;
use tokio::process::Command;

use crate::app::{App, ToolCache};
use crate::config::Config;
use crate::util::{posix_base, posix_clean, posix_join};

/// 备份包内需要收集的文件/目录（相对数据目录）
const OPTIONAL_ENTRIES: [&str; 6] = [
    "attachments",
    "sends",
    "config.json",
    "rsa_key.pem",
    "rsa_key.der",
    "rsa_key.pub.der",
];

/// 备份文件名格式：vw-YYYYMMDD-HHMMSS.tar.gz.enc
pub fn backup_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^vw-[0-9]{8}-[0-9]{6}\.tar\.gz\.enc$").unwrap())
}

/// 容器内快照文件名格式：db_xxx.sqlite3（防注入）
fn db_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^db_[0-9A-Za-z_.-]+\.sqlite3$").unwrap())
}

/// 容器内数据目录只接受简单绝对路径（拼进 sh -c 时防注入）
fn simple_abs_dir_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/[A-Za-z0-9_./-]+$").unwrap())
}

// ---------- 外部命令 ----------

/// 外部命令执行结果。`text` 为 stdout+stderr 合并文本（对应原版 execCmd 的输出）。
#[derive(Debug, Clone, Default)]
pub struct CmdOutput {
    pub text: String,
    pub stdout: String,
    #[cfg_attr(feature = "lite", allow(dead_code))]
    pub ok: bool,
    /// 失败原因（退出码 / 启动失败 / 超时），成功时为 None
    pub err: Option<String>,
}

/// 执行外部命令（无超时），返回合并输出。
pub async fn exec_cmd<S: AsRef<OsStr>>(program: &str, args: &[S]) -> CmdOutput {
    exec_cmd_timeout(program, args, None).await
}

/// 执行外部命令（可设超时；超时或 future 被丢弃时子进程会被杀掉）。
pub async fn exec_cmd_timeout<S: AsRef<OsStr>>(
    program: &str,
    args: &[S],
    timeout: Option<Duration>,
) -> CmdOutput {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let fut = cmd.output();
    let res = match timeout {
        Some(d) => match tokio::time::timeout(d, fut).await {
            Ok(r) => r,
            Err(_) => {
                let msg = format!("{program} 执行超时");
                return CmdOutput {
                    text: msg.clone(),
                    stdout: String::new(),
                    ok: false,
                    err: Some(msg),
                };
            }
        },
        None => fut.await,
    };
    match res {
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&o.stderr).into_owned();
            let mut text = stdout.clone();
            text.push_str(&stderr);
            let ok = o.status.success();
            let err = if ok {
                None
            } else {
                Some(match o.status.code() {
                    Some(c) => format!("exit status {c}"),
                    None => "进程被信号终止".to_string(),
                })
            };
            CmdOutput {
                text,
                stdout,
                ok,
                err,
            }
        }
        Err(e) => CmdOutput {
            text: e.to_string(),
            stdout: String::new(),
            ok: false,
            err: Some(e.to_string()),
        },
    }
}

// ---------- 工具检测 ----------

#[derive(Debug, Clone, Serialize, Default)]
pub struct ToolInfo {
    pub path: String,
    pub version: String,
}

/// 在 PATH 中查找可执行文件（Unix 检查可执行位；Windows 追加 PATHEXT 扩展名）。
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let cand = dir.join(name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(m) = std::fs::metadata(&cand) {
                if m.is_file() && m.permissions().mode() & 0o111 != 0 {
                    return Some(cand);
                }
            }
        }
        #[cfg(not(unix))]
        {
            if cand.is_file() {
                return Some(cand);
            }
            let exts =
                std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
            for ext in exts.split(';').filter(|s| !s.is_empty()) {
                let mut os = cand.clone().into_os_string();
                os.push(ext.to_ascii_lowercase());
                let p = PathBuf::from(os);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

async fn probe_version(name: &str, args: &[&str], first_line: bool) -> String {
    let out = exec_cmd_timeout(name, args, Some(Duration::from_secs(8))).await;
    if out.err.is_some() {
        return String::new();
    }
    let text = out.stdout.trim().to_string();
    if first_line {
        text.lines().next().unwrap_or("").trim().to_string()
    } else {
        text
    }
}

/// 检测依赖工具（docker / openssl / [rclone] / tar / python3 / sqlite3）的路径与版本。
pub async fn check_tools() -> BTreeMap<String, ToolInfo> {
    let mut names: Vec<&str> = vec!["docker", "openssl"];
    names.extend(crate::cloud::optional_tool_names());
    names.extend(["tar", "python3", "sqlite3"]);
    let mut out = BTreeMap::new();
    for name in names {
        let Some(path) = find_in_path(name) else {
            out.insert(
                name.to_string(),
                ToolInfo {
                    path: String::new(),
                    version: String::new(),
                },
            );
            continue;
        };
        // 各工具版本参数不同，只做轻量探测
        let ver = match name {
            "docker" => {
                probe_version(name, &["version", "--format", "{{.Server.Version}}"], false).await
            }
            "openssl" => probe_version(name, &["version"], false).await,
            "tar" => probe_version(name, &["--version"], true).await,
            "python3" => probe_version(name, &["--version"], false).await,
            "sqlite3" => probe_version(name, &["--version"], false).await,
            #[cfg(not(feature = "lite"))]
            "rclone" => probe_version(name, &["version"], true).await,
            _ => String::new(),
        };
        out.insert(
            name.to_string(),
            ToolInfo {
                path: path.display().to_string(),
                version: ver,
            },
        );
    }
    out
}

/// 工具检测缓存：避免界面每 4 秒轮询都 exec docker/openssl/rclone 等进程（60 秒 TTL）。
pub async fn check_tools_cached(app: &App) -> BTreeMap<String, ToolInfo> {
    let mut guard = app.tool_cache.lock().await;
    if let Some(cache) = guard.as_ref() {
        if cache.at.elapsed() < Duration::from_secs(60) {
            return cache.data.clone();
        }
    }
    let data = check_tools().await;
    *guard = Some(ToolCache {
        at: Instant::now(),
        data: data.clone(),
    });
    data
}

// ---------- 快照 ----------

fn docker_cp_args(cfg: &Config, src_in_container: &str, dst_local: &Path) -> Vec<String> {
    vec![
        "cp".to_string(),
        format!("{}:{}", cfg.container, src_in_container),
        dst_local.to_string_lossy().into_owned(),
    ]
}

/// 通过容器内置 `/vaultwarden backup` 生成一致性数据库快照。
/// 返回本机临时文件路径（位于调用方的 work_dir 内，由调用方清理）。
pub async fn snapshot_db(app: &App, cfg: &Config, work_dir: &Path) -> Result<PathBuf, String> {
    if cfg.container.trim().is_empty() {
        return Err("未配置 Vaultwarden 容器名".to_string());
    }

    // 确认容器在运行
    let ps = exec_cmd(
        "docker",
        &[
            "inspect",
            "-f",
            "{{.State.Running}}",
            cfg.container.as_str(),
        ],
    )
    .await;
    if let Some(e) = ps.err {
        return Err(format!("容器 {} 不存在或不可访问: {}", cfg.container, e));
    }
    if ps.stdout.trim() != "true" {
        return Err(format!("容器 {} 未在运行", cfg.container));
    }

    // 先清掉容器内残留的旧快照（异常中断/手动探测留下的 db_*.sqlite3，超过 2 小时）
    cleanup_stale_container_backups(app, cfg).await;

    // 记录执行前容器内 data 目录已有的 db_*.sqlite3，用于识别本次产物
    let before = list_container_backups(cfg).await;

    let out = exec_cmd(
        "docker",
        &["exec", cfg.container.as_str(), "/vaultwarden", "backup"],
    )
    .await;
    if let Some(e) = out.err {
        return Err(format!(
            "vaultwarden backup 失败: {}: {}",
            e,
            out.text.trim()
        ));
    }

    // 从输出里拿文件名，例如：
    // Backup to 'data/db_20261217_120342.sqlite3' was successful
    let re = Regex::new(r"Backup to '([^']+)'").unwrap();
    let mut base = String::new();
    if let Some(caps) = re.captures(&out.text) {
        base = posix_base(&caps[1]);
    }
    if base.is_empty() {
        // 退化：对比前后文件列表找新增
        let after = list_container_backups(cfg).await;
        for f in after {
            if !before.contains(&f) {
                base = f;
                break;
            }
        }
    }
    if base.is_empty() {
        return Err(format!("未能识别备份产物: {}", out.text.trim()));
    }

    // 校验文件名合法性（防注入）
    if !db_file_re().is_match(&base) {
        return Err(format!("备份文件名异常: {base:?}"));
    }

    let src = posix_join(&cfg.container_data_dir, &base);
    let dst = work_dir.join("db.sqlite3");
    let cp = exec_cmd("docker", &docker_cp_args(cfg, &src, &dst)).await;
    if let Some(e) = cp.err {
        cleanup_container_backup(cfg, &base).await;
        return Err(format!("docker cp 失败: {e}"));
    }

    // 用完删掉容器内中间文件，避免堆积
    cleanup_container_backup(cfg, &base).await;

    match std::fs::metadata(&dst) {
        Ok(m) if m.len() > 0 => Ok(dst),
        _ => Err("快照文件为空".to_string()),
    }
}

async fn list_container_backups(cfg: &Config) -> BTreeSet<String> {
    let mut res = BTreeSet::new();
    let cmd = format!(
        "ls -1 {}/db_*.sqlite3 2>/dev/null",
        posix_clean(&cfg.container_data_dir)
    );
    let out = exec_cmd(
        "docker",
        &["exec", cfg.container.as_str(), "sh", "-c", cmd.as_str()],
    )
    .await;
    if out.err.is_some() {
        return res;
    }
    for ln in out.stdout.lines() {
        let ln = ln.trim();
        if !ln.is_empty() {
            res.insert(posix_base(ln));
        }
    }
    res
}

/// 清理容器 data 目录中超过 2 小时的 db_*.sqlite3（Vaultwarden backup 的中间产物）。
async fn cleanup_stale_container_backups(app: &App, cfg: &Config) {
    let dir = posix_clean(&cfg.container_data_dir);
    if !simple_abs_dir_re().is_match(&dir) || dir.contains("..") {
        return;
    }
    let cmd = format!(
        "find {dir} -maxdepth 1 -type f -name 'db_*.sqlite3' -mmin +120 -print -delete 2>/dev/null"
    );
    let out = exec_cmd_timeout(
        "docker",
        &["exec", cfg.container.as_str(), "sh", "-c", cmd.as_str()],
        Some(Duration::from_secs(15)),
    )
    .await;
    if out.err.is_none() && !out.text.trim().is_empty() {
        let files: Vec<&str> = out.text.split_whitespace().collect();
        app.log_info(&format!("已清理容器内残留的旧快照: {}", files.join(", ")));
    }
}

async fn cleanup_container_backup(cfg: &Config, base: &str) {
    let path = posix_join(&cfg.container_data_dir, base);
    let _ = exec_cmd_timeout(
        "docker",
        &["exec", cfg.container.as_str(), "rm", "-f", path.as_str()],
        Some(Duration::from_secs(15)),
    )
    .await;
}

// ---------- 校验 ----------

const VALIDATE_SCRIPT: &str = r#"
import sqlite3, sys
db = sys.argv[1]
c = sqlite3.connect("file:" + db + "?mode=ro", uri=True)
print("INTEGRITY:" + str(c.execute("PRAGMA integrity_check").fetchone()[0]))
print("CIPHERS:" + str(c.execute("select count(*) from ciphers").fetchone()[0]))
print("USERS:" + str(c.execute("select count(*) from users").fetchone()[0]))
"#;

/// 用 python3 的 sqlite3 模块检查快照完整性并返回 (条目数, 用户数, integrity)。
pub async fn validate_snapshot(db_path: &Path) -> Result<(i64, i64, String), String> {
    let db_arg = crate::util::slash_path(db_path);
    let out = exec_cmd("python3", &["-c", VALIDATE_SCRIPT, db_arg.as_str()]).await;
    if let Some(e) = out.err {
        return Err(format!("sqlite3 模块校验失败: {}: {}", e, out.text.trim()));
    }
    let mut ciphers = 0i64;
    let mut users = 0i64;
    let mut integrity = String::new();
    for ln in out.text.lines() {
        let ln = ln.trim();
        if let Some(v) = ln.strip_prefix("INTEGRITY:") {
            integrity = v.to_string();
        } else if let Some(v) = ln.strip_prefix("CIPHERS:") {
            ciphers = v.parse().unwrap_or(0);
        } else if let Some(v) = ln.strip_prefix("USERS:") {
            users = v.parse().unwrap_or(0);
        }
    }
    if integrity.is_empty() {
        return Err(format!("无法读取完整性结果: {}", out.text.trim()));
    }
    if !integrity.eq_ignore_ascii_case("ok") {
        return Err(format!("完整性检查未通过: {integrity}"));
    }
    Ok((ciphers, users, integrity))
}

// ---------- 收集附件/配置 ----------

/// 把容器数据目录里的可选文件/目录复制到暂存目录，返回实际收集到的条目名。
pub async fn collect_data_files(cfg: &Config, work_dir: &Path) -> Vec<String> {
    let mut got = Vec::new();
    for name in OPTIONAL_ENTRIES {
        let src = posix_join(&cfg.container_data_dir, name);
        let dst = work_dir.join(name);
        let out = exec_cmd("docker", &docker_cp_args(cfg, &src, &dst)).await;
        if out.err.is_none() {
            got.push(name.to_string());
        }
        // 不存在属于正常情况（例如从未创建过附件 / 未设置 admin token）
    }
    got
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_filename_regex_is_ascii_strict() {
        let re = backup_file_re();
        assert!(re.is_match("vw-20261217-120342.tar.gz.enc"));
        assert!(!re.is_match("vw-20261217-120342.tar.gz"));
        assert!(!re.is_match("vw-2026121-120342.tar.gz.enc"));
        assert!(!re.is_match("../vw-20261217-120342.tar.gz.enc"));
        assert!(!re.is_match("vw-２０２６１２17-120342.tar.gz.enc"));
        assert!(!re.is_match("xvw-20261217-120342.tar.gz.enc"));
    }

    #[test]
    fn db_filename_regex_blocks_injection() {
        let re = db_file_re();
        assert!(re.is_match("db_20261217_120342.sqlite3"));
        assert!(!re.is_match("db_a;rm -rf /.sqlite3"));
        assert!(!re.is_match("../db_x.sqlite3"));
        assert!(!re.is_match("db_x.sqlite3.bak"));
    }

    #[test]
    fn simple_abs_dir_regex() {
        let re = simple_abs_dir_re();
        assert!(re.is_match("/data"));
        assert!(re.is_match("/var/lib/vw_data"));
        assert!(!re.is_match("/data; rm -rf /"));
        assert!(!re.is_match("data"));
        assert!(!re.is_match("/data $(id)"));
    }

    #[test]
    fn parse_backup_output_variants() {
        let re = Regex::new(r"Backup to '([^']+)'").unwrap();
        let out = "Backup to 'data/db_20261217_120342.sqlite3' was successful\n";
        let caps = re.captures(out).unwrap();
        assert_eq!(posix_base(&caps[1]), "db_20261217_120342.sqlite3");
        let out2 = "Backup to '/data/db_1.sqlite3' ok";
        assert_eq!(posix_base(&re.captures(out2).unwrap()[1]), "db_1.sqlite3");
    }

    #[test]
    fn parse_validate_script_output() {
        // 与 validate_snapshot 相同的解析逻辑
        let text = "INTEGRITY:ok\nCIPHERS:42\nUSERS:3\n";
        let (mut ciphers, mut users, mut integrity) = (0i64, 0i64, String::new());
        for ln in text.lines() {
            let ln = ln.trim();
            if let Some(v) = ln.strip_prefix("INTEGRITY:") {
                integrity = v.to_string();
            } else if let Some(v) = ln.strip_prefix("CIPHERS:") {
                ciphers = v.parse().unwrap_or(0);
            } else if let Some(v) = ln.strip_prefix("USERS:") {
                users = v.parse().unwrap_or(0);
            }
        }
        assert_eq!(integrity, "ok");
        assert_eq!(ciphers, 42);
        assert_eq!(users, 3);
    }

    #[tokio::test]
    async fn exec_cmd_reports_success_and_failure() {
        // 用一个肯定存在的小工具做冒烟测试（Rust 测试环境在 Windows/Linux 都有 cmd/sh）
        #[cfg(windows)]
        let (ok_out, fail_out) = (
            exec_cmd("cmd", &["/C", "echo hello"]).await,
            exec_cmd("cmd", &["/C", "echo boom 1>&2 & exit 3"]).await,
        );
        #[cfg(unix)]
        let (ok_out, fail_out) = (
            exec_cmd("sh", &["-c", "echo hello"]).await,
            exec_cmd("sh", &["-c", "echo boom 1>&2; exit 3"]).await,
        );
        assert!(ok_out.ok, "{:?}", ok_out);
        assert!(ok_out.text.contains("hello"));
        assert!(!fail_out.ok);
        assert_eq!(fail_out.err.as_deref(), Some("exit status 3"));
        assert!(fail_out.text.contains("boom"));
        // 不存在的命令
        let missing = exec_cmd("definitely-not-a-real-command-xyz", &[] as &[&str]).await;
        assert!(!missing.ok);
        assert!(missing.err.is_some());
    }

    #[tokio::test]
    async fn exec_cmd_timeout_kills_child() {
        #[cfg(windows)]
        let r = exec_cmd_timeout(
            "cmd",
            &["/C", "ping -n 10 127.0.0.1 >NUL"],
            Some(Duration::from_millis(300)),
        )
        .await;
        #[cfg(unix)]
        let r = exec_cmd_timeout("sh", &["-c", "sleep 10"], Some(Duration::from_millis(300))).await;
        assert!(!r.ok);
        assert!(r.err.as_deref().unwrap_or("").contains("超时"));
    }
}
