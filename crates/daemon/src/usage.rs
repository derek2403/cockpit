//! Rate-limit snapshot, taken from the CLI's `rate_limit_event` lines.

use std::{
    fs, io,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
};

use protocol::{UsageSnapshot, UsageWindow};
use serde::Deserialize;

use crate::state::{lock, now_ms};

#[derive(Debug, Deserialize)]
pub struct RateLimitInfo {
    #[serde(rename = "unifiedWindows")]
    windows: Option<Windows>,
}

#[derive(Debug, Deserialize)]
struct Windows {
    five_hour: Option<Window>,
    seven_day: Option<Window>,
}

#[derive(Debug, Deserialize)]
struct Window {
    utilization: Option<f64>,
    #[serde(rename = "resetsAt")]
    resets_at: Option<f64>,
}

impl Window {
    fn convert(&self) -> Option<UsageWindow> {
        // Rounded so that 0.07 does not become 7.000000000000001.
        let percent = (self.utilization? * 100_000.0).round() / 1000.0;
        Some(UsageWindow {
            used_percent: percent.clamp(0.0, 100.0),
            resets_at_ms: self
                .resets_at
                .filter(|s| *s > 0.0)
                .map(|s| (s * 1000.0) as u64),
        })
    }
}

pub struct UsageStore {
    path: PathBuf,
    current: Mutex<UsageSnapshot>,
    writer: Mutex<()>,
}

impl UsageStore {
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("usage.json");
        let current = match fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).unwrap_or_else(|e| {
                tracing::warn!("ignoring {}: {e}", path.display());
                UsageSnapshot::default()
            }),
            Err(_) => UsageSnapshot::default(),
        };
        Self {
            path,
            current: Mutex::new(current),
            writer: Mutex::new(()),
        }
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        lock(&self.current).clone()
    }

    /// Merges a report; a window it leaves out keeps its last value. `None` when the
    /// report carries no window at all.
    pub fn apply(&self, info: &RateLimitInfo) -> Option<UsageSnapshot> {
        let windows = info.windows.as_ref()?;
        let five_hour = windows.five_hour.as_ref().and_then(Window::convert);
        let seven_day = windows.seven_day.as_ref().and_then(Window::convert);
        if five_hour.is_none() && seven_day.is_none() {
            return None;
        }
        let mut current = lock(&self.current);
        current.five_hour = five_hour.or(current.five_hour.take());
        current.seven_day = seven_day.or(current.seven_day.take());
        current.updated_at_ms = Some(now_ms());
        Some(current.clone())
    }

    /// Writes the latest snapshot. Blocking.
    pub fn persist(&self) {
        let _writer = lock(&self.writer);
        if let Err(e) = self.write(&self.snapshot()) {
            tracing::warn!("cannot save {}: {e}", self.path.display());
        }
    }

    fn write(&self, snapshot: &UsageSnapshot) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let _ = fs::remove_file(&tmp);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&serde_json::to_vec(snapshot)?)?;
        file.sync_all()?;
        fs::rename(&tmp, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    fn info(v: serde_json::Value) -> RateLimitInfo {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn merges_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("deck");
        let store = UsageStore::load(&state);
        assert_eq!(store.snapshot(), UsageSnapshot::default());
        assert!(store.apply(&info(json!({"status": "allowed"}))).is_none());
        store.apply(&info(json!({"unifiedWindows": {
            "five_hour": {"utilization": 0.07, "resetsAt": 1_798_070_400},
            "seven_day": {"utilization": 0.74, "resetsAt": 1_798_423_200}}})));
        let merged = store
            .apply(&info(
                json!({"unifiedWindows": {"five_hour": {"utilization": 0.5}}}),
            ))
            .unwrap();
        assert_eq!(
            merged.five_hour,
            Some(UsageWindow {
                used_percent: 50.0,
                resets_at_ms: None
            })
        );
        assert_eq!(
            merged.seven_day,
            Some(UsageWindow {
                used_percent: 74.0,
                resets_at_ms: Some(1_798_423_200_000)
            })
        );
        store.persist();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&state), 0o700);
        assert_eq!(mode(&state.join("usage.json")), 0o600);
        assert_eq!(UsageStore::load(&state).snapshot(), merged);
    }
}
