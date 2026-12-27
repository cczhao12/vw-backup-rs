//! 配置读写与备份口令管理（对应原版 config.go）。

use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::cloud::CloudFields;
use crate::paths::Paths;
use crate::util::{clean_local_dir, create_dir_0700, write_private};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    pub container: String,
    pub container_data_dir: String,

    /// 本地保留份数
    pub keep_local: i64,
    /// 云端保留份数（仅完整版生效）
    pub keep_remote: i64,

    /// 本地备份目录；留空表示默认 $TRIM_PKGVAR/backups
    pub local_dir: String,

    pub schedule_enabled: bool,
    /// daily | weekly | monthly
    pub schedule_freq: String,
    /// weekly: 1-7（周一~周日）；monthly: 1-31
    pub schedule_day: i64,
    /// HH:MM（24 小时制）
    pub schedule_time: String,

    pub last_run_at: String,
    pub last_status: String,
    pub last_message: String,
    pub last_file: String,
    pub last_bytes: i64,

    /// 完整版：R2 / rclone / Bark 字段；Lite 版为空结构（JSON 中不出现这些字段）
    #[serde(flatten)]
    pub cloud: CloudFields,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            container: "vaultwarden".to_string(),
            container_data_dir: "/data".to_string(),
            keep_local: 30,
            keep_remote: 30,
            local_dir: String::new(),
            schedule_enabled: true,
            schedule_freq: "daily".to_string(),
            schedule_day: 1,
            schedule_time: "03:00".to_string(),
            last_run_at: String::new(),
            last_status: String::new(),
            last_message: String::new(),
            last_file: String::new(),
            last_bytes: 0,
            cloud: CloudFields::default(),
        }
    }
}

/// 读取配置：默认值 → 覆盖 config.json → 应用云端默认值 → 逐项兜底。
pub fn load_config(paths: &Paths) -> Config {
    let mut c = Config::default();
    if let Ok(b) = fs::read(&paths.cfg_file) {
        if let Ok(parsed) = serde_json::from_slice::<Config>(&b) {
            c = parsed;
        }
    }
    crate::cloud::apply_cloud_defaults(&mut c);
    if c.container.is_empty() {
        c.container = "vaultwarden".to_string();
    }
    if c.container_data_dir.is_empty() {
        c.container_data_dir = "/data".to_string();
    }
    if c.keep_local <= 0 {
        c.keep_local = 30;
    }
    if c.keep_remote <= 0 {
        c.keep_remote = 30;
    }
    if c.schedule_freq != "weekly" && c.schedule_freq != "monthly" {
        c.schedule_freq = "daily".to_string();
    }
    if c.schedule_day < 1 {
        c.schedule_day = 1;
    }
    if c.schedule_freq == "weekly" && c.schedule_day > 7 {
        c.schedule_day = 7;
    }
    if c.schedule_freq == "monthly" && c.schedule_day > 31 {
        c.schedule_day = 31;
    }
    let tb = c.schedule_time.as_bytes();
    if tb.len() != 5 || tb[2] != b':' {
        c.schedule_time = "03:00".to_string();
    }
    c
}

/// 原子写入配置：先写 config.json.tmp（0600），再 rename 覆盖。
pub fn save_config(paths: &Paths, c: &Config) -> std::io::Result<()> {
    let b = serde_json::to_vec_pretty(c).map_err(std::io::Error::other)?;
    let tmp = PathBuf::from(format!("{}.tmp", paths.cfg_file.display()));
    if let Some(dir) = tmp.parent() {
        let _ = create_dir_0700(dir);
    }
    write_private(&tmp, &b)?;
    fs::rename(&tmp, &paths.cfg_file)
}

// ---- 备份密码（用于加密备份包，与 Vaultwarden 主密码无关）----

