//! 完整版云端逻辑（对应原版 cloud_on.go，`#[cfg(not(feature = "lite"))]`）：
//! Cloudflare R2（经系统 rclone CLI）+ 失败 Bark 通知（经系统 curl/wget）。
//!
//! 云端上传、列目录、清理、下载仍复用 NAS 上已有的 rclone，与原版行为一致；
//! 只是配置与调用参数由 Rust 重新实现。

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::app::App;
use crate::backup::{backup_file_re, exec_cmd_timeout, CmdOutput};
use crate::config::Config;
use crate::paths::Paths;

// ==================== Cloudflare R2（rclone）====================

/// 完整版才有：R2 / rclone / Bark 相关配置（以 flatten 方式平铺进 config.json）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CloudFields {
    pub remote: String,
    pub bucket: String,
    pub account_id: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub endpoint: String,
    /// 可选：备份失败时的 Bark 推送地址
    #[serde(rename = "barkURL")]
    pub bark_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteFile {
    pub name: String,
    pub bytes: i64,
    pub mtime: String,
}

#[derive(Debug, Default)]
struct RemoteCache {
    key: String,
    at: Option<Instant>,
    files: Option<Vec<RemoteFile>>,
    err: Option<String>,
}

/// 远端列表缓存：界面每 4 秒轮询一次 overview，绝不能每次都起 rclone 去列 R2
/// （单次 rclone 约 1.3s / 70MB 内存，还会消耗 R2 Class A 请求额度）。
#[derive(Default)]
pub struct CloudState {
    inner: tokio::sync::Mutex<RemoteCache>,
}

const REMOTE_LIST_TTL: Duration = Duration::from_secs(60);

pub fn cloud_enabled() -> bool {
    true
}

pub fn optional_tool_names() -> Vec<&'static str> {
    vec!["rclone"]
}

pub fn apply_cloud_defaults(c: &mut Config) {
    if c.cloud.remote.is_empty() {
        c.cloud.remote = "r2".to_string();
    }
    if c.cloud.bucket.is_empty() {
        c.cloud.bucket = "vw-backup".to_string();
    }
}

pub fn mask_cloud_fields(c: &mut Config) {
    if !c.cloud.secret_access_key.is_empty() {
        c.cloud.secret_access_key = "********".to_string();
    }
}

pub fn cloud_has_creds(c: &Config) -> bool {
    !c.cloud.access_key_id.trim().is_empty() && !c.cloud.secret_access_key.trim().is_empty()
}

fn remote_name(c: &Config) -> String {
    if c.cloud.remote.is_empty() {
        "r2".to_string()
    } else {
        c.cloud.remote.clone()
    }
}

fn parse_rclone_list(b: &str) -> Result<Vec<RemoteFile>, String> {
    #[derive(Deserialize)]
    struct Raw {
        #[serde(rename = "Name", default)]
        name: String,
        #[serde(rename = "Size", default)]
        size: i64,
        #[serde(rename = "ModTime", default)]
        mod_time: String,
        #[serde(rename = "IsDir", default)]
        is_dir: bool,
    }
    let raw: Vec<Raw> =
        serde_json::from_str(b).map_err(|e| format!("解析 rclone lsjson 输出失败: {e}"))?;
    let mut out = Vec::with_capacity(raw.len());
    for x in raw {
        if x.is_dir {
            continue;
        }
        out.push(RemoteFile {
            name: x.name,
            bytes: x.size,
            mtime: x.mod_time,
        });
    }
    Ok(out)
}

fn rclone_config_path(paths: &Paths) -> std::path::PathBuf {
    paths.var_dir.join("rclone.conf")
}

