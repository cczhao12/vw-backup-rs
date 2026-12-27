//! 备份 / 恢复演练 / 本地清单与清理（对应原版 engine.go）。

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};

use crate::app::{App, RunGuard};
use crate::archive::{extract_tar_gz, tar_gz_dir};
use crate::backup::{backup_file_re, collect_data_files, snapshot_db, validate_snapshot};
use crate::config::{get_passphrase, load_config, local_dir_path, save_config, Config};
use crate::crypto::{decrypt_file, encrypt_file};
use crate::util::{now_rfc3339, now_stamp, system_time_to_rfc3339};

/// 本地备份文件
#[derive(Debug, Clone, Serialize)]
pub struct LocalFile {
    pub name: String,
    pub bytes: u64,
    pub mtime: String,
}

/// 列出本地备份目录中的备份包（按时间倒序）。
pub fn list_local(paths: &crate::paths::Paths, cfg: &Config) -> Vec<LocalFile> {
    let dir = local_dir_path(paths, cfg);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !backup_file_re().is_match(&name) {
            continue;
        }
        let Ok(meta) = e.metadata() else {
            continue;
        };
        if meta.is_dir() {
            continue;
        }
        let mtime = meta
            .modified()
            .map(system_time_to_rfc3339)
            .unwrap_or_default();
        out.push(LocalFile {
            name,
            bytes: meta.len(),
            mtime,
        });
    }
    out.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    out
}

/// 失败收尾：记录日志、更新配置里的失败状态、发失败通知（完整版且配置了 Bark URL 时）。
async fn record_failure(app: &Arc<App>, cfg: &mut Config, msg: &str) {
    app.log_error(msg);
    cfg.last_run_at = now_rfc3339();
    cfg.last_status = "failed".to_string();
    cfg.last_message = msg.to_string();
    let _ = save_config(&app.paths, cfg);
    crate::cloud::notify_failure(app, cfg, msg);
}

/// 执行一次完整备份。
pub async fn run_backup(app: &Arc<App>) -> Result<Value, String> {
    if !app.state.begin() {
        return Err("已有备份任务在运行".to_string());
    }
    let _guard = RunGuard(&app.state);

    let mut cfg = load_config(&app.paths);
    let pass = get_passphrase(&app.paths).map_err(|e| format!("无法读取加密口令: {e}"))?;

    // 整体 30 分钟超时（原版用 context.WithTimeout 作用于所有外部命令）
    let result = tokio::time::timeout(
        Duration::from_secs(30 * 60),
        run_backup_steps(app, &mut cfg, &pass),
    )
    .await;
    let err_msg = match result {
        Ok(Ok(v)) => return Ok(v),
        Ok(Err(msg)) => msg,
        Err(_) => "备份超时（超过 30 分钟）".to_string(),
    };
    record_failure(app, &mut cfg, &err_msg).await;
    Err(err_msg)
}