/// 读取加密口令；不存在或为空时首次自动生成 32 字节随机串（base64url 无填充，43 字符）。
pub fn get_passphrase(paths: &Paths) -> std::io::Result<String> {
    if let Ok(b) = fs::read(&paths.pass_file) {
        let s = String::from_utf8_lossy(&b).trim().to_string();
        if !s.is_empty() {
            return Ok(s);
        }
    }
    let mut buf = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    let s = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf);
    if let Some(dir) = paths.pass_file.parent() {
        let _ = create_dir_0700(dir);
    }
    write_private(&paths.pass_file, s.as_bytes())?;
    Ok(s)
}

/// 手动设置备份密码（只影响之后新建的备份）。
pub fn set_passphrase(paths: &Paths, p: &str) -> Result<(), String> {
    let p = p.trim();
    if p.chars().count() < 8 {
        return Err("备份密码至少 8 位".to_string());
    }
    if p.len() > 200 {
        return Err("备份密码过长（最多 200 字符）".to_string());
    }
    if p.contains('\r') || p.contains('\n') {
        return Err("备份密码不能包含换行".to_string());
    }
    if let Some(dir) = paths.pass_file.parent() {
        let _ = create_dir_0700(dir);
    }
    write_private(&paths.pass_file, p.as_bytes()).map_err(|e| e.to_string())
}

/// 本地备份目录：配置了 localDir 就用它，否则用默认的 $VAR/backups。
pub fn local_dir_path(paths: &Paths, c: &Config) -> PathBuf {
    let d = c.local_dir.trim();
    if d.is_empty() {
        paths.backup_dir.clone()
    } else {
        clean_local_dir(d)
    }
}