fn write_rclone_config(paths: &Paths, cfg: &Config) -> Result<(), String> {
    let mut endpoint = cfg.cloud.endpoint.trim().to_string();
    if endpoint.is_empty() && !cfg.cloud.account_id.trim().is_empty() {
        endpoint = format!(
            "https://{}.r2.cloudflarestorage.com",
            cfg.cloud.account_id.trim()
        );
    }
    if endpoint.is_empty() {
        return Err("未配置 R2 账户 ID 或 endpoint".to_string());
    }
    let remote = remote_name(cfg);
    let content = format!(
        "[{}]\ntype = s3\nprovider = Cloudflare\naccess_key_id = {}\nsecret_access_key = {}\nendpoint = {}\nacl = private\nno_check_bucket = true\n",
        remote, cfg.cloud.access_key_id, cfg.cloud.secret_access_key, endpoint
    );
    crate::util::write_private(&rclone_config_path(paths), content.as_bytes())
        .map_err(|e| e.to_string())
}

async fn rclone<S: AsRef<std::ffi::OsStr>>(
    paths: &Paths,
    args: &[S],
    timeout: Option<Duration>,
) -> CmdOutput {
    let conf = rclone_config_path(paths).to_string_lossy().into_owned();
    let mut full: Vec<String> = vec!["--config".to_string(), conf];
    full.extend(
        args.iter()
            .map(|a| a.as_ref().to_string_lossy().into_owned()),
    );
    exec_cmd_timeout("rclone", &full, timeout).await
}

async fn list_remote(paths: &Paths, cfg: &Config) -> Result<Vec<RemoteFile>, String> {
    if cfg.cloud.access_key_id.trim().is_empty() {
        return Err("尚未配置 R2 凭据".to_string());
    }
    write_rclone_config(paths, cfg)?;
    let target = format!("{}:{}", remote_name(cfg), cfg.cloud.bucket);
    let out = rclone(paths, &["lsjson", target.as_str(), "--files-only"], None).await;
    if let Some(e) = out.err {
        return Err(format!("rclone lsjson 失败: {}: {}", e, out.text.trim()));
    }
    let files = parse_rclone_list(&out.stdout)?;
    let mut filtered: Vec<RemoteFile> = files
        .into_iter()
        .filter(|f| backup_file_re().is_match(&f.name))
        .collect();
    filtered.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    Ok(filtered)
}

async fn invalidate_remote_cache(app: &App) {
    let mut g = app.cloud.inner.lock().await;
    g.at = None;
}

async fn list_remote_cached(app: &App, cfg: &Config) -> (Option<Vec<RemoteFile>>, Option<String>) {
    let key = format!(
        "{}|{}|{}|{}|{}|{}",
        cfg.cloud.remote,
        cfg.cloud.bucket,
        cfg.cloud.account_id,
        cfg.cloud.endpoint,
        cfg.cloud.access_key_id,
        cfg.cloud.secret_access_key
    );
    let mut g = app.cloud.inner.lock().await;
    if g.key == key {
        if let Some(at) = g.at {
            if at.elapsed() < REMOTE_LIST_TTL {
                return (g.files.clone(), g.err.clone());
            }
        }
    }
    // 持有锁期间执行 rclone：并发请求不会叠加多个 rclone 进程
    let res = tokio::time::timeout(Duration::from_secs(30), list_remote(&app.paths, cfg)).await;
    let (files, err) = match res {
        Ok(Ok(f)) => (Some(f), None),
        Ok(Err(e)) => (None, Some(e)),
        Err(_) => (None, Some("rclone 执行超时".to_string())),
    };
    g.key = key;
    g.at = Some(Instant::now());
    g.files = files.clone();
    g.err = err.clone();
    (files, err)
}

/// overview 接口的云端附加字段：hasCreds / remote / remoteError。
pub async fn cloud_overview_extra(app: &Arc<App>, cfg: &Config) -> Vec<(&'static str, Value)> {
    let (files, err) = list_remote_cached(app, cfg).await;
    vec![
        ("hasCreds", json!(cloud_has_creds(cfg))),
        (
            "remote",
            match files {
                Some(f) => serde_json::to_value(f).unwrap_or(Value::Null),
                None => Value::Null,
            },
        ),
        ("remoteError", json!(err.unwrap_or_default())),
    ]
}

