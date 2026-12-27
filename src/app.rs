//! 应用运行态：路径 + 备份进度状态 + 工具检测缓存 + 云端列表缓存。

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Instant;

use crate::backup::ToolInfo;
use crate::paths::Paths;

#[derive(Debug, Clone)]
pub struct ToolCache {
    pub at: Instant,
    pub data: BTreeMap<String, ToolInfo>,
}

/// 备份进度（对应原版 RunState）。
#[derive(Debug, Default)]
pub struct RunState {
    inner: Mutex<RunStateInner>,
}

#[derive(Debug, Default)]
struct RunStateInner {
    running: bool,
    step: String,
    pct: i32,
}

impl RunState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, step: &str, pct: i32) {
        if let Ok(mut g) = self.inner.lock() {
            g.step = step.to_string();
            g.pct = pct;
        }
    }

    /// 尝试开始一次备份；已有任务在运行时返回 false。
    pub fn begin(&self) -> bool {
        if let Ok(mut g) = self.inner.lock() {
            if g.running {
                return false;
            }
            g.running = true;
            return true;
        }
        false
    }

    pub fn end(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.running = false;
            g.step.clear();
        }
    }

    pub fn snapshot(&self) -> (bool, String, i32) {
        match self.inner.lock() {
            Ok(g) => (g.running, g.step.clone(), g.pct),
            Err(_) => (false, String::new(), 0),
        }
    }
}

/// begin() 成功后的 RAII 守卫：无论从哪条路径退出都会复位 running。
pub struct RunGuard<'a>(pub &'a RunState);

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

pub struct App {
    pub paths: Paths,
    pub state: RunState,
    pub tool_cache: tokio::sync::Mutex<Option<ToolCache>>,
    /// 完整版：远端列表缓存；Lite 版为空结构且不被读取
    #[cfg_attr(feature = "lite", allow(dead_code))]
    pub cloud: crate::cloud::CloudState,
}

impl App {
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            state: RunState::new(),
            tool_cache: tokio::sync::Mutex::new(None),
            cloud: Default::default(),
        }
    }

    pub fn log_info(&self, msg: &str) {
        crate::logger::append_log(&self.paths, "INFO", msg);
    }

    pub fn log_warn(&self, msg: &str) {
        crate::logger::append_log(&self.paths, "WARN", msg);
    }

    pub fn log_error(&self, msg: &str) {
        crate::logger::append_log(&self.paths, "ERROR", msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_state_begin_end() {
        let st = RunState::new();
        assert!(st.begin());
        assert!(!st.begin());
        st.set("打包", 60);
        let (running, step, pct) = st.snapshot();
        assert!(running);
        assert_eq!(step, "打包");
        assert_eq!(pct, 60);
        st.end();
        let (running, step, pct) = st.snapshot();
        assert!(!running);
        assert!(step.is_empty());
        assert_eq!(pct, 60);
        // 守卫在 panic 展开时也会复位
        assert!(st.begin());
        {
            let _g = RunGuard(&st);
        }
        assert!(st.begin());
    }
}
