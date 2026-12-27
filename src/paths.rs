//! 运行目录与环境变量解析（对应原版 main.go 的 initPaths）。

use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Paths {
    /// 应用安装目录（$TRIM_APPDEST）；socket 默认位于其下
    #[allow(dead_code)]
    pub app_dir: PathBuf,
    pub var_dir: PathBuf,
    pub socket_path: PathBuf,
    pub prefix_path: String,
    /// 非空表示改用 TCP 监听（VWB_LISTEN，仅本地调试用）
    pub listen_addr: String,
    pub cfg_file: PathBuf,
    pub log_file: PathBuf,
    pub pass_file: PathBuf,
    pub backup_dir: PathBuf,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

impl Paths {
    /// 与 Go 版 initPaths 完全一致的环境变量优先级：
    /// VWB_APPDIR > TRIM_APPDEST，VWB_VARDIR > TRIM_PKGVAR，VWB_SOCKET，VWB_PREFIX，VWB_LISTEN。
    pub fn from_env() -> Self {
        let mut app_dir = "/var/apps/vwbackup/target".to_string();
        let mut var_dir = "/var/apps/vwbackup/var".to_string();
        if let Some(v) = env_nonempty("VWB_APPDIR") {
            app_dir = v;
        }
        if let Some(v) = env_nonempty("TRIM_APPDEST") {
            app_dir = v;
        }
        if let Some(v) = env_nonempty("VWB_VARDIR") {
            var_dir = v;
        }
        if let Some(v) = env_nonempty("TRIM_PKGVAR") {
            var_dir = v;
        }
        let socket_path = match env_nonempty("VWB_SOCKET") {
            Some(v) => PathBuf::from(v),
            None => Path::new(&app_dir).join("vwbackup.sock"),
        };
        let prefix = env_nonempty("VWB_PREFIX").unwrap_or_else(|| "/app/vwbackup".to_string());
        let listen = env_nonempty("VWB_LISTEN").unwrap_or_default();
        Self::build(
            PathBuf::from(app_dir),
            PathBuf::from(var_dir),
            socket_path,
            prefix,
            listen,
        )
    }

    pub fn build(
        app_dir: PathBuf,
        var_dir: PathBuf,
        socket_path: PathBuf,
        prefix_path: String,
        listen_addr: String,
    ) -> Self {
        Self {
            cfg_file: var_dir.join("config.json"),
            log_file: var_dir.join("activity.log"),
            pass_file: var_dir.join(".backup-pass"),
            backup_dir: var_dir.join("backups"),
            app_dir,
            var_dir,
            socket_path,
            prefix_path,
            listen_addr,
        }
    }

    /// 测试用：所有目录都落在临时根目录下，Unix 监听（与真实部署一致）。
    #[cfg(test)]
    pub fn for_tests(root: &Path) -> Self {
        let app_dir = root.join("target");
        let var_dir = root.join("var");
        Self::build(
            app_dir.clone(),
            var_dir,
            app_dir.join("vwbackup.sock"),
            "/app/vwbackup".to_string(),
            String::new(),
        )
    }
}

/// 启动时创建数据目录、备份目录与 socket 所在目录。
pub fn ensure_dirs(paths: &Paths) {
    for d in [&paths.var_dir, &paths.backup_dir] {
        let _ = crate::util::create_dir_0700(d);
    }
    if let Some(parent) = paths.socket_path.parent() {
        let _ = crate::util::create_dir_0700(parent);
    }
}