pub fn cloud_apply_config_patch(c: &mut Config, b: &Map<String, Value>) {
    fn s(b: &Map<String, Value>, k: &str) -> Option<String> {
        b.get(k)
            .and_then(|v| v.as_str())
            .map(|v| v.trim().to_string())
    }
    if let Some(v) = s(b, "remote") {
        if !v.is_empty() {
            c.cloud.remote = v;
        }
    }
    if let Some(v) = s(b, "bucket") {
        if !v.is_empty() {
            c.cloud.bucket = v;
        }
    }
    if let Some(v) = s(b, "accountId") {
        c.cloud.account_id = v;
    }
    if let Some(v) = s(b, "accessKeyId") {
        c.cloud.access_key_id = v;
    }
    if let Some(v) = s(b, "secretAccessKey") {
        if !v.is_empty() && v != "********" {
            c.cloud.secret_access_key = v;
        }
    }
    if let Some(v) = s(b, "endpoint") {
        c.cloud.endpoint = v;
    }
    if let Some(v) = s(b, "barkURL") {
        c.cloud.bark_url = v;
    }
}

pub fn cloud_after_config_saved(paths: &Paths, c: &Config) {
    if cloud_has_creds(c) {
        let _ = write_rclone_config(paths, c);
    }
}

/// 上传并校验大小。
pub async fn cloud_upload(
    app: &Arc<App>,
    cfg: &Config,
    out_file: &Path,
    out_name: &str,
    bytes: i64,
) -> Result<(), String> {
    let res = cloud_upload_inner(app, cfg, out_file, out_name, bytes).await;
    invalidate_remote_cache(app).await; // 上传后让下次 overview 立刻看到新文件
    res
}

async fn cloud_upload_inner(
    app: &Arc<App>,
    cfg: &Config,
    out_file: &Path,
    out_name: &str,
    bytes: i64,
) -> Result<(), String> {
    app.state.set("上传到 R2", 82);
    write_rclone_config(&app.paths, cfg).map_err(|e| format!("rclone 配置失败: {e}"))?;
    let remote = remote_name(cfg);
    let target = format!("{remote}:{}/", cfg.cloud.bucket);
    let src = out_file.to_string_lossy().into_owned();
    let out = rclone(
        &app.paths,
        &[
            "copy".to_string(),
            src,
            target,
            "--s3-no-check-bucket".to_string(),
            "--retries".to_string(),
            "3".to_string(),
        ],
        None,
    )
    .await;
    if out.err.is_some() {
        return Err(format!("rclone 上传失败: {}", out.text.trim()));
    }

    app.state.set("校验上传结果", 92);
    let sz_target = format!("{remote}:{}/{out_name}", cfg.cloud.bucket);
    let sz = rclone(
        &app.paths,
        &["size".to_string(), sz_target, "--json".to_string()],
        None,
    )
    .await;
    if let Some(e) = sz.err {
        return Err(format!("rclone 校验失败: {}: {}", e, sz.text.trim()));
    }
    let mut remote_bytes = 0i64;
    let t = sz.stdout.trim();
    if t.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            remote_bytes = v.get("bytes").and_then(|x| x.as_i64()).unwrap_or(0);
        }
    }
    if remote_bytes != 0 && remote_bytes != bytes {
        return Err(format!(
            "上传校验失败：本地 {bytes} 字节，远端 {remote_bytes} 字节"
        ));
    }
    Ok(())
}

/// 按「云端保留份数」删除旧备份。
pub async fn cloud_prune(app: &Arc<App>, cfg: &Config) -> Result<(), String> {
    let res = cloud_prune_inner(app, cfg).await;
    invalidate_remote_cache(app).await;
    res
}

async fn cloud_prune_inner(app: &Arc<App>, cfg: &Config) -> Result<(), String> {
    if cfg.keep_remote <= 0 {
        return Ok(());
    }
    let list =
        match tokio::time::timeout(Duration::from_secs(120), list_remote(&app.paths, cfg)).await {
            Ok(r) => r?,
            Err(_) => return Err("rclone 执行超时".to_string()),
        };
    if list.len() as i64 <= cfg.keep_remote {
        return Ok(());
    }
    let remote = remote_name(cfg);
    for f in &list[cfg.keep_remote as usize..] {
        let target = format!("{remote}:{}/{}", cfg.cloud.bucket, f.name);
        let out = rclone(
            &app.paths,
            &[
                "deletefile".to_string(),
                target,
                "--s3-no-check-bucket".to_string(),
            ],
            None,
        )
        .await;
        if let Some(e) = out.err {
            return Err(format!(
                "删除云端旧备份失败 {}: {}: {}",
                f.name,
                e,
                out.text.trim()
            ));
        }
    }
    Ok(())
}