/// 判断某个路径是否存在（普通文件/目录均可）。
pub fn file_exists(p: &Path) -> bool {
    p.exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_normalization() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(tmp.path());
        let c = load_config(&paths);
        assert_eq!(c.container, "vaultwarden");
        assert_eq!(c.container_data_dir, "/data");
        assert_eq!(c.keep_local, 30);
        assert_eq!(c.keep_remote, 30);
        assert!(c.schedule_enabled);
        assert_eq!(c.schedule_freq, "daily");
        assert_eq!(c.schedule_day, 1);
        assert_eq!(c.schedule_time, "03:00");
        #[cfg(not(feature = "lite"))]
        {
            assert_eq!(c.cloud.remote, "r2");
            assert_eq!(c.cloud.bucket, "vw-backup");
        }
    }

    #[test]
    fn file_values_override_and_are_clamped() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(tmp.path());
        std::fs::create_dir_all(&paths.var_dir).unwrap();
        std::fs::write(
            &paths.cfg_file,
            r#"{"container":"","containerDataDir":"","keepLocal":0,"keepRemote":-5,
                "scheduleFreq":"weekly","scheduleDay":99,"scheduleTime":"3:00","localDir":" /x/y/ ","lastRunAt":"2026-12-17T03:00:00+08:00"}"#,
        )
        .unwrap();
        let c = load_config(&paths);
        assert_eq!(c.container, "vaultwarden");
        assert_eq!(c.container_data_dir, "/data");
        assert_eq!(c.keep_local, 30);
        assert_eq!(c.keep_remote, 30);
        assert_eq!(c.schedule_freq, "weekly");
        assert_eq!(c.schedule_day, 7);
        assert_eq!(c.schedule_time, "03:00");
        assert_eq!(c.last_run_at, "2026-12-17T03:00:00+08:00");
        assert_eq!(c.last_status, "");
        let dir = local_dir_path(&paths, &c);
        assert_eq!(dir, clean_local_dir("/x/y/"));
    }

    #[test]
    fn save_then_load_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(tmp.path());
        let mut c = load_config(&paths);
        c.container = "vw".into();
        c.keep_local = 7;
        c.schedule_freq = "monthly".into();
        c.schedule_day = 31;
        c.schedule_time = "23:30".into();
        c.local_dir = "/vol1/1000/backup/vw".into();
        c.last_status = "success".into();
        c.last_bytes = 123;
        save_config(&paths, &c).unwrap();
        let d = load_config(&paths);
        assert_eq!(d.container, "vw");
        assert_eq!(d.keep_local, 7);
        assert_eq!(d.schedule_freq, "monthly");
        assert_eq!(d.schedule_day, 31);
        assert_eq!(d.schedule_time, "23:30");
        assert_eq!(d.local_dir, "/vol1/1000/backup/vw");
        assert_eq!(d.last_status, "success");
        assert_eq!(d.last_bytes, 123);
        // 临时文件已被 rename 掉
        assert!(!PathBuf::from(format!("{}.tmp", paths.cfg_file.display())).exists());
    }

    #[cfg(not(feature = "lite"))]
    #[test]
    fn cloud_fields_are_flat_in_json() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(tmp.path());
        let mut c = load_config(&paths);
        c.cloud.account_id = "acc".into();
        c.cloud.secret_access_key = "sec".into();
        c.cloud.bark_url = "https://api.day.app/key".into();
        save_config(&paths, &c).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.cfg_file).unwrap()).unwrap();
        assert_eq!(raw["remote"], "r2");
        assert_eq!(raw["bucket"], "vw-backup");
        assert_eq!(raw["accountId"], "acc");
        assert_eq!(raw["secretAccessKey"], "sec");
        assert_eq!(raw["barkURL"], "https://api.day.app/key");
        assert!(raw.get("cloud").is_none());
        let d = load_config(&paths);
        assert_eq!(d.cloud.account_id, "acc");
        assert_eq!(d.cloud.bark_url, "https://api.day.app/key");
    }

    #[cfg(feature = "lite")]
    #[test]
    fn lite_json_has_no_cloud_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(tmp.path());
        let c = load_config(&paths);
        save_config(&paths, &c).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.cfg_file).unwrap()).unwrap();
        for k in [
            "remote",
            "bucket",
            "accountId",
            "accessKeyId",
            "secretAccessKey",
            "endpoint",
            "barkURL",
        ] {
            assert!(raw.get(k).is_none(), "lite 不应出现字段 {k}");
        }
        // 旧完整版配置里的云端字段在 lite 版读取时被忽略
        std::fs::write(
            &paths.cfg_file,
            r#"{"container":"vw","remote":"r2","bucket":"b","keepRemote":5,"secretAccessKey":"x"}"#,
        )
        .unwrap();
        let d = load_config(&paths);
        assert_eq!(d.container, "vw");
        assert_eq!(d.keep_remote, 5);
    }

    #[test]
    fn passphrase_generated_then_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(tmp.path());
        let p1 = get_passphrase(&paths).unwrap();
        assert_eq!(p1.len(), 43);
        assert!(p1
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        let p2 = get_passphrase(&paths).unwrap();
        assert_eq!(p1, p2);
        let on_disk = std::fs::read_to_string(&paths.pass_file).unwrap();
        assert_eq!(on_disk, p1);
    }

    #[test]
    fn set_passphrase_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(tmp.path());
        assert_eq!(
            set_passphrase(&paths, "1234567").unwrap_err(),
            "备份密码至少 8 位"
        );
        assert_eq!(
            set_passphrase(&paths, "  1234567  ").unwrap_err(),
            "备份密码至少 8 位"
        );
        assert_eq!(
            set_passphrase(&paths, "abcd\nefgh").unwrap_err(),
            "备份密码不能包含换行"
        );
        let long = "a".repeat(201);
        assert_eq!(
            set_passphrase(&paths, &long).unwrap_err(),
            "备份密码过长（最多 200 字符）"
        );
        set_passphrase(&paths, "  正确的密码123  ").unwrap();
        assert_eq!(get_passphrase(&paths).unwrap(), "正确的密码123");
        // 8 个汉字（24 字节）允许
        set_passphrase(&paths, "八个汉字密码测试").unwrap();
        assert_eq!(get_passphrase(&paths).unwrap(), "八个汉字密码测试");
    }

    #[test]
    fn broken_config_file_falls_back_to_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(tmp.path());
        std::fs::create_dir_all(&paths.var_dir).unwrap();
        std::fs::write(&paths.cfg_file, b"{not json").unwrap();
        let c = load_config(&paths);
        assert_eq!(c.container, "vaultwarden");
        assert_eq!(c.keep_local, 30);
    }
}