async fn run_backup_steps(app: &Arc<App>, cfg: &mut Config, pass: &str) -> Result<Value, String> {
    let work_dir = tempfile::Builder::new()
        .prefix("vwbk-work-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let out_dir = tempfile::Builder::new()
        .prefix("vwbk-out-")
        .tempdir()
        .map_err(|e| e.to_string())?;

    // 1. 数据库一致性快照
    app.state.set("生成数据库快照", 10);
    app.log_info("开始备份：请求 Vaultwarden 内置 backup 生成快照");
    let db_path = snapshot_db(app, cfg, work_dir.path())
        .await
        .map_err(|e| format!("快照失败: {e}"))?;

    // 2. 完整性校验
    app.state.set("校验快照", 30);
    let (ciphers, users, integrity) = validate_snapshot(&db_path)
        .await
        .map_err(|e| format!("快照校验失败: {e}"))?;
    app.log_info(&format!(
        "快照校验通过：integrity={integrity}，条目数={ciphers}，用户数={users}"
    ));

    // 3. 收集附件/配置
    app.state.set("收集附件与配置", 45);
    let got = collect_data_files(cfg, work_dir.path()).await;
    app.log_info(&format!("已收集：{}", got.join(", ")));

    // 4. 打包（tar 输出必须放在 work_dir 之外，否则会把自己打进包内）
    app.state.set("打包", 60);
    let out_name = format!("vw-{}.tar.gz.enc", now_stamp());
    let out_file = out_dir.path().join(&out_name);
    let tar_file = out_dir.path().join("payload.tar.gz");
    tar_gz_dir(work_dir.path(), &tar_file).map_err(|e| format!("打包失败: {e}"))?;

    // 5. 加密（纯 Rust AES-256-CBC + PBKDF2，与 openssl enc 格式字节兼容）
    app.state.set("加密", 70);
    encrypt_file(&tar_file, &out_file, pass).map_err(|e| format!("加密失败: {e}"))?;
    let bytes = match std::fs::metadata(&out_file) {
        Ok(m) if m.len() > 0 => m.len() as i64,
        _ => return Err("加密产物为空".to_string()),
    };
    app.log_info(&format!("加密包完成：{out_name}（{bytes} 字节）"));

    // 6. 云端上传并校验（Lite 版为空实现，不包含任何云端代码）
    crate::cloud::cloud_upload(app, cfg, &out_file, &out_name, bytes).await?;

    // 7. 本地留副本（目录可配置；用于再接一层飞牛备份→百度网盘）
    let l_dir = local_dir_path(&app.paths, cfg);
    if std::fs::create_dir_all(&l_dir).is_ok() {
        let _ = std::fs::copy(&out_file, l_dir.join(&out_name));
    }

    // 8. 清理旧备份
    app.state.set("清理旧备份", 97);
    if let Err(e) = crate::cloud::cloud_prune(app, cfg).await {
        app.log_warn(&format!("云端清理失败: {e}"));
    }
    prune_local(&app.paths, cfg, cfg.keep_local);

    app.log_info("===== 备份成功 =====");
    cfg.last_run_at = now_rfc3339();
    cfg.last_status = "success".to_string();
    cfg.last_message = format!("成功，{ciphers} 个条目，打包 {bytes} 字节");
    cfg.last_file = out_name.clone();
    cfg.last_bytes = bytes;
    let _ = save_config(&app.paths, cfg);

    Ok(json!({
        "ok": true,
        "file": out_name,
        "bytes": bytes,
        "ciphers": ciphers,
        "users": users,
    }))
}

/// 按「本地保留份数」删除旧备份（list_local 已按时间倒序）。
pub fn prune_local(paths: &crate::paths::Paths, cfg: &Config, keep: i64) {
    if keep <= 0 {
        return;
    }
    let files = list_local(paths, cfg);
    if files.len() as i64 <= keep {
        return;
    }
    let dir = local_dir_path(paths, cfg);
    for f in &files[keep as usize..] {
        let _ = std::fs::remove_file(dir.join(&f.name));
    }
}

/// 恢复演练：取回指定备份包 → 解密 → 解包 → 校验 db.sqlite3（不动线上数据）。
pub async fn verify_backup(app: &Arc<App>, name: &str) -> Result<Value, String> {
    if !backup_file_re().is_match(name) {
        return Err("无效的备份文件名".to_string());
    }
    let cfg = load_config(&app.paths);
    let pass = get_passphrase(&app.paths).map_err(|e| e.to_string())?;
    let dir = tempfile::Builder::new()
        .prefix("vwbk-verify-")
        .tempdir()
        .map_err(|e| e.to_string())?;

    let fut = async {
        crate::cloud::fetch_for_verify(app, &cfg, name, dir.path()).await?;
        let enc = dir.path().join(name);
        let tar_path = dir.path().join("payload.tar.gz");
        decrypt_file(&enc, &tar_path, &pass).map_err(|e| format!("解密失败: {e}"))?;
        extract_tar_gz(&tar_path, dir.path())?;
        let db = dir.path().join("db.sqlite3");
        if !db.exists() {
            return Err("解密包中没有 db.sqlite3".to_string());
        }
        let (ciphers, users, integrity) = validate_snapshot(&db).await?;
        let attachments = dir.path().join("attachments").exists();
        Ok(json!({
            "ok": integrity.eq_ignore_ascii_case("ok"),
            "integrity": integrity,
            "ciphers": ciphers,
            "users": users,
            "attachments": attachments,
        }))
    };
    match tokio::time::timeout(Duration::from_secs(20 * 60), fut).await {
        Ok(r) => r,
        Err(_) => Err("恢复演练超时（超过 20 分钟）".to_string()),
    }
}