/// 从云端取回指定备份包到 dir（供恢复演练使用）。
pub async fn fetch_for_verify(
    app: &Arc<App>,
    cfg: &Config,
    name: &str,
    dir: &Path,
) -> Result<(), String> {
    write_rclone_config(&app.paths, cfg)?;
    let src = format!("{}:{}/{}", remote_name(cfg), cfg.cloud.bucket, name);
    let out = rclone(
        &app.paths,
        &[
            "copy".to_string(),
            src,
            dir.to_string_lossy().into_owned(),
            "--s3-no-check-bucket".to_string(),
        ],
        None,
    )
    .await;
    if let Some(e) = out.err {
        return Err(format!("下载失败: {}: {}", e, out.text.trim()));
    }
    Ok(())
}

/// 把 rclone 的错误输出归类，便于给出可操作的提示。
pub fn classify_cloud_test_error(out: &str) -> &'static str {
    let u = out.to_ascii_uppercase();
    if u.contains("ACCESSDENIED") || u.contains("ACCESS DENIED") || u.contains("403") {
        "denied"
    } else if u.contains("NOSUCHBUCKET")
        || u.contains("NO SUCH BUCKET")
        || u.contains("404")
        || u.contains("NOT FOUND")
        || u.contains("NOTFOUND")
    {
        "notfound"
    } else {
        "other"
    }
}

/// 测试 R2 连接：直接访问目标桶。
/// 限定到单个桶的 R2 API Token 没有 ListBuckets 权限，列 `remote:` 会得到 403，
/// 因此不能用 `rclone lsd r2:` 判断连通性，必须直接读目标桶。
pub async fn cloud_test(app: &Arc<App>, c: &Config) -> Result<Value, String> {
    if !cloud_has_creds(c) {
        return Err("请先填写 Access Key ID 与 Secret Access Key".to_string());
    }
    if c.cloud.bucket.trim().is_empty() {
        return Err("请填写 R2 桶名".to_string());
    }
    write_rclone_config(&app.paths, c)?;
    let res = cloud_test_inner(app, c).await;
    invalidate_remote_cache(app).await; // 测试连接可能建了桶/改了配置，列表缓存作废
    res
}

async fn cloud_test_inner(app: &Arc<App>, c: &Config) -> Result<Value, String> {
    let remote = remote_name(c);
    let target = format!("{remote}:{}", c.cloud.bucket);
    let out = rclone(
        &app.paths,
        &["lsjson", target.as_str()],
        Some(Duration::from_secs(30)),
    )
    .await;
    if out.err.is_none() {
        return Ok(json!({
            "ok": true,
            "bucket": c.cloud.bucket,
            "message": format!("桶 {} 可访问", c.cloud.bucket),
        }));
    }
    let msg = out.text.trim().to_string();
    match classify_cloud_test_error(&msg) {
        "notfound" => {
            // 桶不存在 → 尝试创建（仅 account 级 Token 有建桶权限）
            let mk = rclone(&app.paths, &["mkdir", target.as_str()], Some(Duration::from_secs(30))).await;
            if mk.err.is_some() {
                return Err(format!(
                    "桶 {} 不存在，且自动创建失败（限定单桶的 API Token 没有建桶权限，请先在 Cloudflare 控制台创建该桶）：{}",
                    c.cloud.bucket,
                    mk.text.trim()
                ));
            }
            Ok(json!({
                "ok": true,
                "bucket": c.cloud.bucket,
                "created": true,
                "message": format!("桶 {} 已创建", c.cloud.bucket),
            }))
        }
        "denied" => Err(format!(
            "无权访问桶 {}（403 AccessDenied）。请检查：R2 API Token 权限为 Object Read & Write，作用范围包含该桶，桶名看起来没有写错。原始信息：{}",
            c.cloud.bucket, msg
        )),
        _ => Err(format!("连接失败：{msg}")),
    }
}

