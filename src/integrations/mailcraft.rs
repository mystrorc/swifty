use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use amane::Service;
use serde::Deserialize;

use super::{hex, home};
use crate::clock::Clock;
use crate::theme::Theme;

const POLL_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CalendarEvent {
    pub summary: String,
    pub location: Option<String>,
    pub starts_at: i64, // Unix epoch seconds
    pub ends_at: Option<i64>,
    pub all_day: bool,
    pub join_url: Option<String>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct MailcraftCalendar {
    pub events: Vec<CalendarEvent>,
}

impl Service for MailcraftCalendar {
    fn new() -> Self {
        Self::default()
    }

    fn listen() {
        let mut last_fingerprint: Option<String> = None;

        loop {
            let fp = data_fingerprint();

            if last_fingerprint.as_deref() != Some(fp.as_str()) {
                let events = fetch_events();
                if Self::read().events != events {
                    Self::write().events = events;
                }
                last_fingerprint = Some(fp);
            }

            thread::sleep(POLL_INTERVAL);
        }
    }
}

#[derive(Deserialize)]
struct RawMailcraftEvent {
    #[serde(default)]
    summary: String,
    #[serde(default)]
    location: String,
    start: i64,
    #[serde(default)]
    end: Option<i64>,
    #[serde(rename = "allDay", default)]
    all_day: bool,
    #[serde(default)]
    status: String,
    #[serde(rename = "joinUrl", default)]
    join_url: Option<String>,
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mailcraft_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("MAILCRAFT_DATA") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    PathBuf::from(format!("{}/.local/share/mailcraft", home()))
}

fn mailcraft_files_dir() -> PathBuf {
    PathBuf::from(format!("{}/Documents/MailCraft Files", home()))
}

fn mailcraft_cli_path() -> PathBuf {
    let local = PathBuf::from(format!("{}/.local/bin/mailcraft-cli", home()));
    if local.exists() {
        local
    } else {
        PathBuf::from("mailcraft-cli")
    }
}

fn resolve_datafile_path(data_dir: &Path, raw: &str) -> Option<PathBuf> {
    let p = PathBuf::from(raw);
    if p.is_absolute() && p.exists() {
        return Some(p);
    }

    let in_docs = mailcraft_files_dir().join(raw);
    if in_docs.exists() {
        return Some(in_docs);
    }

    let in_data = data_dir.join(raw);
    if in_data.exists() {
        return Some(in_data);
    }

    None
}

fn read_datafile_map(data_dir: &Path) -> Vec<(String, PathBuf)> {
    let df_path = data_dir.join("datafiles.json");
    let Ok(text) = fs::read_to_string(&df_path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(obj) = val.as_object() else {
        return Vec::new();
    };

    let mut pairs = Vec::new();
    for (acct_id, v) in obj {
        if let Some(raw) = v.as_str() {
            if let Some(resolved) = resolve_datafile_path(data_dir, raw) {
                pairs.push((acct_id.clone(), resolved));
            }
        }
    }
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    pairs
}

fn file_stamp(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(m) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("{}:{}:{}", path.display(), m.len(), mtime)
        }
        Err(_) => format!("{}:missing", path.display()),
    }
}

fn data_fingerprint() -> String {
    let data_dir = mailcraft_data_dir();
    let (year, month, day) = Clock::read().today();
    let mut parts = vec![
        format!("date:{year}-{month}-{day}"),
        file_stamp(&data_dir.join("accounts.json")),
        file_stamp(&data_dir.join("datafiles.json")),
    ];

    for (_, df) in read_datafile_map(&data_dir) {
        parts.push(file_stamp(&df));
    }

    parts.join("|")
}

fn copy_reflink_or_regular(src: &Path, dst: &Path) -> bool {
    if let Ok(status) = Command::new("cp")
        .arg("--reflink=auto")
        .arg("--")
        .arg(src)
        .arg(dst)
        .status()
    {
        if status.success() {
            return true;
        }
    }
    fs::copy(src, dst).is_ok()
}

/*
 * Queries calendar events from MailCraft via `mailcraft-cli` against an ephemeral
 * CoW/reflink snapshot so it works seamlessly whether MailCraft is open or closed
 * without contending for `.mailcraft` file locks.
 */
