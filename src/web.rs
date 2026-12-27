//! HTTP 接口与静态界面（对应原版 web.go）：单入口路由 + 飞牛网关管理员头校验。

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use serde_json::{json, Map, Value};

use crate::app::App;
use crate::backup::check_tools_cached;
use crate::cloud;
use crate::config::{
    file_exists, get_passphrase, load_config, save_config, set_passphrase, Config,
};
use crate::engine::{list_local, run_backup, verify_backup};
use crate::logger::{clear_logs, tail_logs};

#[cfg(not(feature = "lite"))]
const INDEX_HTML: &str = include_str!("../web/index.html");
#[cfg(feature = "lite")]
const INDEX_HTML: &str = include_str!("../web/index_lite.html");

const BODY_LIMIT: usize = 1024 * 1024;

pub fn build_router(app: Arc<App>) -> Router {
    Router::new().fallback(any(route)).with_state(app)
}

/// 校验管理员身份（默认拒绝）。
/// 飞牛统一网关会注入 X-Trim-Isadmin: true|1；缺头或 false 一律拒绝。
/// 例外：本地调试（VWB_LISTEN 设为 TCP 监听）或显式设置环境变量 VWB_AUTH_LAX=1。
pub fn is_admin_req(app: &App, headers: &HeaderMap) -> bool {
    let h = headers
        .get("X-Trim-Isadmin")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if h == "true" || h == "1" {
        return true;
    }
    if !h.is_empty() {
        return false; // 显式 false / 其它值
    }
    !app.paths.listen_addr.is_empty()
        || std::env::var("VWB_AUTH_LAX")
            .map(|v| v == "1")
            .unwrap_or(false)
}

async fn route(State(app): State<Arc<App>>, req: Request) -> Response {
    if !is_admin_req(&app, req.headers()) {
        return write_json(StatusCode::FORBIDDEN, &json!({"error": "仅管理员可访问"}));
    }
    let p = crate::strip_prefix(&app.paths.prefix_path, req.uri().path());
    match p.as_str() {
        "/" | "/index.html" => serve_index(),
        _ if p.starts_with("/api/") => handle_api(app, req, &p).await,
        _ => serve_index(),
    }
}

