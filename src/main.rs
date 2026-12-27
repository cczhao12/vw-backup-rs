//! vwbackup —— 飞牛 fnOS 上的 Vaultwarden 加密备份服务（Rust 重写版，对应原版 main.go）。
//!
//! 两种构建：
//!   cargo build --release                完整版：Cloudflare R2（rclone）+ 本地副本
//!   cargo build --release --features lite  Lite 版：纯本地，编译期剔除全部云端/网络代码

mod app;
mod archive;
mod backup;
mod config;
mod crypto;
mod engine;
mod logger;
mod paths;
mod util;
mod web;

#[cfg(not(feature = "lite"))]
#[path = "cloud_on.rs"]
mod cloud;
#[cfg(feature = "lite")]
#[path = "cloud_off.rs"]
mod cloud;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeZone};

use app::App;
use config::{load_config, Config};
use paths::Paths;
use web::build_router;

#[tokio::main]
async fn main() {
    let paths = Paths::from_env();
    paths::ensure_dirs(&paths);
    let _ = util::create_dir_0700(&paths.backup_dir);

    // 若第一个参数是 backup 则执行单次备份（便于排查；对应原版 `vwbackup backup`）
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 && args[1] == "backup" {
        let app = Arc::new(App::new(paths));
        match engine::run_backup(&app).await {
            Ok(res) => {
                println!(
                    "{}",
                    serde_json::to_string(&res).unwrap_or_else(|_| "{}".to_string())
                );
            }
            Err(e) => {
                eprintln!("备份失败: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let app = Arc::new(App::new(paths));

    // 提前初始化口令文件
    if let Err(e) = config::get_passphrase(&app.paths) {
        app.log_error(&format!("初始化加密口令失败: {e}"));
    }

    // 启动定时任务
    tokio::spawn(scheduler(app.clone()));

    let router = build_router(app.clone());
    serve(app, router).await;
}

/// 监听并服务：VWB_LISTEN 非空走 TCP（本地调试），否则走飞牛网关 Unix Socket（0600）。
async fn serve(app: Arc<App>, router: axum::Router) {
    let p = app.paths.clone();

    if !p.listen_addr.is_empty() {
        match tokio::net::TcpListener::bind(&p.listen_addr).await {
            Ok(ln) => {
                let addr = ln
                    .local_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_else(|_| p.listen_addr.clone());
                app.log_info(&format!("服务已启动，监听 {addr}"));
                if let Err(e) = axum::serve(ln, router)
                    .with_graceful_shutdown(shutdown_signal())
                    .await
                {
                    app.log_error(&format!("服务异常退出: {e}"));
                }
            }
            Err(e) => listen_failed(&app, &e.to_string()),
        }
        return;
    }

    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(&p.socket_path);
        match tokio::net::UnixListener::bind(&p.socket_path) {
            Ok(ln) => {
                util::set_file_0600(&p.socket_path);
                app.log_info(&format!("服务已启动，监听 {}", p.socket_path.display()));
                if let Err(e) = axum::serve(ln, router)
                    .with_graceful_shutdown(shutdown_signal())
                    .await
                {
                    app.log_error(&format!("服务异常退出: {e}"));
                }
                let _ = std::fs::remove_file(&p.socket_path);
            }
            Err(e) => listen_failed(&app, &e.to_string()),
        }
    }

    #[cfg(not(unix))]
    {
        let _ = router;
        listen_failed(&app, "当前平台不支持 Unix Socket，请设置 VWB_LISTEN");
    }
}

fn listen_failed(app: &App, err: &str) -> ! {
    let msg = format!("监听失败: {err}");
    app.log_error(&msg);
    eprintln!("{msg}");
    std::process::exit(1);
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// 定时器：每 30 秒 tick 一次，按配置的频率（每天/每周/每月）在指定时间触发一次备份。
/// 漏跑补偿：到点后只要当天还没跑过（关机/休眠/服务重启错过时间），之后第一次 tick 就会补跑一次。
async fn scheduler(app: Arc<App>) {
    let mut last_fired = String::new(); // 本次进程生命周期内已触发过的日期（防重复，也防止失败路径每 30 秒重试）
    let start = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut tick = tokio::time::interval_at(start, Duration::from_secs(30));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let cfg = load_config(&app.paths);
        let now = Local::now();
        if !schedule_should_run(&cfg, now) {
            continue;
        }
        let key = now.format("%Y-%m-%d").to_string();
        if last_fired == key {
            continue;
        }
        let (running, _, _) = app.state.snapshot();
        if running {
            continue;
        }
        last_fired = key;
        app.log_info(&format!("定时任务触发: {}", schedule_describe(&cfg)));
        let app2 = app.clone();
        tokio::spawn(async move {
            if let Err(e) = engine::run_backup(&app2).await {
                app2.log_error(&format!("定时备份失败: {e}"));
            }
        });
    }
}

/// 判断此刻是否该触发定时备份（含漏跑补偿）。
/// 条件：已启用 → 今天是计划日 → 已到计划时间 → 今天还没有任何备份记录（LastRunAt 不在今天）。
pub fn schedule_should_run(cfg: &Config, now: DateTime<Local>) -> bool {
    if !cfg.schedule_enabled {
        return false;
    }
    if !schedule_due(cfg, now) {
        return false;
    }
    let today = now.format("%Y-%m-%d").to_string();
    let sched_at =
        NaiveDateTime::parse_from_str(&format!("{today} {}", cfg.schedule_time), "%Y-%m-%d %H:%M")
            .ok()
            .and_then(|ndt| Local.from_local_datetime(&ndt).earliest());
    let Some(sched_at) = sched_at else {
        return false;
    };
    if now < sched_at {
        return false;
    }
    if !cfg.last_run_at.is_empty() {
        if let Ok(t0) = DateTime::parse_from_rfc3339(&cfg.last_run_at) {
            let t0 = t0.with_timezone(&Local);
            if t0.year() == now.year() && t0.ordinal() == now.ordinal() {
                return false; // 今天已经跑过（成功或失败都算）
            }
        }
    }
    true
}

/// 当月最后一天（按公历，含闰年）。
fn last_day_of_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first_next = NaiveDate::from_ymd_opt(ny, nm, 1).unwrap();
    (first_next - chrono::Duration::days(1)).day()
}

/// 判断当前时刻是否符合配置的定时规则（分钟已由调用方匹配）。
pub fn schedule_due(cfg: &Config, now: DateTime<Local>) -> bool {
    match cfg.schedule_freq.as_str() {
        "weekly" => {
            // 周一=1 … 周日=7
            let w = now.weekday().number_from_monday() as i64;
            w == cfg.schedule_day
        }
        "monthly" => {
            let mut day = cfg.schedule_day;
            // 当月天数不足时（例如设了31号而当月只有30天），按当月最后一天执行
            let last = last_day_of_month(now.year(), now.month()) as i64;
            if day > last {
                day = last;
            }
            now.day() as i64 == day
        }
        _ => true,
    }
}

pub fn schedule_describe(cfg: &Config) -> String {
    match cfg.schedule_freq.as_str() {
        "weekly" => {
            let names = ["", "周一", "周二", "周三", "周四", "周五", "周六", "周日"];
            let mut d = cfg.schedule_day;
            if !(1..=7).contains(&d) {
                d = 1;
            }
            format!("每周{} {}", names[d as usize], cfg.schedule_time)
        }
        "monthly" => format!("每月{}号 {}", cfg.schedule_day, cfg.schedule_time),
        _ => format!("每天 {}", cfg.schedule_time),
    }
}

/// 兼容网关转发时保留/剥离前缀的两种行为（对应原版 stripPrefix）。
pub fn strip_prefix(prefix: &str, p: &str) -> String {
    let mut s = p.strip_prefix(prefix).unwrap_or(p).to_string();
    if s.is_empty() {
        s.push('/');
    }
    if !s.starts_with('/') {
        s.insert(0, '/');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Weekday;

    fn local(y: i32, m: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, m, d, h, mi, 0).single().unwrap()
    }

    fn cfg(freq: &str, day: i64, time: &str) -> Config {
        Config {
            schedule_enabled: true,
            schedule_freq: freq.to_string(),
            schedule_day: day,
            schedule_time: time.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_weekday_assumption() {
        // 原版测试以 2026-12-17 为星期四
        assert_eq!(local(2026, 12, 17, 3, 0).weekday(), Weekday::Thu);
    }

    #[test]
    fn schedule_due_matches_original_tests() {
        let thu = local(2026, 12, 17, 3, 0);
        assert!(
            schedule_due(&cfg("daily", 1, "03:00"), thu),
            "daily 应在每一天触发"
        );
        assert!(
            schedule_due(&cfg("weekly", 4, "03:00"), thu),
            "weekly 周四应对 weekday=4 触发"
        );
        assert!(
            !schedule_due(&cfg("weekly", 3, "03:00"), thu),
            "weekly 周三不应在周四触发"
        );
        assert!(
            schedule_due(&cfg("monthly", 17, "03:00"), thu),
            "monthly 17号应在 12-17 触发"
        );
        assert!(
            !schedule_due(&cfg("monthly", 16, "03:00"), thu),
            "monthly 16号不应在 12-17 触发"
        );
        // 2月只有28天，设31号应在当月最后一天执行
        let feb28 = local(2026, 2, 28, 3, 0);
        assert!(
            schedule_due(&cfg("monthly", 31, "03:00"), feb28),
            "monthly 31号在2月应落到 2-28"
        );
        assert!(!schedule_due(
            &cfg("monthly", 31, "03:00"),
            local(2026, 2, 27, 3, 0)
        ));
        // 闰年 2 月 29 天
        assert!(schedule_due(
            &cfg("monthly", 31, "03:00"),
            local(2028, 2, 29, 3, 0)
        ));
        assert!(!schedule_due(
            &cfg("monthly", 31, "03:00"),
            local(2028, 2, 28, 3, 0)
        ));
        // 小月 30 天 & 12 月跨年边界
        assert!(schedule_due(
            &cfg("monthly", 31, "03:00"),
            local(2026, 4, 30, 3, 0)
        ));
        assert!(schedule_due(
            &cfg("monthly", 31, "03:00"),
            local(2026, 12, 31, 3, 0)
        ));
        // 未知频率按每天处理
        assert!(schedule_due(&cfg("weird", 1, "03:00"), thu));
    }

    #[test]
    fn schedule_should_run_matches_original_tests() {
        // 2026-12-17 星期四
        let base = cfg("daily", 1, "03:00");
        assert!(
            !schedule_should_run(&base, local(2026, 12, 17, 2, 59)),
            "03:00 之前不应触发"
        );
        assert!(
            schedule_should_run(&base, local(2026, 12, 17, 3, 0)),
            "到点应触发"
        );

        // 漏跑补偿：今天没跑过（LastRunAt 是昨天）→ 8:30 也应触发
        let mut c = base.clone();
        c.last_run_at = local(2026, 12, 16, 3, 0).to_rfc3339();
        assert!(
            schedule_should_run(&c, local(2026, 12, 17, 8, 30)),
            "今天还没跑过 → 应补跑"
        );

        // 今天已经跑过（成功或失败）→ 不重复
        c.last_run_at = local(2026, 12, 17, 3, 1).to_rfc3339();
        assert!(
            !schedule_should_run(&c, local(2026, 12, 17, 8, 30)),
            "今天已经跑过 → 应跳过"
        );
        // 不同时区写法的 LastRunAt（UTC 表示同一时刻）也要认出来
        c.last_run_at = local(2026, 12, 17, 3, 1)
            .with_timezone(&chrono::Utc)
            .to_rfc3339();
        assert!(
            !schedule_should_run(&c, local(2026, 12, 17, 8, 30)),
            "UTC 时区的今天记录也算今天"
        );

        // 停用 → 不触发
        let mut b2 = cfg("daily", 1, "03:00");
        b2.schedule_enabled = false;
        assert!(
            !schedule_should_run(&b2, local(2026, 12, 17, 9, 0)),
            "停用不应触发"
        );

        // 每周：周四计划日，9 点应触发；周五不触发
        let b3 = cfg("weekly", 4, "03:00");
        assert!(
            schedule_should_run(&b3, local(2026, 12, 17, 9, 0)),
            "周四计划日 9 点应触发"
        );
        assert!(
            !schedule_should_run(&b3, local(2026, 12, 18, 9, 0)),
            "周五不是计划日不应触发"
        );

        // 每月 31 号，2 月 28 日漏跑补偿
        let b4 = cfg("monthly", 31, "03:00");
        assert!(
            schedule_should_run(&b4, local(2026, 2, 28, 10, 0)),
            "2月最后一天应补跑"
        );
        assert!(!schedule_should_run(&b4, local(2026, 2, 27, 10, 0)));

        // 无法解析的 LastRunAt 视为「没有跑过」
        let mut b5 = base.clone();
        b5.last_run_at = "not-a-time".into();
        assert!(schedule_should_run(&b5, local(2026, 12, 17, 9, 0)));

        // 非法 scheduleTime → 解析失败 → 不触发
        let b6 = cfg("daily", 1, "25:99");
        assert!(!schedule_should_run(&b6, local(2026, 12, 17, 9, 0)));
    }

    #[test]
    fn schedule_describe_texts() {
        assert_eq!(schedule_describe(&cfg("daily", 1, "03:00")), "每天 03:00");
        assert_eq!(
            schedule_describe(&cfg("weekly", 1, "03:00")),
            "每周周一 03:00"
        );
        assert_eq!(
            schedule_describe(&cfg("weekly", 7, "23:30")),
            "每周周日 23:30"
        );
        assert_eq!(
            schedule_describe(&cfg("weekly", 99, "03:00")),
            "每周周一 03:00"
        );
        assert_eq!(
            schedule_describe(&cfg("monthly", 31, "04:05")),
            "每月31号 04:05"
        );
        assert_eq!(schedule_describe(&cfg("other", 1, "03:00")), "每天 03:00");
    }

    #[test]
    fn strip_prefix_both_gateway_behaviors() {
        assert_eq!(strip_prefix("/app/vwbackup", "/app/vwbackup"), "/");
        assert_eq!(strip_prefix("/app/vwbackup", "/app/vwbackup/"), "/");
        assert_eq!(
            strip_prefix("/app/vwbackup", "/app/vwbackup/api/overview"),
            "/api/overview"
        );
        assert_eq!(
            strip_prefix("/app/vwbackup", "/app/vwbackup/index.html"),
            "/index.html"
        );
        // 网关已剥掉前缀
        assert_eq!(
            strip_prefix("/app/vwbackup", "/api/overview"),
            "/api/overview"
        );
        assert_eq!(strip_prefix("/app/vwbackup", "/"), "/");
        // 前缀后紧跟非斜杠字符 → 补斜杠（与原版一致）
        assert_eq!(strip_prefix("/app/vwbackup", "/app/vwbackupX"), "/X");
        // lite 版前缀
        assert_eq!(
            strip_prefix("/app/vwbackup-lite", "/app/vwbackup-lite/api/health"),
            "/api/health"
        );
    }
}