fn fetch_events() -> Vec<CalendarEvent> {
    let data_dir = mailcraft_data_dir();
    let accounts_path = data_dir.join("accounts.json");
    if !accounts_path.exists() {
        return Vec::new();
    }

    let datafiles = read_datafile_map(&data_dir);
    if datafiles.is_empty() {
        return Vec::new();
    }

    let snap_dir = std::env::temp_dir().join(format!("swifty-mailcraft-snap-{}", std::process::id()));
    let _ = fs::remove_dir_all(&snap_dir);
    if fs::create_dir_all(&snap_dir).is_err() {
        return Vec::new();
    }
    let _guard = TempDirGuard(snap_dir.clone());

    for name in ["accounts.json", "datafolder.json", "ui.json"] {
        let src = data_dir.join(name);
        if src.exists() {
            let _ = fs::copy(&src, snap_dir.join(name));
        }
    }

    let mut rewritten = serde_json::Map::new();
    for (acct_id, src_path) in &datafiles {
        let Some(file_name) = src_path.file_name() else {
            continue;
        };
        let dst_path = snap_dir.join(file_name);
        if copy_reflink_or_regular(src_path, &dst_path) {
            rewritten.insert(
                acct_id.clone(),
                serde_json::Value::String(dst_path.to_string_lossy().into_owned()),
            );
        }
    }

    if rewritten.is_empty() {
        return Vec::new();
    }

    let rewritten_json = match serde_json::to_string(&rewritten) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    if fs::write(snap_dir.join("datafiles.json"), rewritten_json).is_err() {
        return Vec::new();
    }

    let (year, month, _) = Clock::read().today();
    let range_arg = format!(
        "{{\"from\":\"{:04}-{:02}-01\",\"to\":\"{:04}-{:02}-28\"}}",
        year - 1,
        month,
        year + 2,
        month
    );

    let output = Command::new(mailcraft_cli_path())
        .arg("--data")
        .arg(&snap_dir)
        .args(["run", "calendar.events", &range_arg])
        .output();

    let raw_events: Vec<RawMailcraftEvent> = match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            serde_json::from_str(stdout.trim()).unwrap_or_default()
        }
        _ => return Vec::new(),
    };

    let mut seen: HashSet<(String, i64, Option<i64>, bool)> = HashSet::new();
    let mut events = Vec::with_capacity(raw_events.len());

    for raw in raw_events {
        if raw.status.eq_ignore_ascii_case("cancelled") {
            continue;
        }
        let summary = if raw.summary.trim().is_empty() {
            String::from("Untitled Event")
        } else {
            raw.summary.trim().to_string()
        };

        let dedup_key = (summary.clone(), raw.start, raw.end, raw.all_day);
        if !seen.insert(dedup_key) {
            continue;
        }

        let location = if raw.location.trim().is_empty() {
            None
        } else {
            Some(raw.location.trim().to_string())
        };

        let join_url = raw.join_url.and_then(|u| {
            let trimmed = u.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });

        events.push(CalendarEvent {
            summary,
            location,
            starts_at: raw.start,
            ends_at: raw.end,
            all_day: raw.all_day,
            join_url,
        });
    }

    events.sort_by(|a, b| {
        a.starts_at
            .cmp(&b.starts_at)
            .then_with(|| b.all_day.cmp(&a.all_day))
            .then_with(|| a.summary.cmp(&b.summary))
    });

    events
}

fn event_overlaps_day(event: &CalendarEvent, offset_secs: i64, target_days: i64) -> bool {
    let start_local = event.starts_at + offset_secs;
    let start_day = start_local.div_euclid(86400);

    // MailCraft/iCal end timestamps are exclusive (e.g. an all-day event on Dec 10
    // ends at Dec 11 00:00:00), so subtract 1 second when end > start.
    let end_day = match event.ends_at {
        Some(ends) if ends > event.starts_at => (ends + offset_secs - 1).div_euclid(86400),
        Some(ends) => (ends + offset_secs).div_euclid(86400),
        None => start_day,
    };

    target_days >= start_day && target_days <= end_day
}

pub fn events_for_day(offset_secs: i64, year: i64, month: i64, day: i64) -> Vec<CalendarEvent> {
    let target_days = crate::clock::days_since_1970(year, month, day);
    let cal = MailcraftCalendar::read();

    let mut day_events: Vec<CalendarEvent> = cal
        .events
        .iter()
        .filter(|e| event_overlaps_day(e, offset_secs, target_days))
        .cloned()
        .collect();

    day_events.sort_by(|a, b| {
        b.all_day
            .cmp(&a.all_day)
            .then_with(|| a.starts_at.cmp(&b.starts_at))
            .then_with(|| a.summary.cmp(&b.summary))
    });

    day_events
}

pub fn has_event_on(offset_secs: i64, year: i64, month: i64, day: i64) -> bool {
    let target_days = crate::clock::days_since_1970(year, month, day);
    let cal = MailcraftCalendar::read();
    cal.events
        .iter()
        .any(|e| event_overlaps_day(e, offset_secs, target_days))
}

/*
 * Syncs the shell's dynamic accent color into MailCraft's `ui.json`
 * (`prefs.accent = "#rrggbb"`).
 */
pub fn export(theme: &Theme) {
    let ui_path = mailcraft_data_dir().join("ui.json");
    if !ui_path.exists() {
        return;
    }

    let Ok(content) = fs::read_to_string(&ui_path) else {
        return;
    };
    let Ok(mut root) = serde_json::from_str::<serde_json::Value>(&content) else {
        return;
    };

    let accent = hex(theme.accent);
    if let Some(prefs) = root.get_mut("prefs").and_then(|v| v.as_object_mut()) {
        if prefs.get("accent").and_then(|v| v.as_str()) == Some(accent.as_str()) {
            return;
        }
        prefs.insert("accent".to_string(), serde_json::Value::String(accent));
    } else {
        return;
    }

    if let Ok(serialized) = serde_json::to_string_pretty(&root) {
        let tmp_path = ui_path.with_extension("json.tmp");
        if fs::write(&tmp_path, serialized).is_ok() {
            let _ = fs::rename(&tmp_path, &ui_path);
        }
    }
}