// ==================== 失败通知：Bark ====================

/// PathEscape 风格：只保留 unreserved 字符。
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn path_escape(s: &str) -> String {
    utf8_percent_encode(s, PATH_SEGMENT).to_string()
}

fn null_device() -> &'static str {
    if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    }
}

async fn http_get(url: &str) -> Result<(), String> {
    // 复用系统 curl；没有 curl 时退回 wget。不引入 TLS crate，保持依赖树纯 Rust。
    let curl_args = [
        "-fsSL",
        "--max-time",
        "8",
        "--connect-timeout",
        "5",
        "-o",
        null_device(),
        url,
    ];
    let out = exec_cmd_timeout("curl", &curl_args, Some(Duration::from_secs(12))).await;
    if out.ok {
        return Ok(());
    }
    let mut last_err = format!("curl: {}", out.err.unwrap_or_else(|| "失败".to_string()));
    let wget_args = ["-q", "-O", null_device(), "-T", "8", "-t", "1", url];
    let out = exec_cmd_timeout("wget", &wget_args, Some(Duration::from_secs(15))).await;
    if out.ok {
        return Ok(());
    }
    last_err.push_str(&format!(
        "; wget: {}",
        out.err.unwrap_or_else(|| "失败".to_string())
    ));
    Err(last_err)
}

