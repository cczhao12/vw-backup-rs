//! Lite 版云端桩（对应原版 cloud_off.go，`#[cfg(feature = "lite")]`）：
//! 纯本地，不含任何云端/网络代码 —— 这些函数在 Lite 构建里全部是空实现或本地文件操作。

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::app::App;
use crate::config::Config;
use crate::paths::Paths;

/// Lite 版为空结构（JSON 里不会出现 remote/bucket/account 等字段）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CloudFields {}

/// Lite 版没有远端列表缓存。
#[derive(Default)]
pub struct CloudState {}

pub fn cloud_enabled() -> bool {
    false
}

pub fn optional_tool_names() -> Vec<&'static str> {
    Vec::new()
}

pub fn apply_cloud_defaults(_c: &mut Config) {}

pub fn mask_cloud_fields(_c: &mut Config) {}

pub async fn cloud_overview_extra(_app: &Arc<App>, _cfg: &Config) -> Vec<(&'static str, Value)> {
    Vec::new()
}

pub fn cloud_apply_config_patch(_c: &mut Config, _b: &Map<String, Value>) {}

pub fn cloud_after_config_saved(_paths: &Paths, _c: &Config) {}

pub async fn cloud_upload(
    _app: &Arc<App>,
    _cfg: &Config,
    _out_file: &Path,
    _out_name: &str,
    _bytes: i64,
) -> Result<(), String> {
    Ok(())
}

pub async fn cloud_prune(_app: &Arc<App>, _cfg: &Config) -> Result<(), String> {
    Ok(())
}

/// Lite 版从本地备份目录取文件供恢复演练。
pub async fn fetch_for_verify(
    app: &Arc<App>,
    cfg: &Config,
    name: &str,
    dir: &Path,
) -> Result<(), String> {
    let src = crate::config::local_dir_path(&app.paths, cfg).join(name);
    let dst = dir.join(name);
    std::fs::copy(&src, &dst).map_err(|_| format!("找不到本地备份文件: {name}"))?;
    Ok(())
}

/// Lite 版无网络功能，空实现。
pub fn notify_failure(_app: &Arc<App>, _cfg: &Config, _msg: &str) {}

pub async fn cloud_test(_app: &Arc<App>, _cfg: &Config) -> Result<Value, String> {
    Err("Lite 版不支持云端功能".to_string())
}