fn raw_response(status: StatusCode, content_type: &'static str, body: Vec<u8>) -> Response {
    let mut res = Response::new(Body::from(body));
    *res.status_mut() = status;
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn write_json(code: StatusCode, v: &Value) -> Response {
    let mut body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    body.push(b'\n');
    raw_response(code, "application/json; charset=utf-8", body)
}

fn serve_index() -> Response {
    raw_response(
        StatusCode::OK,
        "text/html; charset=utf-8",
        INDEX_HTML.as_bytes().to_vec(),
    )
}

fn method_not_allowed() -> Response {
    write_json(
        StatusCode::METHOD_NOT_ALLOWED,
        &json!({"error": "方法不允许"}),
    )
}

fn bad_request() -> Response {
    write_json(StatusCode::BAD_REQUEST, &json!({"error": "请求格式错误"}))
}

fn json_err(code: StatusCode, msg: &str) -> Response {
    write_json(code, &json!({"error": msg}))
}

async fn read_json(req: Request) -> Result<Value, Response> {
    let bytes = axum::body::to_bytes(req.into_body(), BODY_LIMIT)
        .await
        .map_err(|_| bad_request())?;
    serde_json::from_slice::<Value>(&bytes).map_err(|_| bad_request())
}

/// 把请求体解析成 JSON 对象；`null` 当作空对象（与 Go 解码到 map 的行为一致）。
fn as_object(v: Value) -> Result<Map<String, Value>, Response> {
    match v {
        Value::Object(m) => Ok(m),
        Value::Null => Ok(Map::new()),
        _ => Err(bad_request()),
    }
}

async fn handle_api(app: Arc<App>, req: Request, p: &str) -> Response {
    let method = req.method().clone();
    match p {
        "/api/overview" => {
            if method != Method::GET {
                return method_not_allowed();
            }
            handle_overview(&app).await
        }
        "/api/config" => {
            if method != Method::POST {
                return method_not_allowed();
            }
            let body = match read_json(req).await {
                Ok(v) => match as_object(v) {
                    Ok(m) => m,
                    Err(resp) => return resp,
                },
                Err(resp) => return resp,
            };
            let mut cur = load_config(&app.paths);
            apply_config_patch(&mut cur, &body);
            cloud::cloud_apply_config_patch(&mut cur, &body);
            if let Err(e) = save_config(&app.paths, &cur) {
                return json_err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
            cloud::cloud_after_config_saved(&app.paths, &cur);
            app.log_info("配置已更新");
            write_json(StatusCode::OK, &json!({"ok": true}))
        }
        "/api/backup" => {
            if method != Method::POST {
                return method_not_allowed();
            }
            let app2 = app.clone();
            tokio::spawn(async move {
                if let Err(e) = run_backup(&app2).await {
                    app2.log_error(&format!("手动备份失败: {e}"));
                }
            });
            write_json(
                StatusCode::OK,
                &json!({"ok": true, "message": "备份已开始"}),
            )
        }
        "/api/verify" => {
            if method != Method::POST {
                return method_not_allowed();
            }
            let body = match read_json(req).await {
                Ok(v) => match as_object(v) {
                    Ok(m) => m,
                    Err(resp) => return resp,
                },
                Err(resp) => return resp,
            };
            let name = body
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match verify_backup(&app, &name).await {
                Ok(res) => write_json(StatusCode::OK, &res),
                Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, &e),
            }
        }
        "/api/test" => {
            if method != Method::POST {
                return method_not_allowed();
            }
            let body = match read_json(req).await {
                Ok(v) => match as_object(v) {
                    Ok(m) => m,
                    Err(resp) => return resp,
                },
                Err(resp) => return resp,
            };
            let mut cur = load_config(&app.paths);
            cloud::cloud_apply_config_patch(&mut cur, &body);
            match cloud::cloud_test(&app, &cur).await {
                Ok(res) => write_json(StatusCode::OK, &res),
                Err(e) => json_err(StatusCode::BAD_REQUEST, &e),
            }
        }
        "/api/logs" => write_json(
            StatusCode::OK,
            &json!({"lines": tail_logs(&app.paths, 300)}),
        ),
        "/api/logs/clear" => {
            if method != Method::POST {
                return method_not_allowed();
            }
            if let Err(e) = clear_logs(&app.paths) {
                return json_err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
            app.log_info("日志已清空");
            write_json(StatusCode::OK, &json!({"ok": true}))
        }
        "/api/passphrase" => {
            if method == Method::POST {
                let body = match read_json(req).await {
                    Ok(v) => match as_object(v) {
                        Ok(m) => m,
                        Err(resp) => return resp,
                    },
                    Err(resp) => return resp,
                };
                let p = body
                    .get("passphrase")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if let Err(e) = set_passphrase(&app.paths, p) {
                    return json_err(StatusCode::BAD_REQUEST, &e);
                }
                app.log_info("备份密码已更新（旧备份仍用旧密码）");
                return write_json(StatusCode::OK, &json!({"ok": true}));
            }
            match get_passphrase(&app.paths) {
                Ok(p) => {
                    app.log_warn("加密口令被查看");
                    write_json(StatusCode::OK, &json!({"passphrase": p}))
                }
                Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
            }
        }
        "/api/health" => write_json(StatusCode::OK, &json!({"ok": true})),
        _ => json_err(StatusCode::NOT_FOUND, "接口不存在"),
    }
}

async fn handle_overview(app: &Arc<App>) -> Response {
    let cfg = load_config(&app.paths);
    let mut masked = cfg.clone();
    cloud::mask_cloud_fields(&mut masked);
    let (running, step, pct) = app.state.snapshot();
    let mut resp = json!({
        "config": masked,
        "hasPassFile": file_exists(&app.paths.pass_file),
        "running": running,
        "step": step,
        "pct": pct,
        "local": list_local(&app.paths, &cfg),
        "tools": check_tools_cached(app).await,
        "cloud": cloud::cloud_enabled(),
    });
    if let Value::Object(map) = &mut resp {
        for (k, v) in cloud::cloud_overview_extra(app, &cfg).await {
            map.insert(k.to_string(), v);
        }
    }
    write_json(StatusCode::OK, &resp)
}

/// 把 /api/config 的 JSON 补丁合并进配置（字段缺失或类型不符时保持原值）。
pub fn apply_config_patch(c: &mut Config, b: &Map<String, Value>) {
    let s = |k: &str| {
        b.get(k)
            .and_then(|v| v.as_str())
            .map(|v| v.trim().to_string())
    };
    if let Some(v) = s("container") {
        if !v.is_empty() {
            c.container = v;
        }
    }
    if let Some(v) = s("containerDataDir") {
        if !v.is_empty() {
            c.container_data_dir = v;
        }
    }
    if let Some(v) = s("localDir") {
        c.local_dir = v;
    }
    if let Some(v) = s("scheduleTime") {
        let t = v.as_bytes();
        if t.len() == 5 && t[2] == b':' {
            c.schedule_time = v;
        }
    }
    if let Some(v) = s("scheduleFreq") {
        if matches!(v.as_str(), "daily" | "weekly" | "monthly") {
            c.schedule_freq = v;
        }
    }
    if let Some(v) = b.get("scheduleDay").and_then(|v| v.as_f64()) {
        if v >= 1.0 {
            c.schedule_day = v as i64;
        }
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
    if let Some(v) = b.get("scheduleEnabled").and_then(|v| v.as_bool()) {
        c.schedule_enabled = v;
    }
    if let Some(v) = b.get("keepLocal").and_then(|v| v.as_f64()) {
        if v > 0.0 {
            c.keep_local = v as i64;
        }
    }
    if let Some(v) = b.get("keepRemote").and_then(|v| v.as_f64()) {
        if v > 0.0 {
            c.keep_remote = v as i64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    fn test_app() -> (tempfile::TempDir, Arc<App>) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = crate::paths::Paths::for_tests(tmp.path());
        crate::paths::ensure_dirs(&paths);
        let app = Arc::new(App::new(paths));
        (tmp, app)
    }

    async fn call(
        app: &Arc<App>,
        method: &str,
        path: &str,
        admin: Option<&str>,
        body: Option<&str>,
    ) -> (StatusCode, Value, String) {
        let mut b = axum::http::Request::builder().method(method).uri(path);
        if let Some(h) = admin {
            b = b.header("X-Trim-Isadmin", h);
        }
        if body.is_some() {
            b = b.header("content-type", "application/json");
        }
        let req = b
            .body(Body::from(body.unwrap_or("").as_bytes().to_vec()))
            .unwrap();
        let resp = build_router(app.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let v = if ct.contains("json") {
            serde_json::from_str(&text).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        (status, v, text)
    }

    use tower::ServiceExt;

    #[test]
    fn admin_check_defaults_to_deny() {
        let (_tmp, app) = test_app();
        let mut h = HeaderMap::new();
        assert!(!is_admin_req(&app, &h), "缺头且监听 unix socket 时应拒绝");
        h.insert("X-Trim-Isadmin", HeaderValue::from_static("false"));
        assert!(!is_admin_req(&app, &h));
        h.insert("X-Trim-Isadmin", HeaderValue::from_static("TRUE"));
        assert!(is_admin_req(&app, &h));
        h.insert("X-Trim-Isadmin", HeaderValue::from_static("1"));
        assert!(is_admin_req(&app, &h));
        h.insert("X-Trim-Isadmin", HeaderValue::from_static(" 0 "));
        assert!(!is_admin_req(&app, &h));
        h.remove("X-Trim-Isadmin");
        // 本地调试模式（VWB_LISTEN 非空）：缺头放行，但显式 false 仍拒绝
        let mut app2 = App::new(crate::paths::Paths::for_tests(std::path::Path::new(
            "/nonexistent-root",
        )));
        app2.paths.listen_addr = "127.0.0.1:8899".to_string();
        assert!(is_admin_req(&app2, &h));
        h.insert("X-Trim-Isadmin", HeaderValue::from_static("false"));
        assert!(!is_admin_req(&app2, &h));
    }

    #[tokio::test]
    async fn rejects_missing_admin_header() {
        let (_tmp, app) = test_app();
        let (st, v, _) = call(&app, "GET", "/api/overview", None, None).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(v["error"], "仅管理员可访问");
        // 页面本身同样拒绝
        let (st, _, _) = call(&app, "GET", "/app/vwbackup/", None, None).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn index_is_served_with_and_without_prefix() {
        let (_tmp, app) = test_app();
        for path in [
            "/app/vwbackup",
            "/app/vwbackup/",
            "/app/vwbackup/index.html",
            "/app/vwbackup/some/spa/route",
        ] {
            let (st, _, text) = call(&app, "GET", path, Some("true"), None).await;
            assert_eq!(st, StatusCode::OK, "path={path}");
            assert!(text.contains("<!DOCTYPE html>"), "path={path}");
            assert!(text.contains("/api/overview"), "path={path}");
        }
        #[cfg(feature = "lite")]
        assert!(INDEX_HTML.contains("Vaultwarden 备份 Lite"));
        #[cfg(not(feature = "lite"))]
        assert!(INDEX_HTML.contains("id=\"cBucket\""));
    }

    #[tokio::test]
    async fn health_and_unknown_api() {
        let (_tmp, app) = test_app();
        let (st, v, _) = call(&app, "GET", "/app/vwbackup/api/health", Some("1"), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["ok"], true);
        let (st, v, _) = call(&app, "GET", "/app/vwbackup/api/nope", Some("true"), None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(v["error"], "接口不存在");
        let (st, v, _) = call(&app, "GET", "/app/vwbackup/api/config", Some("true"), None).await;
        assert_eq!(st, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(v["error"], "方法不允许");
    }

    #[tokio::test]
    async fn overview_shape() {
        let (_tmp, app) = test_app();
        let (st, v, _) = call(
            &app,
            "GET",
            "/app/vwbackup/api/overview",
            Some("true"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["hasPassFile"], false);
        assert_eq!(v["running"], false);
        assert_eq!(v["pct"], 0);
        assert!(v["local"].is_array());
        assert!(v["tools"].is_object());
        assert!(v["tools"]["docker"].is_object());
        assert_eq!(v["config"]["container"], "vaultwarden");
        assert_eq!(v["config"]["containerDataDir"], "/data");
        assert_eq!(v["config"]["scheduleTime"], "03:00");
        assert_eq!(v["config"]["keepLocal"], 30);
        assert_eq!(v["config"]["keepRemote"], 30);
        assert_eq!(v["config"]["scheduleEnabled"], true);
        assert_eq!(v["config"]["scheduleFreq"], "daily");
        #[cfg(not(feature = "lite"))]
        {
            assert_eq!(v["cloud"], true);
            assert_eq!(v["hasCreds"], false);
            assert!(v["remote"].is_null());
            // 与原版一致：未配置凭据时远端列表读取报「尚未配置 R2 凭据」（前端在 hasCreds=false 时不展示该错误）
            assert_eq!(v["remoteError"], "尚未配置 R2 凭据");
            assert_eq!(v["config"]["remote"], "r2");
            assert_eq!(v["config"]["bucket"], "vw-backup");
            assert_eq!(v["config"]["secretAccessKey"], "");
        }
        #[cfg(feature = "lite")]
        {
            assert_eq!(v["cloud"], false);
            assert!(v.get("hasCreds").is_none());
            assert!(v.get("remote").is_none());
            assert!(v["config"].get("remote").is_none());
            assert!(v["config"].get("barkURL").is_none());
        }
    }

    #[tokio::test]
    async fn config_post_persists_and_masks_secret() {
        let (_tmp, app) = test_app();
        let body = r#"{"container":" vw ","containerDataDir":"/data","keepLocal":5,"keepRemote":9,
            "scheduleEnabled":false,"scheduleFreq":"weekly","scheduleDay":9,"scheduleTime":"21:15",
            "localDir":"/vol1/backup/vw","remote":"r2","bucket":"myb","accountId":"acc",
            "accessKeyId":"ak","secretAccessKey":"sk","endpoint":"","barkURL":"https://api.day.app/k"}"#;
        let (st, v, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/config",
            Some("true"),
            Some(body),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["ok"], true);

        let (_, v, _) = call(
            &app,
            "GET",
            "/app/vwbackup/api/overview",
            Some("true"),
            None,
        )
        .await;
        let c = &v["config"];
        assert_eq!(c["container"], "vw");
        assert_eq!(c["keepLocal"], 5);
        assert_eq!(c["keepRemote"], 9);
        assert_eq!(c["scheduleEnabled"], false);
        assert_eq!(c["scheduleFreq"], "weekly");
        assert_eq!(c["scheduleDay"], 7, "weekly 的 day 应被夹到 7");
        assert_eq!(c["scheduleTime"], "21:15");
        assert_eq!(c["localDir"], "/vol1/backup/vw");
        #[cfg(not(feature = "lite"))]
        {
            assert_eq!(c["bucket"], "myb");
            assert_eq!(c["accountId"], "acc");
            assert_eq!(c["accessKeyId"], "ak");
            assert_eq!(c["secretAccessKey"], "********", "接口返回必须打码");
            assert_eq!(c["barkURL"], "https://api.day.app/k");
        }
        // 磁盘上的配置保留了真实 secret 与 rclone.conf
        let on_disk = load_config(&app.paths);
        #[cfg(not(feature = "lite"))]
        {
            assert_eq!(on_disk.cloud.secret_access_key, "sk");
            assert!(app.paths.var_dir.join("rclone.conf").exists());
        }
        #[cfg(feature = "lite")]
        let _ = on_disk;

        // 再次提交：secret 留空、传回掩码都不应覆盖真实值
        for sk in ["", "********"] {
            let b = format!(r#"{{"secretAccessKey":"{sk}","bucket":"myb2"}}"#);
            let (st, _, _) = call(
                &app,
                "POST",
                "/app/vwbackup/api/config",
                Some("true"),
                Some(&b),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
        }
        let on_disk = load_config(&app.paths);
        #[cfg(not(feature = "lite"))]
        {
            assert_eq!(on_disk.cloud.secret_access_key, "sk");
            assert_eq!(on_disk.cloud.bucket, "myb2");
        }
        #[cfg(feature = "lite")]
        let _ = on_disk;

        // 非法 JSON → 400；非法类型 → 400
        let (st, v, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/config",
            Some("true"),
            Some("{oops"),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "请求格式错误");
        let (st, _, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/config",
            Some("true"),
            Some("[1,2]"),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn passphrase_endpoints() {
        let (_tmp, app) = test_app();
        let (st, v, _) = call(
            &app,
            "GET",
            "/app/vwbackup/api/passphrase",
            Some("true"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let first = v["passphrase"].as_str().unwrap().to_string();
        assert_eq!(first.len(), 43);
        // 再次读取应一致（首次读取即落盘）
        let (_, v, _) = call(
            &app,
            "GET",
            "/app/vwbackup/api/passphrase",
            Some("true"),
            None,
        )
        .await;
        assert_eq!(v["passphrase"], first);

        let (st, v, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/passphrase",
            Some("true"),
            Some(r#"{"passphrase":"123"}"#),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "备份密码至少 8 位");
        let (st, v, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/passphrase",
            Some("true"),
            Some(r#"{"passphrase":"new-pass-1234"}"#),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["ok"], true);
        let (_, v, _) = call(
            &app,
            "GET",
            "/app/vwbackup/api/passphrase",
            Some("true"),
            None,
        )
        .await;
        assert_eq!(v["passphrase"], "new-pass-1234");
        // 日志里留下「加密口令被查看」告警
        let (_, v, _) = call(&app, "GET", "/app/vwbackup/api/logs", Some("true"), None).await;
        let lines = v["lines"].as_array().unwrap();
        assert!(lines
            .iter()
            .any(|l| l.as_str().unwrap().contains("[WARN] 加密口令被查看")));
        assert!(lines
            .iter()
            .any(|l| l.as_str().unwrap().contains("备份密码已更新")));
        // 最新在前
        assert!(lines[0].as_str().unwrap().contains("加密口令被查看"));
    }

    #[tokio::test]
    async fn logs_clear_keeps_working() {
        let (_tmp, app) = test_app();
        let (st, v, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/logs/clear",
            Some("true"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["ok"], true);
        let (_, v, _) = call(&app, "GET", "/app/vwbackup/api/logs", Some("true"), None).await;
        let lines = v["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].as_str().unwrap().contains("日志已清空"));
    }

    #[tokio::test]
    async fn verify_rejects_bad_name_and_lite_missing_file() {
        let (_tmp, app) = test_app();
        let (st, v, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/verify",
            Some("true"),
            Some(r#"{"name":"../etc/passwd"}"#),
        )
        .await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(v["error"], "无效的备份文件名");
        let (st, v, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/verify",
            Some("true"),
            Some(r#"{"name":"vw-20261217-030000.tar.gz.enc"}"#),
        )
        .await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
        #[cfg(feature = "lite")]
        assert_eq!(
            v["error"],
            "找不到本地备份文件: vw-20261217-030000.tar.gz.enc"
        );
        #[cfg(not(feature = "lite"))]
        {
            // 完整版从云端取文件：未配置凭据时 rclone 配置阶段就会报错
            let e = v["error"].as_str().unwrap();
            assert!(!e.is_empty(), "应返回错误信息");
        }
    }

    #[cfg(not(feature = "lite"))]
    #[tokio::test]
    async fn cloud_test_without_creds_reports_actionable_errors() {
        let (_tmp, app) = test_app();
        let (st, v, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/test",
            Some("true"),
            Some("{}"),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "请先填写 Access Key ID 与 Secret Access Key");
        // 有凭据但既没填 Account ID 也没填 Endpoint：写 rclone 配置阶段就会报错
        let (st, v, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/test",
            Some("true"),
            Some(r#"{"accessKeyId":"a","secretAccessKey":"b","bucket":""}"#),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "未配置 R2 账户 ID 或 endpoint");
    }

    #[cfg(feature = "lite")]
    #[tokio::test]
    async fn lite_cloud_test_is_unsupported() {
        let (_tmp, app) = test_app();
        let (st, v, _) = call(
            &app,
            "POST",
            "/app/vwbackup/api/test",
            Some("true"),
            Some("{}"),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "Lite 版不支持云端功能");
    }

    #[tokio::test]
    async fn backup_endpoint_is_single_flight() {
        let (_tmp, app) = test_app();
        // 手动占用运行态，模拟已有任务在跑：接口仍返回已开始，后台任务会被拒绝并记日志
        assert!(app.state.begin());
        let (st, v, _) = call(&app, "POST", "/app/vwbackup/api/backup", Some("true"), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["message"], "备份已开始");
        // 等待后台任务记录「已有备份任务在运行」
        for _ in 0..300 {
            let (_, v, _) = call(&app, "GET", "/app/vwbackup/api/logs", Some("true"), None).await;
            if v["lines"].as_array().unwrap().iter().any(|l| {
                l.as_str()
                    .unwrap()
                    .contains("手动备份失败: 已有备份任务在运行")
            }) {
                app.state.end();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        app.state.end();
        panic!("未等到单飞拒绝日志");
    }
}