/// 备份失败时推送 Bark（配置了 barkURL 才生效；未配置则静默跳过）。
/// Bark GET 形式：{base}/{title}/{body}，base 为 https://api.day.app/<key> 或自建地址。
pub fn notify_failure(app: &Arc<App>, cfg: &Config, msg: &str) {
    let base = cfg.cloud.bark_url.trim().trim_end_matches('/').to_string();
    if base.is_empty() {
        return;
    }
    if !base.starts_with("http://") && !base.starts_with("https://") {
        app.log_warn("Bark URL 不是 http(s) 地址，跳过失败通知");
        return;
    }
    let msg = crate::util::truncate_chars(msg, 120, "…");
    let url = format!(
        "{}/{}/{}",
        base,
        path_escape("Vaultwarden 备份失败"),
        path_escape(&msg)
    );
    let app2 = app.clone();
    tokio::spawn(async move {
        if let Err(e) = http_get(&url).await {
            app2.log_warn(&format!("Bark 失败通知未发出: {e}"));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with(ak: &str, sk: &str, account: &str, endpoint: &str) -> Config {
        let mut c = Config::default();
        apply_cloud_defaults(&mut c);
        c.cloud.access_key_id = ak.into();
        c.cloud.secret_access_key = sk.into();
        c.cloud.account_id = account.into();
        c.cloud.endpoint = endpoint.into();
        c
    }

    #[test]
    fn classify_matches_original_cases() {
        // 用户实测：限定单桶的 Token 列 remote: 得到 403 AccessDenied
        let real = "ERROR : : error listing: AccessDenied: Access Denied status code: 403, request id: , host id: 2026/12/17 22:24:16 Failed to lsd with 2 errors: last error was: AccessDenied: Access Denied status code: 403";
        assert_eq!(classify_cloud_test_error(real), "denied");
        let cases = [
            ("ERROR : : error listing: NoSuchBucket: The specified bucket does not exist status code: 404", "notfound"),
            ("directory not found", "notfound"),
            ("RequestInit: ... status code: 404", "notfound"),
            ("InvalidAccessKeyId: The Access Key Id you provided does not exist", "other"),
            ("SignatureDoesNotMatch: The request signature we calculated does not match", "other"),
            ("", "other"),
        ];
        for (inp, want) in cases {
            assert_eq!(classify_cloud_test_error(inp), want, "input={inp}");
        }
    }

    #[test]
    fn parse_rclone_lsjson_filters_dirs_and_keeps_fields() {
        let raw = r#"[
            {"Name":"vw-20261217-030000.tar.gz.enc","Size":123,"ModTime":"2026-12-17T03:00:01.123Z","IsDir":false},
            {"Name":"attachments","Size":-1,"IsDir":true},
            {"Name":"readme.txt","Size":10,"ModTime":"2026-12-17T03:00:01Z","IsDir":false}
        ]"#;
        let files = parse_rclone_list(raw).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "vw-20261217-030000.tar.gz.enc");
        assert_eq!(files[0].bytes, 123);
        assert_eq!(files[0].mtime, "2026-12-17T03:00:01.123Z");
        assert_eq!(files[1].name, "readme.txt");
        assert!(parse_rclone_list("not json")
            .unwrap_err()
            .starts_with("解析 rclone lsjson 输出失败"));
        assert!(parse_rclone_list("[]").unwrap().is_empty());
    }

    #[test]
    fn mask_and_has_creds() {
        let mut c = cfg_with("ak", "secret", "", "");
        assert!(cloud_has_creds(&c));
        mask_cloud_fields(&mut c);
        assert_eq!(c.cloud.secret_access_key, "********");
        assert_eq!(c.cloud.access_key_id, "ak");
        // 掩码值不应被当作新密码写回
        let mut b = Map::new();
        b.insert("secretAccessKey".into(), json!("********"));
        cloud_apply_config_patch(&mut c, &b);
        assert_eq!(c.cloud.secret_access_key, "********");
        assert!(!cloud_has_creds(&cfg_with("ak", "  ", "", "")));
    }

    #[test]
    fn config_patch_semantics() {
        let mut c = cfg_with("", "", "", "");
        let mut b = Map::new();
        b.insert("remote".into(), json!("  "));
        b.insert("bucket".into(), json!(" my-bucket "));
        b.insert("accountId".into(), json!(" acc "));
        b.insert("accessKeyId".into(), json!(" ak "));
        b.insert("secretAccessKey".into(), json!(" sk "));
        b.insert("endpoint".into(), json!(""));
        b.insert("barkURL".into(), json!(" https://api.day.app/k "));
        cloud_apply_config_patch(&mut c, &b);
        assert_eq!(c.cloud.remote, "r2"); // 空值不覆盖
        assert_eq!(c.cloud.bucket, "my-bucket");
        assert_eq!(c.cloud.account_id, "acc");
        assert_eq!(c.cloud.access_key_id, "ak");
        assert_eq!(c.cloud.secret_access_key, "sk");
        assert_eq!(c.cloud.endpoint, "");
        assert_eq!(c.cloud.bark_url, "https://api.day.app/k");
    }

    #[test]
    fn rclone_conf_content_matches_original() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_tests(tmp.path());
        std::fs::create_dir_all(&paths.var_dir).unwrap();
        let c = cfg_with("AKID", "SECRET", "acc123", "");
        write_rclone_config(&paths, &c).unwrap();
        let got = std::fs::read_to_string(rclone_config_path(&paths)).unwrap();
        let want = "[r2]\ntype = s3\nprovider = Cloudflare\naccess_key_id = AKID\nsecret_access_key = SECRET\nendpoint = https://acc123.r2.cloudflarestorage.com\nacl = private\nno_check_bucket = true\n";
        assert_eq!(got, want);
        // endpoint 优先于 accountId
        let c2 = cfg_with("a", "b", "acc", "https://custom.example.com");
        write_rclone_config(&paths, &c2).unwrap();
        let got2 = std::fs::read_to_string(rclone_config_path(&paths)).unwrap();
        assert!(got2.contains("endpoint = https://custom.example.com"));
        // 都没配置时报错
        let c3 = cfg_with("a", "b", "", "");
        assert_eq!(
            write_rclone_config(&paths, &c3).unwrap_err(),
            "未配置 R2 账户 ID 或 endpoint"
        );
    }

    #[test]
    fn path_escape_for_bark() {
        assert_eq!(
            path_escape("Vaultwarden 备份失败"),
            "Vaultwarden%20%E5%A4%87%E4%BB%BD%E5%A4%B1%E8%B4%A5"
        );
        assert_eq!(path_escape("a-b_c.d~e/f"), "a-b_c.d~e%2Ff");
        assert_eq!(path_escape("x…"), "x%E2%80%A6");
    }
}
